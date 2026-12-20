#![cfg(test)]

use jiff::SignedDuration;
use jiff::Timestamp;
use kernel::facts::FactChange;
use kernel::facts::FactStore;
use kernel::facts::facts_as_of;
use kernel::facts::timeline;
use kernel::owner::Owner;
use kernel::review::fact_reviews;
use kernel::tenancy::Scope;
use kernel::tenancy::Viewer;
use kernel::topics::TopicId;
use kernel::wiki::entity_pass::EntityStore;
use kernel::wiki::entity_pass::FactState;
use kernel::wiki::entity_pass::PreparedFact;
use kernel::wiki::entity_pass::StoredRewrite;
use memory_postgres::PostgresMemory;
use memory_postgres::time::PgTimestamp;
use sqlx::PgPool;
use uuid::Uuid;

use super::common;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_rewrite_claims_the_first_and_latest_of_each_run(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(restatement_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn the_builder_reads_the_same_current_facts_as_the_full_history(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(current_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn pruning_keeps_run_ends_and_removes_only_repeats_in_batches(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(prune_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_late_value_inside_a_run_leaves_the_run_value_current(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(late_case(pool, false)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_late_value_inside_a_pruned_run_leaves_the_run_value_current(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(late_case(pool, true)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_restatement_stays_for_every_reader_who_can_see_it(pool: PgPool) -> TestResult {
    readers_case(pool).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_session_shared_with_a_space_links_its_entities_for_the_space(
    pool: PgPool,
) -> TestResult {
    shared_link_case(pool).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_claim_that_dates_its_session_link_stays(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(link_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_dispute_closes_as_before_once_the_run_is_a_day_past_the_other_value(
    pool: PgPool,
) -> TestResult {
    Scope::Maintenance.run(dispute_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn review_versions_survive_the_prune(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(review_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn replaying_a_claim_at_a_tied_time_keeps_the_current_value(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(replay_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_skipped_repeat_does_not_poison_session_link_dating(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(skipped_floor_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn apply_waits_for_wiki_lock_before_checking_out_a_db_connection(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(lock_order_case(pool)).await
}

async fn restatement_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    let said = ["8 GB", "8 GB", "8 GB", "16 GB", "16 GB", "16 GB", "8 GB"];
    for (day, ram) in (1_i64..).zip(said) {
        let at = hour(day * 24);
        say(
            &memory,
            &pool,
            entity,
            at,
            &[("ram", ram, at), ("disk", "1 TB", hour(24))],
        )
        .await?;
    }
    assert_eq!(
        claimed(&pool, entity, "ram").await?,
        [
            "8 GB on day 1",
            "8 GB on day 3",
            "16 GB on day 4",
            "16 GB on day 6",
            "8 GB on day 7"
        ],
        "each run keeps its first and its latest claim"
    );
    assert_eq!(
        claimed(&pool, entity, "disk").await?.len(),
        7,
        "each session's carried claim is the earliest time it links to the entity, so it stays"
    );
    let state = facts_as_of(&memory.claims(TopicId::from_uuid(entity)).await?, None);
    let ram = state
        .iter()
        .find(|fact| fact.key.as_str() == "ram")
        .ok_or("ram")?;
    assert_eq!((ram.value.as_str(), ram.since), ("8 GB", hour(7 * 24)));
    let linked = memory
        .session_links()
        .await?
        .into_iter()
        .filter(|link| link.entity == TopicId::from_uuid(entity))
        .count();
    assert_eq!(
        linked, 7,
        "every session that touched the entity stays linked"
    );
    Ok(())
}

async fn current_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let ram = seed_fact(&pool, entity, "ram").await?;
    let role = seed_fact(&pool, entity, "role").await?;
    let os = seed_fact(&pool, entity, "os").await?;
    let tie = seed_fact(&pool, entity, "tie").await?;
    let mut at = 0;
    for value in ["8 GB", "8 GB", "16 GB", "16 GB", "16 GB", "8 GB", "8 GB"] {
        at += 1;
        writer(&pool, ram, value, hour(at), hour(at)).await?;
    }
    writer(&pool, role, "db", hour(1), hour(1)).await?;
    you(&pool, role, "compute", true, hour(2)).await?;
    writer(&pool, role, "db", hour(3), hour(3)).await?;
    writer(&pool, role, "compute", hour(4), hour(4)).await?;
    writer(&pool, os, "debian", hour(1), hour(1)).await?;
    you(&pool, os, "ubuntu", false, hour(2)).await?;
    writer(&pool, os, "ubuntu", hour(3), hour(3)).await?;
    writer(&pool, tie, "a", hour(1), hour(5)).await?;
    writer(&pool, tie, "b", hour(1), hour(6)).await?;
    writer(&pool, tie, "b", hour(1), hour(7)).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    let derived = facts_as_of(&memory.claims(TopicId::from_uuid(entity)).await?, None);
    let mut lease = memory.lease_entity(entity).await?;
    let page = lease.page().await;
    lease.release().await?;
    let page = page?;
    let read: Vec<(String, String, Timestamp)> = page
        .facts
        .iter()
        .map(|fact| (fact.attribute.clone(), fact.value.clone(), fact.as_of))
        .collect();
    let expected: Vec<(String, String, Timestamp)> = derived
        .iter()
        .map(|state| {
            (
                state.key.as_str().to_owned(),
                state.value.as_str().to_owned(),
                state.since,
            )
        })
        .collect();
    assert_eq!(read, expected);
    assert_eq!(
        expected
            .iter()
            .map(|(key, value, since)| (key.as_str(), value.as_str(), *since))
            .collect::<Vec<_>>(),
        [
            ("os", "ubuntu", hour(2)),
            ("ram", "8 GB", hour(6)),
            ("role", "compute", hour(2)),
            ("tie", "b", hour(1)),
        ]
    );
    assert_eq!(page.fixed, ["role"]);
    Ok(())
}

async fn prune_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let ram = seed_fact(&pool, entity, "ram").await?;
    let os = seed_fact(&pool, entity, "os").await?;
    let day = 24;
    let mut kept = Vec::new();
    kept.push(writer(&pool, ram, "8 GB", hour(0), hour(1)).await?);
    writer(&pool, ram, "8 GB", hour(day), hour(2)).await?;
    writer(&pool, ram, "8 GB", hour(day + 1), hour(3)).await?;
    kept.push(writer(&pool, ram, "8 GB", hour(2 * day), hour(4)).await?);
    kept.push(writer(&pool, ram, "16 GB", hour(4 * day), hour(5)).await?);
    writer(&pool, ram, "16 GB", hour(5 * day), hour(6)).await?;
    kept.push(writer(&pool, ram, "16 GB", hour(6 * day), hour(7)).await?);
    kept.push(writer(&pool, ram, "8 GB", hour(8 * day), hour(8)).await?);
    kept.push(writer(&pool, os, "debian", hour(0), hour(1)).await?);
    kept.push(you(&pool, os, "debian", false, hour(day)).await?);
    writer(&pool, os, "debian", hour(2 * day), hour(2 * day)).await?;
    kept.push(writer(&pool, os, "debian", hour(3 * day), hour(3 * day)).await?);
    let memory = PostgresMemory::new(pool.clone());
    let topic = TopicId::from_uuid(entity);
    let before = memory.claims(topic).await?;
    let counted = memory.fact_repeats().await?;
    assert_eq!(
        (counted.claims(), counted.repeats(), counted.removed),
        (12, 4, 0)
    );
    assert_eq!(
        memory.claims(topic).await?.len(),
        12,
        "counting removes nothing"
    );
    let pruned = memory.prune_fact_repeats_by(1).await?;
    assert_eq!(
        (pruned.claims(), pruned.repeats(), pruned.removed),
        (12, 4, 4),
        "one claim per batch prunes the same claims"
    );
    assert_eq!((pruned.private.claims, pruned.shared.claims), (11, 1));
    let mut left: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.id FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
          WHERE f.topic_id = $1",
    )
    .bind(entity)
    .fetch_all(&pool)
    .await?;
    left.sort();
    kept.sort();
    assert_eq!(left, kept);
    let after = memory.claims(topic).await?;
    assert_eq!(shown(&after), shown(&before));
    assert_eq!(timeline(&after, None), timeline(&before, None));
    let again = memory.prune_fact_repeats().await?;
    assert_eq!(
        (again.claims(), again.repeats(), again.removed),
        (8, 0, 0),
        "a second prune finds nothing"
    );
    Ok(())
}

async fn late_case(pool: PgPool, pruned: bool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    let (monday, tuesday, wednesday) = (hour(24), hour(48), hour(72));
    if pruned {
        let role = seed_fact(&pool, entity, "role").await?;
        writer(&pool, role, "db", monday, hour(1)).await?;
        writer(&pool, role, "db", tuesday, hour(2)).await?;
        writer(&pool, role, "db", wednesday, hour(3)).await?;
        memory.prune_fact_repeats().await?;
    } else {
        say(&memory, &pool, entity, monday, &[("role", "db", monday)]).await?;
        say(
            &memory,
            &pool,
            entity,
            wednesday,
            &[("role", "db", wednesday)],
        )
        .await?;
    }
    let late = tuesday + SignedDuration::from_hours(12);
    say(&memory, &pool, entity, late, &[("role", "compute", late)]).await?;
    let claims = memory.claims(TopicId::from_uuid(entity)).await?;
    let state = facts_as_of(&claims, None);
    assert_eq!(
        state.first().map(|fact| (fact.value.as_str(), fact.since)),
        Some(("db", wednesday)),
        "the run's latest claim keeps its value current"
    );
    assert_eq!(became(&claims), ["db", "compute", "db"]);
    Ok(())
}

async fn readers_case(pool: PgPool) -> TestResult {
    let entity = seed_open_entity(&pool).await?;
    let role = seed_fact(&pool, entity, "role").await?;
    let day = 24;
    writer_as(&pool, role, "db", hour(0), "phil", "private").await?;
    writer_as(&pool, role, "db", hour(day), "coco", "private").await?;
    writer_as(&pool, role, "db", hour(2 * day), "phil", "crew").await?;
    writer_as(&pool, role, "db", hour(3 * day), "phil", "private").await?;
    writer_as(&pool, role, "db", hour(4 * day), "phil", "private").await?;
    let probe = PostgresMemory::new(common::probe(&pool).await?);
    let topic = TopicId::from_uuid(entity);
    let mut seen = Vec::new();
    for reader in ["phil", "coco", "dana"] {
        seen.push(read_as(&probe, reader, topic).await?);
    }
    let pruned = Scope::Maintenance
        .run(PostgresMemory::new(pool.clone()).prune_fact_repeats())
        .await?;
    assert_eq!(
        pruned.removed, 1,
        "only phil's private restatement inside the run goes"
    );
    for (reader, before) in ["phil", "coco", "dana"].into_iter().zip(seen) {
        assert_eq!(
            read_as(&probe, reader, topic).await?,
            before,
            "{reader} sees what they saw"
        );
    }
    assert_eq!(
        read_as(&probe, "coco", topic)
            .await?
            .first()
            .map(String::as_str),
        Some(format!("db since {}", hour(24)).as_str()),
        "coco keeps their own restatement of phil's value"
    );
    assert_eq!(
        read_as(&probe, "dana", topic)
            .await?
            .first()
            .map(String::as_str),
        Some(format!("db since {}", hour(2 * day)).as_str()),
        "dana keeps the restatement shared with the crew"
    );
    Ok(())
}

async fn shared_link_case(pool: PgPool) -> TestResult {
    let entity = seed_open_entity(&pool).await?;
    let (summary, _) = seed_session_as(&pool, "seen", hour(24), "coco", "crew").await?;
    sqlx::query(
        "INSERT INTO rh_entity_type_seen (entity_id, summary_id, type_name, observed_at, owner_user_id)
         VALUES ($1, $2, 'host', $3, 'coco')",
    )
    .bind(entity)
    .bind(summary)
    .bind(PgTimestamp::from(hour(24)))
    .execute(&pool)
    .await?;
    let probe = PostgresMemory::new(common::probe(&pool).await?);
    let crew = vec![kernel::tenancy::SpaceId::new("crew".to_owned())?];
    let dana = Scope::Viewer(Viewer::new(Owner::new("dana".to_owned())?, crew));
    let links = dana.run(probe.session_links()).await?;
    assert_eq!(
        links
            .iter()
            .filter(|link| link.entity == TopicId::from_uuid(entity))
            .count(),
        1,
        "a crew member sees the entity's link to coco's crew session"
    );
    Ok(())
}

async fn link_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let role = seed_fact(&pool, entity, "role").await?;
    let day = 24;
    writer(&pool, role, "db", hour(0), hour(1)).await?;
    let dated = writer(&pool, role, "db", hour(day), hour(2)).await?;
    writer(&pool, role, "db", hour(2 * day), hour(3)).await?;
    sqlx::query(
        "UPDATE rh_entity_type_seen t SET observed_at = $2
           FROM rh_entity_fact_claims c WHERE c.id = $1 AND t.summary_id = c.summary_id",
    )
    .bind(dated)
    .bind(PgTimestamp::from(hour(5 * day)))
    .execute(&pool)
    .await?;
    let memory = PostgresMemory::new(pool.clone());
    let links = |links: Vec<kernel::facts::SessionLink>| -> Vec<(String, Timestamp)> {
        let mut links: Vec<_> = links
            .into_iter()
            .map(|link| (link.session.as_str().to_owned(), link.at))
            .collect();
        links.sort();
        links
    };
    let before = links(memory.session_links().await?);
    let pruned = memory.prune_fact_repeats().await?;
    assert_eq!(
        pruned.removed, 0,
        "the restatement is its session's first sign of the entity"
    );
    assert_eq!(links(memory.session_links().await?), before);
    sqlx::query("UPDATE rh_entity_type_seen SET observed_at = $1")
        .bind(PgTimestamp::from(hour(0)))
        .execute(&pool)
        .await?;
    let pruned = memory.prune_fact_repeats().await?;
    assert_eq!(
        pruned.removed, 1,
        "once a type observation dates the link, the repeat goes"
    );
    Ok(())
}

async fn dispute_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    say(
        &memory,
        &pool,
        entity,
        hour(0),
        &[("role", "compute", hour(0))],
    )
    .await?;
    for at in [hour(12), hour(30), hour(40)] {
        say(&memory, &pool, entity, at, &[("role", "db", at)]).await?;
    }
    let topic = TopicId::from_uuid(entity);
    let state = facts_as_of(&memory.claims(topic).await?, None);
    assert_eq!(
        state.first().map(|fact| fact.candidates.len()),
        Some(0),
        "the newest db claim is more than a day past compute, so the dispute is closed"
    );
    let open = memory.review_claims().await?;
    memory.prune_fact_repeats().await?;
    assert_eq!(memory.review_claims().await?, open);
    let after = facts_as_of(&memory.claims(topic).await?, None);
    assert_eq!(after.first().map(|fact| fact.candidates.len()), Some(0));
    let disputed = timeline(&memory.claims(topic).await?, None)
        .into_iter()
        .filter(|event| matches!(event.change, FactChange::Disputed { .. }))
        .count();
    assert_eq!(
        disputed, 1,
        "the dispute while db was new stays on the timeline"
    );
    Ok(())
}

async fn review_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let role = seed_fact(&pool, entity, "role").await?;
    writer(&pool, role, "db", hour(0), hour(1)).await?;
    writer(&pool, role, "db", hour(2), hour(9)).await?;
    writer(&pool, role, "db", hour(4), hour(3)).await?;
    writer(&pool, role, "db", hour(40), hour(4)).await?;
    writer(&pool, role, "compute", hour(50), hour(5)).await?;
    let memory = PostgresMemory::new(pool.clone());
    let keys = |claims: Vec<(TopicId, kernel::facts::Claim)>| -> Vec<String> {
        let claims: Vec<kernel::facts::Claim> =
            claims.into_iter().map(|(_, claim)| claim).collect();
        fact_reviews(&claims, hour(60))
            .into_iter()
            .map(|review| format!("{:?}", review.key))
            .collect()
    };
    let before = keys(memory.review_claims().await?);
    assert_eq!(
        before.len(),
        1,
        "compute against db within a day is a conflict"
    );
    let pruned = memory.prune_fact_repeats().await?;
    assert_eq!(pruned.removed, 1, "only the restatement at hour 4 goes");
    assert_eq!(
        keys(memory.review_claims().await?),
        before,
        "the review mark still matches"
    );
    Ok(())
}

async fn replay_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    let at = hour(24);
    let (first, conversation) = seed_session(&pool, "first", at).await?;
    seed_seen(&pool, entity, first, at).await?;
    let replayed = rewrite(first, conversation, at, &[("role", "db", at)]);
    apply(&memory, entity, &replayed).await?;
    say(&memory, &pool, entity, at, &[("role", "compute", at)]).await?;
    let topic = TopicId::from_uuid(entity);
    let current = |claims: &[kernel::facts::Claim]| {
        facts_as_of(claims, None)
            .first()
            .map(|fact| fact.value.as_str().to_owned())
    };
    assert_eq!(
        current(&memory.claims(topic).await?).as_deref(),
        Some("compute")
    );
    apply(&memory, entity, &replayed).await?;
    assert_eq!(
        current(&memory.claims(topic).await?).as_deref(),
        Some("compute"),
        "replaying the same claim keeps its place"
    );
    let corrected = rewrite(first, conversation, at, &[("role", "storage", at)]);
    apply(&memory, entity, &corrected).await?;
    assert_eq!(
        current(&memory.claims(topic).await?).as_deref(),
        Some("storage"),
        "a corrected value is newer"
    );
    Ok(())
}

async fn say(
    memory: &PostgresMemory,
    pool: &PgPool,
    entity: Uuid,
    at: Timestamp,
    facts: &[(&str, &str, Timestamp)],
) -> TestResult {
    let (summary, conversation) = seed_session(pool, "said", at).await?;
    seed_seen(pool, entity, summary, at).await?;
    apply(memory, entity, &rewrite(summary, conversation, at, facts)).await
}

fn shown(claims: &[kernel::facts::Claim]) -> Vec<String> {
    facts_as_of(claims, None)
        .into_iter()
        .map(|state| {
            format!(
                "{} since {} pinned {} previous {:?} candidates {:?}",
                state.value.as_str(),
                state.since,
                state.pinned,
                state.previous,
                state.candidates
            )
        })
        .collect()
}

fn became(claims: &[kernel::facts::Claim]) -> Vec<String> {
    timeline(claims, None)
        .into_iter()
        .rev()
        .filter_map(|event| match event.change {
            FactChange::Became { value, .. } => Some(value.as_str().to_owned()),
            FactChange::Pinned { .. } | FactChange::Disputed { .. } => None,
        })
        .collect()
}

async fn read_as(
    memory: &PostgresMemory,
    reader: &str,
    topic: TopicId,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let crew = vec![kernel::tenancy::SpaceId::new("crew".to_owned())?];
    let viewer = Scope::Viewer(Viewer::new(Owner::new(reader.to_owned())?, crew));
    let claims = viewer.run(memory.claims(topic)).await?;
    Ok(facts_as_of(&claims, None)
        .into_iter()
        .map(|state| format!("{} since {}", state.value.as_str(), state.since))
        .chain(
            timeline(&claims, None)
                .into_iter()
                .map(|event| format!("{event:?}")),
        )
        .collect())
}

async fn claimed(pool: &PgPool, entity: Uuid, key: &str) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String, PgTimestamp)> = sqlx::query_as(
        "SELECT c.value, c.at FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
          WHERE f.topic_id = $1 AND f.key = $2
          ORDER BY c.at, c.recorded_at, c.id",
    )
    .bind(entity)
    .bind(key)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(value, at)| {
            let day = at.to_jiff().duration_since(hour(0)).as_hours() / 24;
            format!("{value} on day {day}")
        })
        .collect())
}

async fn apply(
    memory: &PostgresMemory,
    entity: Uuid,
    body: &StoredRewrite,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut lease = memory.lease_entity(entity).await?;
    let applied = lease.apply(body, Timestamp::now()).await;
    lease.release().await?;
    applied?;
    Ok(())
}

fn rewrite(
    summary: Uuid,
    conversation: Uuid,
    session_at: Timestamp,
    facts: &[(&str, &str, Timestamp)],
) -> StoredRewrite {
    StoredRewrite {
        seen: None,
        summary: "Host.".to_owned(),
        article: "Lead.".to_owned(),
        facts: facts
            .iter()
            .map(|(attribute, value, as_of)| PreparedFact {
                attribute: (*attribute).to_owned(),
                value: (*value).to_owned(),
                as_of: *as_of,
                status: FactState::Current,
                summary_id: summary,
                conversation_id: Some(conversation),
            })
            .collect(),
        history: None,
        owner: "owner".to_owned(),
        session_at,
        session_id: summary,
        evidence: "host".to_owned(),
    }
}

async fn seed_entity(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let mut tx = deferred(pool).await?;
    sqlx::query(
        "INSERT INTO rh_topics (id, kind, slug, name, created_at, updated_at, owner_user_id)
         VALUES ($1, 'entity', $2, 'tinbox', $3, $3, 'owner')",
    )
    .bind(id)
    .bind(format!("tinbox-{id}"))
    .bind(PgTimestamp::from(hour(0)))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_session(
    pool: &PgPool,
    name: &str,
    start: Timestamp,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    seed_session_as(pool, name, start, "owner", "private").await
}

async fn seed_session_as(
    pool: &PgPool,
    name: &str,
    start: Timestamp,
    owner: &str,
    visibility: &str,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    let mut tx = deferred(pool).await?;
    let conversation: Uuid = sqlx::query_scalar(
        "INSERT INTO rh_conversations (session_key, agent, channel, title, owner_user_id)
         VALUES ($1, 'rivet', 'cli', 'repeats', $2) RETURNING id",
    )
    .bind(format!("claude-code:repeats-{name}-{}", Uuid::new_v4()))
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE rh_conversations SET visibility = $2 WHERE id = $1")
        .bind(conversation)
        .bind(visibility)
        .execute(&mut *tx)
        .await?;
    let summary = sqlx::query_scalar(
        "INSERT INTO rh_summaries (conversation_id, content, kind, earliest_at, latest_at, owner_user_id)
         VALUES ($1, 'leaf', 'leaf', $2, $3, $4) RETURNING id",
    )
    .bind(conversation)
    .bind(PgTimestamp::from(start))
    .bind(PgTimestamp::from(start + SignedDuration::from_hours(1)))
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((summary, conversation))
}

async fn seed_seen(
    pool: &PgPool,
    entity: Uuid,
    summary: Uuid,
    at: Timestamp,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rh_entity_type_seen (entity_id, summary_id, type_name, observed_at, owner_user_id)
         VALUES ($1, $2, 'host', $3, 'owner')",
    )
    .bind(entity)
    .bind(summary)
    .bind(PgTimestamp::from(at))
    .execute(pool)
    .await
    .map(drop)
}

async fn seed_open_entity(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let mut tx = deferred(pool).await?;
    sqlx::query(
        "INSERT INTO rh_topics (id, kind, slug, name, created_at, updated_at, owner_user_id)
         VALUES ($1, 'entity', $2, 'tinbox', $3, $3, 'phil')",
    )
    .bind(id)
    .bind(format!("tinbox-{id}"))
    .bind(PgTimestamp::from(hour(0)))
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE rh_topics SET visibility = 'crew' WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_fact(pool: &PgPool, entity: Uuid, key: &str) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO rh_entity_facts (id, topic_id, key, created_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(entity)
    .bind(key)
    .bind(PgTimestamp::from(hour(0)))
    .execute(pool)
    .await?;
    Ok(id)
}

async fn writer(
    pool: &PgPool,
    fact: Uuid,
    value: &str,
    at: Timestamp,
    recorded_at: Timestamp,
) -> Result<Uuid, sqlx::Error> {
    claim_as(pool, fact, value, (at, recorded_at), "owner", "private").await
}

async fn writer_as(
    pool: &PgPool,
    fact: Uuid,
    value: &str,
    at: Timestamp,
    owner: &str,
    visibility: &str,
) -> Result<Uuid, sqlx::Error> {
    claim_as(pool, fact, value, (at, at), owner, visibility).await
}

async fn claim_as(
    pool: &PgPool,
    fact: Uuid,
    value: &str,
    (at, recorded_at): (Timestamp, Timestamp),
    owner: &str,
    visibility: &str,
) -> Result<Uuid, sqlx::Error> {
    let (summary, _) = seed_session_as(pool, "claim", at, owner, visibility).await?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO rh_entity_fact_claims
            (id, fact_id, value, actor, pinned, session_id, summary_id, at, recorded_at,
             owner_user_id, settled)
         SELECT $1, $2, $3, 'wiki-writer', false, c.session_key, s.id, $5, $6, $7, true
           FROM rh_summaries s JOIN rh_conversations c ON c.id = s.conversation_id
          WHERE s.id = $4",
    )
    .bind(id)
    .bind(fact)
    .bind(value)
    .bind(summary)
    .bind(PgTimestamp::from(at))
    .bind(PgTimestamp::from(recorded_at))
    .bind(owner)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO rh_entity_type_seen (entity_id, summary_id, type_name, observed_at, owner_user_id)
         SELECT f.topic_id, $2, 'host', $3, $4 FROM rh_entity_facts f WHERE f.id = $1",
    )
    .bind(fact)
    .bind(summary)
    .bind(PgTimestamp::from(at))
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn you(
    pool: &PgPool,
    fact: Uuid,
    value: &str,
    pinned: bool,
    at: Timestamp,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO rh_entity_fact_claims
            (id, fact_id, value, actor, pinned, at, recorded_at, owner_user_id)
         VALUES ($1, $2, $3, 'you', $4, $5, $5, 'owner')",
    )
    .bind(id)
    .bind(fact)
    .bind(value)
    .bind(pinned)
    .bind(PgTimestamp::from(at))
    .execute(pool)
    .await?;
    Ok(id)
}

async fn deferred(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('rivet.defer_embed_enqueue', 'on', true)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

fn hour(count: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + SignedDuration::from_hours(490_000 + count)
}

async fn skipped_floor_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    say(&memory, &pool, entity, hour(5), &[("k2", "v2", hour(5))]).await?;
    say(&memory, &pool, entity, hour(25), &[("k2", "v2", hour(25))]).await?;
    let (later_summary, conv) = seed_session_as(&pool, "s1", hour(20), "owner", "private").await?;
    let earlier_summary = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO rh_summaries (id, conversation_id, kind, depth, content, message_count,
                                   earliest_at, latest_at, model, pipeline_version, created_at,
                                   owner_user_id)
         VALUES ($1, $2, 'leaf', 0, 'earlier', 1, $3, $3, 'test', 6, $3, 'owner')",
    )
    .bind(earlier_summary)
    .bind(conv)
    .bind(PgTimestamp::from(hour(10)))
    .execute(&pool)
    .await?;
    apply(
        &memory,
        entity,
        &rewrite(later_summary, conv, hour(20), &[("k1", "v1", hour(20))]),
    )
    .await?;
    apply(
        &memory,
        entity,
        &rewrite(
            earlier_summary,
            conv,
            hour(10),
            &[("k1", "v1", hour(10)), ("k2", "v2", hour(10))],
        ),
    )
    .await?;
    let session_key: String =
        sqlx::query_scalar("SELECT session_key FROM rh_conversations WHERE id = $1")
            .bind(conv)
            .fetch_one(&pool)
            .await?;
    let link_at = memory
        .session_links()
        .await?
        .into_iter()
        .find(|link| {
            link.entity == TopicId::from_uuid(entity) && link.session.as_str() == session_key
        })
        .map(|link| link.at);
    assert_eq!(
        link_at,
        Some(hour(10)),
        "a skipped repeat must not lower the session floor and hide the claim that dates the link"
    );
    Ok(())
}

async fn lock_order_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let (summary, conv) = seed_session_as(&pool, "lock", hour(10), "owner", "private").await?;
    let small = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let memory =
        PostgresMemory::new(small.clone()).with_wiki_directory(directory.path().to_path_buf());
    let mut lease = memory.lease_entity(entity).await?;
    let (task, released) = {
        let held =
            memory_postgres::wiki_writer::WikiRepository::new(directory.path().to_path_buf())
                .lock()
                .await?;
        let body = rewrite(summary, conv, hour(10), &[("ram", "64 GB", hour(10))]);
        let task = tokio::spawn(Scope::Maintenance.run(async move {
            let out = lease.apply(&body, hour(10)).await;
            let released = lease.release().await;
            out.and(released)
        }));
        #[cfg_attr(
            dylint_lib = "rr_lints",
            expect(sleep, reason = "let apply block on the wiki repository lock")
        )]
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let probe: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&small).await?;
        assert_eq!(
            probe, 1,
            "apply must wait for the wiki repository lock before checking out a pool connection"
        );
        (task, held.release().await)
    };
    released?;
    task.await??;
    Ok(())
}
