use jiff::Timestamp;
use std::str::FromStr as _;

use async_trait::async_trait;
use kernel::facts::Claim;
use kernel::facts::EntityHistory;
use kernel::facts::Evidence;
use kernel::facts::FactError;
use kernel::facts::FactId;
use kernel::facts::FactKey;
use kernel::facts::FactSession;
use kernel::facts::FactStore;
use kernel::facts::FactValue;
use kernel::facts::NewClaim;
use kernel::facts::Said;
use kernel::facts::SessionLink;
use kernel::filing::stored_keys;
use kernel::memory::Provenance;
use kernel::owner::Owner;
use kernel::topics::TopicId;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::params;
use uuid::Uuid;
use wire::capture::IMPORTED_SESSION_PREFIX;
use wire::session_id::SessionKey;

use crate::SqliteStore;
use crate::error::SqliteError;
use crate::time;

const REGISTRY_DEFAULT_OWNER: &str = "owner";

const CLAIMS_SQL: &str = "SELECT (SELECT g.id FROM rh_entity_facts g
                   WHERE g.topic_id = f.topic_id AND g.key = f.key
                   ORDER BY g.created_at, g.id LIMIT 1),
            f.key, c.value, c.actor, c.pinned, c.session_id, c.summary_id, c.evidence,
            c.at, c.recorded_at, c.owner_user_id, c.settled
       FROM rh_entity_fact_claims c
       JOIN rh_entity_facts f ON f.id = c.fact_id
      WHERE f.topic_id = ?1
      ORDER BY c.at, c.recorded_at, c.id";

const REVIEW_CLAIMS_SQL: &str = "WITH named AS (
         SELECT f.id, f.key, f.topic_id,
                first_value(f.id) OVER (PARTITION BY f.topic_id, f.key
                                        ORDER BY f.created_at, f.id) AS fact
           FROM rh_entity_facts f
     ), open AS (
         SELECT n.fact
           FROM rh_entity_fact_claims c JOIN named n ON n.id = c.fact_id
          GROUP BY n.fact
         HAVING count(DISTINCT c.value) > 1
             OR max(NOT c.settled AND c.session_id IS NOT NULL)
     )
     SELECT n.fact, n.key, c.value, c.actor, c.pinned, c.session_id, c.summary_id, c.evidence,
            c.at, c.recorded_at, c.owner_user_id, c.settled, n.topic_id
       FROM open o
       JOIN named n ON n.fact = o.fact
       JOIN rh_entity_fact_claims c ON c.fact_id = n.id
      ORDER BY n.topic_id, c.at, c.recorded_at, c.id";

const LINKS_SQL: &str = "SELECT f.topic_id, c.session_id, c.at
       FROM rh_entity_fact_claims c
       JOIN rh_entity_facts f ON f.id = c.fact_id
      WHERE c.session_id IS NOT NULL
     UNION ALL
     SELECT t.entity_id, rh_session_key(v.channel, v.session_key), t.observed_at
       FROM rh_entity_type_seen t
       JOIN ros_summaries s ON s.id = t.summary_id
       JOIN ros_conversations v ON v.id = s.conversation_id
      WHERE v.session_key <> ''";

const SESSION_SQL: &str = "SELECT (SELECT c.title FROM ros_conversations c
                   WHERE c.session_key IN (SELECT value FROM json_each(?1)) AND c.title IS NOT NULL
                   ORDER BY c.updated_at DESC LIMIT 1),
            min(c.created_at), max(c.updated_at),
            (SELECT count(*) FROM ros_messages m
               JOIN ros_conversations k ON k.id = m.conversation_id
              WHERE k.session_key IN (SELECT value FROM json_each(?1))),
            (SELECT i.settings FROM ros_conversations i
              WHERE i.session_key IN (SELECT value FROM json_each(?1))
                AND substr(i.session_key, 1, length(?2)) = ?2
              ORDER BY i.updated_at DESC LIMIT 1)
       FROM ros_conversations c
      WHERE c.session_key IN (SELECT value FROM json_each(?1))";

