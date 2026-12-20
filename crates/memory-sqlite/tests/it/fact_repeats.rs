use jiff::SignedDuration;
use jiff::Timestamp;
use kernel::facts::FactChange;
use kernel::facts::FactStore;
use kernel::facts::facts_as_of;
use kernel::facts::timeline;
use kernel::memory::NewSummary;
use kernel::memory::SummaryKind;
use kernel::memory::SummaryStore;
use kernel::topics::TopicId;
use kernel::wiki::entity_pass::EntityStore;
use kernel::wiki::entity_pass::FactState;
use kernel::wiki::entity_pass::PreparedFact;
use kernel::wiki::entity_pass::StoredRewrite;
use memory_sqlite::SqliteStore;
use tempfile::TempDir;
use testkit::wiki_files::CONVERSATION;
use uuid::Uuid;

use crate::common::TestResult;

struct Opened {
    _dir: TempDir,
    store: SqliteStore,
    entity: Uuid,
}

#[tokio::test]
async fn a_rewrite_claims_the_first_and_latest_of_each_run() -> TestResult {
    let opened = open().await?;
    let said = ["8 GB", "8 GB", "8 GB", "16 GB", "16 GB", "8 GB"];
    for (day, ram) in (1_u32..).zip(said) {
        say(&opened, day, "ram", ram, day).await?;
    }
    let claims = opened
        .store
        .claims(TopicId::from_uuid(opened.entity))
        .await?;
    let ram: Vec<(&str, Timestamp)> = claims
        .iter()
        .filter(|claim| claim.key.as_str() == "ram")
        .map(|claim| (claim.value.as_str(), claim.at))
        .collect();
    assert_eq!(
        ram,
        [
            ("8 GB", day(1)?),
            ("8 GB", day(3)?),
            ("16 GB", day(4)?),
            ("16 GB", day(5)?),
            ("8 GB", day(6)?),
        ],
        "each run keeps its first and its latest claim"
    );
    Ok(())
}

#[tokio::test]
async fn a_late_value_inside_a_run_leaves_the_run_value_current() -> TestResult {
    let opened = open().await?;
    say(&opened, 1, "role", "db", 1).await?;
    say(&opened, 3, "role", "db", 3).await?;
    say(&opened, 2, "role", "compute", 2).await?;
    let claims = opened
        .store
        .claims(TopicId::from_uuid(opened.entity))
        .await?;
    let role: Vec<_> = claims
        .into_iter()
        .filter(|claim| claim.key.as_str() == "role")
        .collect();
    let state = facts_as_of(&role, None);
    assert_eq!(
        state.first().map(|fact| (fact.value.as_str(), fact.since)),
        Some(("db", day(3)?))
    );
    let became: Vec<String> = timeline(&role, None)
        .into_iter()
        .rev()
        .filter_map(|event| match event.change {
            FactChange::Became { value, .. } => Some(value.as_str().to_owned()),
            FactChange::Pinned { .. } | FactChange::Disputed { .. } => None,
        })
        .collect();
    assert_eq!(became, ["db", "compute", "db"]);
    Ok(())
}

#[tokio::test]
async fn replaying_a_claim_at_a_tied_time_keeps_the_current_value() -> TestResult {
    let opened = open().await?;
    say(&opened, 1, "role", "db", 1).await?;
    say(&opened, 2, "role", "compute", 1).await?;
    let current = |claims: Vec<kernel::facts::Claim>| {
        let role: Vec<_> = claims
            .into_iter()
            .filter(|claim| claim.key.as_str() == "role")
            .collect();
        facts_as_of(&role, None)
            .first()
            .map(|fact| fact.value.as_str().to_owned())
    };
    let topic = TopicId::from_uuid(opened.entity);
    assert_eq!(
        current(opened.store.claims(topic).await?).as_deref(),
        Some("compute")
    );
    restate(&opened, 1, "role", "db", 1).await?;
    assert_eq!(
        current(opened.store.claims(topic).await?).as_deref(),
        Some("compute"),
        "replaying the same claim keeps its place"
    );
    Ok(())
}

