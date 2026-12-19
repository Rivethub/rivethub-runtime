use std::collections::BTreeMap;
use std::collections::HashMap;

use jiff::Timestamp;

use kernel::facts::{
    Author, Evidence, FactError, FactKey, FactValue, NewClaim, Said, StoredClaim, adds_nothing,
    facts_as_of,
};
use kernel::owner::Owner;
use kernel::topics::TopicId;
use kernel::wiki::entity_pass::{EntityStoreError, FactState, LiveFact, PreparedFact};
use rusqlite::{Connection, OptionalExtension as _, params};
use uuid::Uuid;
use wire::session_id::SessionKey;

use super::links::Links;
use super::{error, query};
use crate::facts;

pub(super) struct Current {
    pub(super) facts: Vec<LiveFact>,
    pub(super) fixed: Vec<String>,
}

pub(super) fn current(conn: &Connection, entity: Uuid) -> Result<Current, EntityStoreError> {
    let claims = facts::claims_on(conn, &entity.to_string()).map_err(error)?;
    let states = facts_as_of(&claims, None);
    let fixed = states
        .iter()
        .filter(|state| state.pinned)
        .map(|state| state.key.as_str().to_owned())
        .collect();
    let facts = states
        .into_iter()
        .map(|state| LiveFact {
            attribute: state.key.as_str().to_owned(),
            value: state.value.as_str().to_owned(),
            as_of: state.since,
            status: FactState::Current,
        })
        .collect();
    Ok(Current { facts, fixed })
}

pub(super) fn assert_snapshot(
    conn: &Connection,
    entity: Uuid,
    snapshot: &[PreparedFact],
    evidence: &str,
    owner: &str,
) -> Result<(), EntityStoreError> {
    if snapshot.is_empty() {
        return Ok(());
    }
    let owner = Owner::new(owner.to_owned()).map_err(error)?;
    let evidence = Evidence::quote(evidence);
    let planned = planned(snapshot)?;
    let keys: Vec<String> = planned
        .iter()
        .map(|(key, _, _)| key.as_str().to_owned())
        .collect();
    let mut held = held_claims(conn, entity, &keys)?;
    let links = Links::load(conn, entity)?;
    let now = Timestamp::now();
    let mut sessions: HashMap<Uuid, (SessionKey, Option<Timestamp>)> = HashMap::new();
    for (key, value, fact) in planned {
        let (session, floor) = match sessions.entry(fact.summary_id) {
            std::collections::hash_map::Entry::Occupied(found) => found.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let (session, conversation) = session(conn, fact.summary_id)?;
                let floor = links.floor(session.as_str(), &conversation);
                slot.insert((session, floor))
            }
        };
        let dates_link = floor.is_none_or(|floor| fact.as_of < floor);
        *floor = Some(floor.map_or(fact.as_of, |floor| floor.min(fact.as_of)));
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
                    owner: owner.as_str().to_owned(),
                    spaces: Vec::new(),
                },
                kept: false,
            };
            if adds_nothing(&known.claims, &stated) {
                continue;
            }
            known.claims.push(stated);
            known.summaries.push(fact.summary_id);
        }
        facts::insert(
            conn,
            &NewClaim {
                entity: TopicId::from_uuid(entity),
                key,
                value,
                said: Said::Writer {
                    session: session.clone(),
                    summary: fact.summary_id,
                    evidence: evidence.clone(),
                    settled: true,
                },
                owner: Some(owner.clone()),
                at: fact.as_of,
            },
        )
        .map_err(error)?;
    }
    drop_repeats(conn, entity, &keys)
}

fn said_before(claims: &[StoredClaim], session: &str, value: &str) -> bool {
    claims.iter().any(|claim| {
        claim.value == value
            && matches!(&claim.author, Author::Session { session: from, .. } if from == session)
    })
}

fn planned(
    snapshot: &[PreparedFact],
) -> Result<Vec<(FactKey, FactValue, &PreparedFact)>, EntityStoreError> {
    let mut planned = Vec::new();
    for fact in snapshot {
        let key = match FactKey::new(&fact.attribute) {
            Ok(key) => key,
            Err(failure @ (FactError::EmptyKey | FactError::TooLong { .. })) => {
                tracing::info!(attribute = %fact.attribute, %failure, "skipped an invalid fact key");
                continue;
            }
            Err(
                failure @ (FactError::EmptyValue
                | FactError::SummaryReference(_)
                | FactError::Unavailable(_)),
            ) => {
                return Err(error(failure));
            }
        };
        let value: String = fact.value.trim().chars().take(400).collect();
        if value.is_empty() {
            continue;
        }
        let value = FactValue::new(&value).map_err(error)?;
        planned.push((key, value, fact));
    }
    Ok(planned)
}