pub(crate) struct ClaimRow {
    fact: String,
    key: String,
    value: String,
    actor: String,
    pinned: bool,
    session: Option<String>,
    summary: Option<String>,
    evidence: Option<String>,
    at: String,
    recorded_at: String,
    owner: String,
    settled: bool,
}

pub(crate) fn read_claim(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClaimRow> {
    Ok(ClaimRow {
        fact: row.get(0)?,
        key: row.get(1)?,
        value: row.get(2)?,
        actor: row.get(3)?,
        pinned: row.get(4)?,
        session: row.get(5)?,
        summary: row.get(6)?,
        evidence: row.get(7)?,
        at: row.get(8)?,
        recorded_at: row.get(9)?,
        owner: row.get(10)?,
        settled: row.get(11)?,
    })
}

fn unavailable(error: impl std::error::Error + Send + Sync + 'static) -> FactError {
    FactError::Unavailable(Box::new(error))
}

fn failed(operation: &'static str) -> impl FnOnce(rusqlite::Error) -> FactError {
    move |source| unavailable(SqliteError::Query { operation, source })
}

fn invalid(field: &str, error: impl std::fmt::Display) -> FactError {
    unavailable(SqliteError::Invalid {
        message: format!("stored {field} is invalid: {error}"),
    })
}

fn said(row: &ClaimRow) -> Result<Said, FactError> {
    match (row.actor.as_str(), &row.session, &row.summary) {
        ("you", None, None) => Ok(Said::You {
            by: Owner::new(row.owner.clone()).map_err(|error| invalid("fact owner", error))?,
            pinned: row.pinned,
        }),
        ("wiki-writer", Some(session), Some(summary)) => Ok(Said::Writer {
            session: SessionKey::from_str(session)
                .map_err(|error| invalid("fact session", error))?,
            summary: Uuid::parse_str(summary).map_err(|error| invalid("fact summary", error))?,
            evidence: row.evidence.as_deref().and_then(Evidence::quote),
            settled: row.settled,
        }),
        (actor, _, _) => Err(invalid("fact actor", actor)),
    }
}

pub(crate) fn claim(row: &ClaimRow) -> Result<Claim, FactError> {
    Ok(Claim {
        fact: FactId::from_str(&row.fact).map_err(|error| invalid("fact id", error))?,
        key: FactKey::new(&row.key)?,
        value: FactValue::new(&row.value)?,
        said: said(row)?,
        at: time::stored(&row.at, "at").map_err(unavailable)?,
        recorded_at: time::stored(&row.recorded_at, "recorded_at").map_err(unavailable)?,
    })
}

fn fact_for(conn: &Connection, claim: &NewClaim) -> Result<String, FactError> {
    let entity = claim.entity.to_string();
    let found: Option<String> = conn
        .query_row(
            "SELECT id FROM rh_entity_facts WHERE topic_id = ?1 AND key = ?2
              ORDER BY created_at, id LIMIT 1",
            params![entity, claim.key.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(failed("fact lookup"))?;
    if let Some(id) = found {
        return Ok(id);
    }
    let id = FactId::random().to_string();
    conn.execute(
        "INSERT INTO rh_entity_facts (id, topic_id, key, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![
            id,
            entity,
            claim.key.as_str(),
            time::stamp(Timestamp::now())
        ],
    )
    .map_err(failed("fact create"))?;
    Ok(id)
}

pub(crate) fn insert(conn: &Connection, claim: &NewClaim) -> Result<(), FactError> {
    let fact = fact_for(conn, claim)?;
    let (actor, pinned, session, summary, evidence, by, settled) = match &claim.said {
        Said::You { by, pinned } => ("you", *pinned, None, None, None, Some(by.as_str()), false),
        Said::Writer {
            session,
            summary,
            evidence,
            settled,
        } => (
            "wiki-writer",
            false,
            Some(session.as_str()),
            Some(summary.to_string()),
            evidence.as_ref().map(Evidence::as_str),
            None,
            *settled,
        ),
    };
    conn.execute(
        "INSERT INTO rh_entity_fact_claims (id, fact_id, value, actor, pinned, session_id, summary_id,
                                            evidence, at, recorded_at, owner_user_id, settled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                 coalesce(?11, (SELECT k.owner_user_id FROM ros_summaries s
                                  JOIN ros_conversations k ON k.id = s.conversation_id
                                 WHERE s.id = ?7), ?12), ?13)
         ON CONFLICT (fact_id, summary_id) WHERE summary_id IS NOT NULL DO UPDATE
            SET value = excluded.value, evidence = excluded.evidence, at = excluded.at,
                recorded_at = CASE
                    WHEN rh_entity_fact_claims.value = excluded.value
                         AND rh_instant(rh_entity_fact_claims.at) = rh_instant(excluded.at)
                    THEN rh_entity_fact_claims.recorded_at ELSE excluded.recorded_at END,
                settled = excluded.settled",
        params![
            Uuid::new_v4().to_string(),
            fact,
            claim.value.as_str(),
            actor,
            pinned,
            session,
            summary,
            evidence,
            time::stamp(claim.at),
            time::stamp(Timestamp::now()),
            by.or_else(|| claim.owner.as_ref().map(Owner::as_str)),
            REGISTRY_DEFAULT_OWNER,
            settled,
        ],
    )
    .map_err(failed("fact claim"))?;
    Ok(())
}

fn session_row(conn: &Connection, session: &SessionKey) -> Result<Option<FactSession>, FactError> {
    let keys = serde_json::to_string(&stored_keys(session.as_str()))
        .map_err(|error| invalid("session keys", error))?;
    let row: (
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
    ) = conn
        .query_row(SESSION_SQL, params![keys, IMPORTED_SESSION_PREFIX], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(failed("fact sessions"))?;
    let (title, Some(started), Some(last), messages, imported) = row else {
        return Ok(None);
    };
    let provenance = imported
        .map(|settings| {
            serde_json::from_str::<wire::JsonObject>(&settings)
                .map(|settings| Provenance::from_settings(&settings))
                .map_err(|source| {
                    unavailable(SqliteError::StoredJson {
                        column: "settings",
                        source,
                    })
                })
        })
        .transpose()?;
    Ok(Some(FactSession {
        session: session.clone(),
        title,
        started_at: time::stored(&started, "created_at").map_err(unavailable)?,
        last_at: time::stored(&last, "updated_at").map_err(unavailable)?,
        messages: u64::try_from(messages)
            .map_err(|error| unavailable(SqliteError::Count(error)))?,
        provenance,
    }))
}

impl SqliteStore {
    async fn facts<T, F>(&self, operation: &'static str, work: F) -> Result<T, FactError>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<T, FactError> + Send + 'static,
    {
        self.with_conn(move |conn| {
            let tx =
                crate::summary_replace::immediate(conn).map_err(SqliteError::query(operation))?;
            let done = work(&tx);
            if done.is_ok() {
                tx.commit().map_err(SqliteError::query(operation))?;
            }
            Ok(done)
        })
        .await
        .map_err(unavailable)?
    }
}

#[async_trait]
impl FactStore for SqliteStore {
    async fn assert_facts(&self, claims: &[NewClaim]) -> Result<(), FactError> {
        let claims = claims.to_vec();
        self.facts("fact claim", move |conn| {
            for claim in &claims {
                if let Said::Writer { summary, .. } = &claim.said {
                    let input = crate::summary_replace::shared(conn, *summary).map_err(
                        |error| match error {
                            crate::summary_replace::FenceError::Reference(error) => {
                                FactError::SummaryReference(error)
                            }
                            crate::summary_replace::FenceError::Query(error) => {
                                failed("fact source")(error)
                            }
                        },
                    )?;
                    if claim
                        .owner
                        .as_ref()
                        .is_some_and(|owner| Some(owner.as_str()) != input.owner.as_deref())
                    {
                        return Err(
                            kernel::memory::summary_reference::SummaryReferenceError::Stale(
                                *summary,
                            )
                            .into(),
                        );
                    }
                }
                insert(conn, claim)?;
            }
            Ok(())
        })
        .await
    }

    async fn claims(&self, entity: TopicId) -> Result<Vec<Claim>, FactError> {
        let entity = entity.to_string();
        self.facts("fact claims", move |conn| claims_on(conn, &entity))
            .await
    }

    async fn review_claims(&self) -> Result<Vec<(TopicId, Claim)>, FactError> {
        self.facts("review claims", move |conn| {
            let rows = conn
                .prepare(REVIEW_CLAIMS_SQL)
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| Ok((row.get::<_, String>(12)?, read_claim(row)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(failed("review claims"))?;
            rows.iter()
                .map(|(entity, row)| {
                    Ok((
                        TopicId::from_str(entity).map_err(|error| invalid("fact entity", error))?,
                        claim(row)?,
                    ))
                })
                .collect()
        })
        .await
    }

    async fn session_links(&self) -> Result<Vec<SessionLink>, FactError> {
        self.facts("fact links", move |conn| {
            let rows = conn
                .prepare(LINKS_SQL)
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(failed("fact links"))?;
            let mut earliest: std::collections::BTreeMap<(TopicId, SessionKey), Timestamp> =
                std::collections::BTreeMap::new();
            for (entity, session, at) in rows {
                #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
                let Ok(session) = SessionKey::from_str(&session) else {
                    continue;
                };
                let entity =
                    TopicId::from_str(&entity).map_err(|error| invalid("fact entity", error))?;
                let at = time::stored(&at, "fact link time").map_err(unavailable)?;
                earliest
                    .entry((entity, session))
                    .and_modify(|seen| *seen = (*seen).min(at))
                    .or_insert(at);
            }
            Ok(earliest
                .into_iter()
                .map(|((entity, session), at)| SessionLink {
                    entity,
                    session,
                    at,
                })
                .collect())
        })
        .await
    }

    async fn fact_sessions(&self, sessions: &[SessionKey]) -> Result<Vec<FactSession>, FactError> {
        let sessions = sessions.to_vec();
        self.facts("fact sessions", move |conn| {
            let mut found = Vec::new();
            for session in &sessions {
                found.extend(session_row(conn, session)?);
            }
            Ok(found)
        })
        .await
    }

    async fn entity_history(&self, entity: TopicId) -> Result<Vec<EntityHistory>, FactError> {
        self.facts("entity history", move |conn| history(conn, entity))
            .await
    }
}

pub(crate) fn claims_on(conn: &Connection, entity: &str) -> Result<Vec<Claim>, FactError> {
    let rows = conn
        .prepare(CLAIMS_SQL)
        .and_then(|mut statement| {
            statement
                .query_map([entity], read_claim)?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(failed("fact claims"))?;
    rows.iter().map(claim).collect()
}

fn history(conn: &Connection, entity: TopicId) -> Result<Vec<EntityHistory>, FactError> {
    let mut statement = conn
        .prepare(
            "SELECT h.sentence, coalesce(s.latest_at, h.session_on || 'T00:00:00Z') AS at,
                rh_session_key(c.channel, c.session_key)
         FROM rh_entity_history h
         LEFT JOIN ros_summaries s ON s.id = h.summary_id
         LEFT JOIN ros_conversations c ON c.id = coalesce(h.conversation_id, s.conversation_id)
         WHERE h.entity_id = ?1 ORDER BY rh_instant(at) DESC, h.summary_id DESC",
        )
        .map_err(failed("entity history"))?;
    let rows = statement
        .query_map([entity.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(failed("entity history"))?;
    rows.map(|row| {
        let (sentence, at, session) = row.map_err(failed("entity history"))?;
        Ok(EntityHistory {
            sentence,
            at: time::stored(&at, "entity history time").map_err(unavailable)?,
            session: session
                .filter(|key| !key.is_empty())
                .as_deref()
                .map(SessionKey::from_str)
                .transpose()
                .map_err(|error| invalid("entity history session", error))?,
        })
    })
    .collect()
}