#[tokio::test]
async fn a_skipped_repeat_does_not_poison_session_link_dating() -> TestResult {
    let opened = open().await?;
    say(&opened, 1, "k2", "v2", 1).await?;
    say(&opened, 2, "k2", "v2", 5).await?;
    let conv: Uuid = "00000000-0000-4000-8000-000000000299".parse()?;
    let later: Uuid = "00000000-0000-4000-8000-000000000198".parse()?;
    let earlier: Uuid = "00000000-0000-4000-8000-000000000197".parse()?;
    seed_conversation(&opened, conv).await?;
    seed_summary(&opened, conv, later, 4).await?;
    seed_summary(&opened, conv, earlier, 2).await?;
    apply_facts(&opened, conv, later, 4, &[("k1", "v1")]).await?;
    apply_facts(&opened, conv, earlier, 2, &[("k1", "v1"), ("k2", "v2")]).await?;
    let session = format!("claude-code:{conv}");
    let link_at = opened
        .store
        .session_links()
        .await?
        .into_iter()
        .find(|link| {
            link.entity == TopicId::from_uuid(opened.entity) && link.session.as_str() == session
        })
        .map(|link| link.at);
    assert_eq!(
        link_at,
        Some(day(2)?),
        "a skipped repeat must not lower the session floor and hide the claim that dates the link"
    );
    Ok(())
}

async fn seed_conversation(opened: &Opened, conv: Uuid) -> TestResult {
    let created = conv.to_string();
    opened
        .store
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO ros_conversations
                    (id, session_key, agent, title, created_at, updated_at, owner_user_id)
                 VALUES (?1, 'claude-code:' || ?1, 'rivet', 'repeats', '2026-10-10T12:00:00.000Z',
                         '2026-10-10T12:00:00.000Z', 'owner')",
                [created],
            )
            .map_err(|source| memory_sqlite::SqliteError::Query {
                operation: "repeat session",
                source,
            })?;
            Ok(())
        })
        .await?;
    Ok(())
}

async fn seed_summary(opened: &Opened, conv: Uuid, id: Uuid, on: u32) -> TestResult {
    let stamp = day(on)?;
    opened
        .store
        .write_summary(NewSummary {
            id,
            conversation_id: conv,
            kind: SummaryKind::Leaf,
            depth: 0,
            content: "Repeat prose.".to_owned(),
            message_count: 0,
            earliest_at: stamp,
            latest_at: stamp,
            model: "fixture".to_owned(),
            pipeline_version: 6,
            created_at: stamp,
            sources: Vec::new(),
            child_ids: Vec::new(),
        })
        .await?;
    Ok(())
}

async fn apply_facts(
    opened: &Opened,
    conv: Uuid,
    summary_id: Uuid,
    on: u32,
    facts: &[(&str, &str)],
) -> TestResult {
    let when = day(on)?;
    let body = StoredRewrite {
        seen: None,
        summary: "Repeat prose.".to_owned(),
        article: "Repeat article.".to_owned(),
        facts: facts
            .iter()
            .map(|(attribute, value)| PreparedFact {
                attribute: (*attribute).to_owned(),
                value: (*value).to_owned(),
                as_of: when,
                status: FactState::Current,
                summary_id,
                conversation_id: Some(conv),
            })
            .collect(),
        history: None,
        owner: testkit::OWNER.to_owned(),
        session_at: when,
        session_id: summary_id,
        evidence: "Repeat.".to_owned(),
    };
    let mut lease = opened.store.lease_entity(opened.entity).await?;
    let applied = lease.apply(&body, when).await;
    lease.release().await?;
    applied?;
    Ok(())
}

