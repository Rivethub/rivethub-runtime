#![cfg(test)]

use jiff::SignedDuration;
use jiff::Timestamp;
use kernel::facts::FactStore;
use kernel::facts::facts_as_of;
use kernel::tenancy::Scope;
use kernel::topics::TopicId;
use kernel::wiki::entity_pass::EntityStore;
use kernel::wiki::entity_pass::FactState;
use kernel::wiki::entity_pass::PreparedFact;
use kernel::wiki::entity_pass::StoredRewrite;
use memory_postgres::PostgresMemory;
use memory_postgres::time::PgTimestamp;
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_rewrite_claims_a_fact_only_when_its_value_starts_or_changes(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(restatement_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn the_builder_reads_the_same_current_facts_as_the_full_history(pool: PgPool) -> TestResult {
    Scope::Maintenance.run(current_case(pool)).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn pruning_keeps_first_values_and_changes_and_removes_only_repeats(
    pool: PgPool,
) -> TestResult {
    Scope::Maintenance.run(prune_case(pool)).await
}

async fn restatement_case(pool: PgPool) -> TestResult {
    let entity = seed_entity(&pool).await?;
    let directory = tempfile::tempdir()?;
    let memory =
        PostgresMemory::new(pool.clone()).with_wiki_directory(directory.path().to_path_buf());
    let said = [
        ("8 GB", "8 GB"),
        ("8 GB", "8 GB"),
        ("16 GB", "8 GB"),
        ("16 GB", "8 GB"),
        ("8 GB", "8 GB"),
    ];
    let mut sessions = Vec::new();
    for (day, (ram, disk)) in (1_i64..).zip(said) {
        let session_at = hour(day * 24);
        let (summary, conversation) = seed_session(&pool, &format!("s{day}"), session_at).await?;
        seed_seen(&pool, entity, summary, session_at).await?;
        let body = rewrite(
            summary,
            conversation,
            session_at,
            &[("ram", ram, session_at), ("disk", disk, hour(24))],
        );
        apply(&memory, entity, &body).await?;
        sessions.push((summary, conversation, session_at));
    }
    assert_eq!(
        values(&pool, entity, "ram").await?,
        ["8 GB", "16 GB", "8 GB"],
        "only the first value and each change are claimed"
    );
    assert_eq!(
        values(&pool, entity, "disk").await?,
        ["8 GB"],
        "a carried fact with its first time adds nothing"
    );
    let (third, conversation, third_at) = *sessions.get(2).ok_or("third session")?;
    let again = rewrite(third, conversation, third_at, &[("ram", "32 GB", third_at)]);
    apply(&memory, entity, &again).await?;
    assert_eq!(
        values(&pool, entity, "ram").await?,
        ["8 GB", "32 GB", "8 GB"],
        "a rerun summary replaces its own claim"
    );
    let state = facts_as_of(&memory.claims(TopicId::from_uuid(entity)).await?, None);
    let ram = state
        .iter()
        .find(|fact| fact.key.as_str() == "ram")
        .ok_or("ram")?;
    assert_eq!(ram.value.as_str(), "8 GB");
    assert_eq!(ram.since, hour(5 * 24));
    let linked = memory
        .session_links()
        .await?
        .into_iter()
        .filter(|link| link.entity == TopicId::from_uuid(entity))
        .count();
    assert_eq!(
        linked, 5,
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
    let mut kept = Vec::new();
    kept.push(writer(&pool, ram, "8 GB", hour(1), hour(1)).await?);
    writer(&pool, ram, "8 GB", hour(2), hour(2)).await?;
    writer(&pool, ram, "8 GB", hour(1), hour(9)).await?;
    kept.push(writer(&pool, ram, "16 GB", hour(3), hour(3)).await?);
    writer(&pool, ram, "16 GB", hour(4), hour(4)).await?;
    kept.push(writer(&pool, ram, "8 GB", hour(5), hour(5)).await?);
    kept.push(writer(&pool, os, "debian", hour(1), hour(1)).await?);
    kept.push(you(&pool, os, "debian", false, hour(2)).await?);
    writer(&pool, os, "debian", hour(3), hour(3)).await?;
    let memory = PostgresMemory::new(pool.clone());
    let topic = TopicId::from_uuid(entity);
    let before = facts_as_of(&memory.claims(topic).await?, None);
    let counted = memory.fact_repeats().await?;
    assert_eq!(
        (counted.claims, counted.repeats, counted.removed),
        (9, 4, 0)
    );
    assert_eq!(
        memory.claims(topic).await?.len(),
        9,
        "counting removes nothing"
    );
    let pruned = memory.prune_fact_repeats().await?;
    assert_eq!((pruned.claims, pruned.repeats, pruned.removed), (9, 4, 4));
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
    let after = facts_as_of(&memory.claims(topic).await?, None);
    let shape = |states: &[kernel::facts::FactState]| {
        states
            .iter()
            .map(|state| {
                (
                    state.key.clone(),
                    state.value.clone(),
                    state.since,
                    state.pinned,
                    state.previous.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(&after), shape(&before));
    let again = memory.prune_fact_repeats().await?;
    assert_eq!((again.claims, again.repeats, again.removed), (5, 0, 0));
    Ok(())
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

async fn values(pool: &PgPool, entity: Uuid, key: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT c.value FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
          WHERE f.topic_id = $1 AND f.key = $2
          ORDER BY c.at, c.recorded_at, c.id",
    )
    .bind(entity)
    .bind(key)
    .fetch_all(pool)
    .await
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
    let mut tx = deferred(pool).await?;
    let conversation: Uuid = sqlx::query_scalar(
        "INSERT INTO rh_conversations (session_key, agent, channel, title, owner_user_id)
         VALUES ($1, 'rivet', 'cli', 'repeats', 'owner') RETURNING id",
    )
    .bind(format!("claude-code:repeats-{name}-{}", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await?;
    let summary = sqlx::query_scalar(
        "INSERT INTO rh_summaries (conversation_id, content, kind, earliest_at, latest_at, owner_user_id)
         VALUES ($1, 'leaf', 'leaf', $2, $3, 'owner') RETURNING id",
    )
    .bind(conversation)
    .bind(PgTimestamp::from(start))
    .bind(PgTimestamp::from(start + SignedDuration::from_hours(1)))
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
    let (summary, _) = seed_session(pool, "claim", at).await?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO rh_entity_fact_claims
            (id, fact_id, value, actor, pinned, session_id, summary_id, at, recorded_at,
             owner_user_id, settled)
         SELECT $1, $2, $3, 'wiki-writer', false, c.session_key, s.id, $5, $6, 'owner', true
           FROM rh_summaries s JOIN rh_conversations c ON c.id = s.conversation_id
          WHERE s.id = $4",
    )
    .bind(id)
    .bind(fact)
    .bind(value)
    .bind(summary)
    .bind(PgTimestamp::from(at))
    .bind(PgTimestamp::from(recorded_at))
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
