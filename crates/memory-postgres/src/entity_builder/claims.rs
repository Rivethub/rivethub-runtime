use jiff::Timestamp;
use std::collections::HashMap;

use kernel::facts::Author;
use kernel::facts::Evidence;
use kernel::facts::FactKey;
use kernel::facts::FactValue;
use kernel::facts::NewClaim;
use kernel::facts::Said;
use kernel::facts::StoredClaim;
use kernel::facts::adds_nothing;
use kernel::owner::Owner;
use kernel::topics::TopicId;
use kernel::wiki::entity_pass::EntityStoreError;
use kernel::wiki::entity_pass::FactState as FactStatus;
use kernel::wiki::entity_pass::KnownFact;
use kernel::wiki::entity_pass::LiveFact;
use kernel::wiki::entity_pass::PreparedFact;
use sqlx::PgConnection;
use sqlx::Postgres;
use sqlx::Transaction;
use uuid::Uuid;
use wire::session_id::SessionKey;

use crate::fact_repeats;
use crate::facts;

pub(super) struct CurrentFacts {
    pub facts: Vec<LiveFact>,
    pub fixed: Vec<String>,
}

pub(super) async fn current_facts(
    conn: &mut PgConnection,
    entity: Uuid,
) -> Result<CurrentFacts, EntityStoreError> {
    let values = facts::current_values(&mut *conn, &[entity])
        .await
        .map_err(fact_error)?;
    let fixed = values
        .iter()
        .filter(|value| value.pinned)
        .map(|value| value.key.clone())
        .collect();
    let facts = values
        .into_iter()
        .map(|value| LiveFact {
            attribute: value.key,
            value: value.value,
            as_of: value.since,
            status: FactStatus::Current,
        })
        .collect();
    Ok(CurrentFacts { facts, fixed })
}