async fn open() -> TestResult<Opened> {
    let dir = tempfile::tempdir()?;
    let database = dir.path().join("memory.sqlite");
    migrate::sqlite(&database)?;
    let wiki = dir.path().join("wiki");
    std::fs::create_dir(&wiki)?;
    let conn = rusqlite::Connection::open(&database)?;
    conn.execute(
        "INSERT INTO ros_conversations
            (id, session_key, agent, title, created_at, updated_at, owner_user_id)
         VALUES (?1, 'claude-code:fact-repeats', 'rivet', 'repeats', '2026-10-10T12:00:00.000Z',
                 '2026-10-10T12:00:00.000Z', 'owner')",
        [CONVERSATION],
    )?;
    let store = SqliteStore::open(&database)?.with_wiki_directory(wiki);
    let view = testkit::wiki_files::publish_entity(
        &store,
        "00000000-0000-4000-8000-0000000000a1",
        "repeatbox",
        "Repeat prose.",
        "Noted repeatbox.",
        "2026-10-10T12:00:00Z",
    )
    .await?;
    Ok(Opened {
        _dir: dir,
        store,
        entity: view.id,
    })
}

fn day(n: u32) -> TestResult<Timestamp> {
    let start: Timestamp = "2026-10-11T12:00:00Z".parse()?;
    Ok(start + SignedDuration::from_hours(24 * i64::from(n)))
}

async fn say(opened: &Opened, summary: u32, key: &str, value: &str, on: u32) -> TestResult {
    let conversation: Uuid = format!("00000000-0000-4000-8000-0000000002{summary:02}").parse()?;
    let stamp = day(on)?;
    let created = conversation.to_string();
    opened
        .store
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO ros_conversations
                    (id, session_key, agent, title, created_at, updated_at, owner_user_id)
                 VALUES (?1, 'claude-code:' || ?1, 'rivet', 'repeats', '2026-10-10T12:00:00.000Z',
                         '2026-10-10T12:00:00.000Z', 'owner')",
                [created],
            )
            .map_err(|source| memory_sqlite::SqliteError::Query {
                operation: "repeat session",
                source,
            })?;
            Ok(())
        })
        .await?;
    opened
        .store
        .write_summary(NewSummary {
            id: format!("00000000-0000-4000-8000-0000000001{summary:02}").parse()?,
            conversation_id: conversation,
            kind: SummaryKind::Leaf,
            depth: 0,
            content: "Repeat prose.".to_owned(),
            message_count: 0,
            earliest_at: stamp,
            latest_at: stamp,
            model: "fixture".to_owned(),
            pipeline_version: 6,
            created_at: stamp,
            sources: Vec::new(),
            child_ids: Vec::new(),
        })
        .await?;
    let seen = (
        opened.entity.to_string(),
        format!("00000000-0000-4000-8000-0000000001{summary:02}"),
        stamp.to_string(),
    );
    opened
        .store
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO rh_entity_type_seen (entity_id, summary_id, type_name, observed_at, owner_user_id)
                 VALUES (?1, ?2, 'host', ?3, 'owner')",
                [seen.0, seen.1, seen.2],
            )
            .map_err(|source| memory_sqlite::SqliteError::Query {
                operation: "repeat observation",
                source,
            })?;
            Ok(())
        })
        .await?;
    restate(opened, summary, key, value, on).await
}

async fn restate(opened: &Opened, summary: u32, key: &str, value: &str, on: u32) -> TestResult {
    let summary_id: Uuid = format!("00000000-0000-4000-8000-0000000001{summary:02}").parse()?;
    let when = day(on)?;
    let body = StoredRewrite {
        seen: None,
        summary: "Repeat prose.".to_owned(),
        article: "Repeat article.".to_owned(),
        facts: vec![PreparedFact {
            attribute: key.to_owned(),
            value: value.to_owned(),
            as_of: when,
            status: FactState::Current,
            summary_id,
            conversation_id: None,
        }],
        history: None,
        owner: testkit::OWNER.to_owned(),
        session_at: when,
        session_id: summary_id,
        evidence: "Repeat.".to_owned(),
    };
    let mut lease = opened.store.lease_entity(opened.entity).await?;
    let applied = lease.apply(&body, when).await;
    lease.release().await?;
    applied?;
    Ok(())
}