#[derive(Default)]
struct HeldFact {
    claims: Vec<StoredClaim>,
    summaries: Vec<Uuid>,
}

struct HeldRow {
    key: String,
    id: String,
    value: String,
    at: String,
    recorded_at: String,
    summary: Option<String>,
    session: Option<String>,
    pinned: bool,
    settled: bool,
    owner: String,
}

fn held_claims(
    conn: &Connection,
    entity: Uuid,
    keys: &[String],
) -> Result<BTreeMap<String, HeldFact>, EntityStoreError> {
    let keys = serde_json::to_string(keys).map_err(error)?;
    let mut statement = conn
        .prepare_cached(
            "SELECT f.key, c.id, c.value, c.at, c.recorded_at, c.summary_id, c.session_id,
                    c.pinned, c.settled, c.owner_user_id
               FROM rh_entity_facts f JOIN rh_entity_fact_claims c ON c.fact_id = f.id
              WHERE f.topic_id = ?1 AND f.key IN (SELECT value FROM json_each(?2))",
        )
        .map_err(query)?;
    let rows = statement
        .query_map(params![entity.to_string(), keys], |row| {
            Ok(HeldRow {
                key: row.get(0)?,
                id: row.get(1)?,
                value: row.get(2)?,
                at: row.get(3)?,
                recorded_at: row.get(4)?,
                summary: row.get(5)?,
                session: row.get(6)?,
                pinned: row.get(7)?,
                settled: row.get(8)?,
                owner: row.get(9)?,
            })
        })
        .map_err(query)?
        .collect::<rusqlite::Result<Vec<HeldRow>>>()
        .map_err(query)?;
    let mut held: BTreeMap<String, HeldFact> = BTreeMap::new();
    for row in rows {
        let fact = held.entry(row.key).or_default();
        if let Some(summary) = row.summary {
            fact.summaries.push(summary.parse().map_err(error)?);
        }
        fact.claims.push(StoredClaim {
            id: row.id.parse().map_err(error)?,
            value: row.value,
            at: crate::time::stored(&row.at, "at").map_err(error)?,
            recorded_at: crate::time::stored(&row.recorded_at, "recorded_at").map_err(error)?,
            author: match row.session {
                None => Author::Person { pinned: row.pinned },
                Some(session) => Author::Session {
                    session,
                    settled: row.settled,
                    owner: row.owner,
                    spaces: Vec::new(),
                },
            },
            kept: false,
        });
    }
    Ok(held)
}

fn drop_repeats(conn: &Connection, entity: Uuid, keys: &[String]) -> Result<(), EntityStoreError> {
    let mut held = held_claims(conn, entity, keys)?;
    let anchors = Links::load(conn, entity)?.anchors();
    for claim in held.values_mut().flat_map(|fact| fact.claims.iter_mut()) {
        claim.kept = anchors.contains(&claim.id);
    }
    let gone: Vec<String> = held
        .values()
        .flat_map(|fact| kernel::facts::repeats(&fact.claims))
        .map(|id| id.to_string())
        .collect();
    if gone.is_empty() {
        return Ok(());
    }
    let gone = serde_json::to_string(&gone).map_err(error)?;
    conn.execute(
        "DELETE FROM rh_entity_fact_claims WHERE id IN (SELECT value FROM json_each(?1))",
        [gone],
    )
    .map_err(query)?;
    Ok(())
}

fn session(conn: &Connection, summary: Uuid) -> Result<(SessionKey, String), EntityStoreError> {
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT rh_session_key(c.channel, c.session_key), c.id
               FROM ros_summaries s
               JOIN ros_conversations c ON c.id = s.conversation_id
              WHERE s.id = ?1",
            [summary.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(query)?;
    let (key, conversation) = found.filter(|(key, _)| !key.is_empty()).ok_or_else(|| {
        error(std::io::Error::other(format!(
            "summary {summary} has no session"
        )))
    })?;
    Ok((key.parse().map_err(error)?, conversation))
}