pub(super) async fn known_facts(
    pool: &sqlx::PgPool,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<KnownFact>>, EntityStoreError> {
    let mut facts: HashMap<Uuid, Vec<KnownFact>> = HashMap::new();
    for value in facts::current_values(pool, ids).await.map_err(fact_error)? {
        facts.entry(value.topic).or_default().push(KnownFact {
            attribute: value.key,
            value: value.value,
        });
    }
    Ok(facts)
}

pub(super) async fn latest_values(
    pool: &sqlx::PgPool,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, String>, EntityStoreError> {
    let mut latest: HashMap<Uuid, facts::CurrentValue> = HashMap::new();
    for value in facts::current_values(pool, ids).await.map_err(fact_error)? {
        if latest
            .get(&value.topic)
            .is_none_or(|held| value.since > held.since)
        {
            latest.insert(value.topic, value);
        }
    }
    Ok(latest
        .into_iter()
        .map(|(topic, value)| (topic, value.value))
        .collect())
}

pub(super) async fn assert_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    entity: Uuid,
    snapshot: &[PreparedFact],
    evidence: &str,
    owner: &str,
) -> Result<(), EntityStoreError> {
    if snapshot.is_empty() {
        return Ok(());
    }
    let quote = Evidence::quote(evidence);
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let by = Owner::new(owner.to_owned()).ok();
    let now = Timestamp::now();
    let planned = planned(snapshot);
    let keys: Vec<String> = planned
        .iter()
        .map(|(key, _, _)| key.as_str().to_owned())
        .collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut held = fact_repeats::held_claims(&mut *tx, entity, &keys)
        .await
        .map_err(query_error)?;
    let mut sessions: HashMap<Uuid, Source> = HashMap::new();
    for (key, value, fact) in planned {
        let source = if let Some(known) = sessions.get_mut(&fact.summary_id) {
            known
        } else {
            let found = source_of(tx, entity, fact.summary_id).await?;
            sessions.entry(fact.summary_id).or_insert(found)
        };
        let dates_link = source.floor.is_none_or(|floor| fact.as_of < floor);
        let (session, spaces) = (source.session.clone(), source.spaces.clone());
        let known = held.entry(key.as_str().to_owned()).or_default();
        if said_before(&known.claims, session.as_str(), value.as_str()) {
            continue;
        }
        if !dates_link && !known.summaries.contains(&fact.summary_id) {
            let stated = StoredClaim {
                id: Uuid::new_v4(),
                value: value.as_str().to_owned(),
                at: fact.as_of,
                recorded_at: now,
                author: Author::Session {
                    session: session.as_str().to_owned(),
                    settled: true,
                    owner: owner.to_owned(),
                    spaces,
                },
                kept: false,
            };
            if adds_nothing(&known.claims, &stated) {
                continue;
            }
            known.claims.push(stated);
            known.summaries.push(fact.summary_id);
        }
        source.floor = Some(
            source
                .floor
                .map_or(fact.as_of, |floor| floor.min(fact.as_of)),
        );
        let claim = NewClaim {
            entity: TopicId::from_uuid(entity),
            key,
            value,
            said: Said::Writer {
                session,
                summary: fact.summary_id,
                evidence: quote.clone(),
                settled: true,
            },
            owner: by.clone(),
            at: fact.as_of,
        };
        facts::insert_claim(&mut *tx, &claim, now)
            .await
            .map_err(fact_error)?;
    }
    fact_repeats::drop_repeats(tx, entity, &keys)
        .await
        .map_err(super::error::fence_error)?;
    Ok(())
}

fn said_before(claims: &[StoredClaim], session: &str, value: &str) -> bool {
    claims.iter().any(|claim| {
        claim.value == value
            && matches!(&claim.author, Author::Session { session: from, .. } if from == session)
    })
}

fn planned(snapshot: &[PreparedFact]) -> Vec<(FactKey, FactValue, &PreparedFact)> {
    let mut planned = Vec::new();
    for fact in snapshot {
        #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
        let Ok(key) = FactKey::new(&fact.attribute) else {
            tracing::info!(attribute = %fact.attribute, "skipped a fact whose key does not fit");
            continue;
        };
        let Some(value) = clipped_value(&fact.value) else {
            continue;
        };
        planned.push((key, value, fact));
    }
    planned
}

struct Source {
    session: SessionKey,
    spaces: Vec<String>,
    floor: Option<Timestamp>,
}

async fn source_of(
    tx: &mut Transaction<'_, Postgres>,
    entity: Uuid,
    summary: Uuid,
) -> Result<Source, EntityStoreError> {
    let session = session_for(tx, summary).await?;
    let spaces = fact_repeats::session_spaces(&mut *tx, session.as_str())
        .await
        .map_err(query_error)?;
    let floor = fact_repeats::link_floor(&mut *tx, entity, session.as_str(), summary)
        .await
        .map_err(query_error)?;
    Ok(Source {
        session,
        spaces,
        floor,
    })
}

async fn session_for(
    conn: &mut PgConnection,
    summary: Uuid,
) -> Result<SessionKey, EntityStoreError> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT c.channel, c.session_key
           FROM rh_summaries s
           JOIN rh_conversations c ON c.id = s.conversation_id
          WHERE s.id = $1",
    )
    .bind(summary)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    let Some((channel, Some(key))) =
        row.filter(|(_, key)| key.as_deref().is_some_and(|key| !key.is_empty()))
    else {
        return Err(EntityStoreError::Query(Box::new(std::io::Error::other(
            format!("summary {summary} has no session"),
        ))));
    };
    kernel::filing::session_key(channel.as_deref(), &key)
        .parse::<SessionKey>()
        .map_err(|error| {
            EntityStoreError::Query(Box::new(std::io::Error::other(format!(
                "summary {summary} session is not a session key: {error}"
            ))))
        })
}

fn clipped_value(text: &str) -> Option<FactValue> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clipped: String = trimmed.chars().take(400).collect();
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let value = FactValue::new(&clipped).ok();
    value
}

fn fact_error(error: kernel::facts::FactError) -> EntityStoreError {
    EntityStoreError::Query(Box::new(error))
}

fn query_error(error: sqlx::Error) -> EntityStoreError {
    EntityStoreError::Query(Box::new(error))
}
