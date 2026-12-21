use std::collections::HashMap;
use std::collections::HashSet;

use jiff::Timestamp;
use kernel::wiki::entity_pass::EntityStoreError;
use rusqlite::Connection;
use uuid::Uuid;

use super::{error, query};

pub(super) struct Links {
    firsts: HashMap<String, First>,
    seen: HashMap<String, Timestamp>,
}

struct First {
    order: (Timestamp, Timestamp, Uuid),
    conversation: Option<String>,
}

impl Links {
    pub(super) fn load(conn: &Connection, entity: Uuid) -> Result<Self, EntityStoreError> {
        let mut firsts: HashMap<String, First> = HashMap::new();
        let mut statement = conn
            .prepare_cached(
                "SELECT c.session_id, c.at, c.recorded_at, c.id, s.conversation_id
                   FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
                   LEFT JOIN ros_summaries s ON s.id = c.summary_id
                  WHERE f.topic_id = ?1 AND c.session_id IS NOT NULL",
            )
            .map_err(query)?;
        let rows = statement
            .query_map([entity.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(query)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(query)?;
        for (session, at, recorded_at, id, conversation) in rows {
            let order = (
                crate::time::stored(&at, "at").map_err(error)?,
                crate::time::stored(&recorded_at, "recorded_at").map_err(error)?,
                id.parse().map_err(error)?,
            );
            let first = First {
                order,
                conversation,
            };
            match firsts.get(&session) {
                Some(held) if held.order <= first.order => {}
                Some(_) | None => {
                    firsts.insert(session, first);
                }
            }
        }
        let mut seen: HashMap<String, Timestamp> = HashMap::new();
        let mut statement = conn
            .prepare_cached(
                "SELECT s.conversation_id, t.observed_at
                   FROM rh_entity_type_seen t JOIN ros_summaries s ON s.id = t.summary_id
                  WHERE t.entity_id = ?1 AND s.conversation_id IS NOT NULL",
            )
            .map_err(query)?;
        let rows = statement
            .query_map([entity.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(query)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(query)?;
        for (conversation, observed) in rows {
            let observed = crate::time::stored(&observed, "observed_at").map_err(error)?;
            seen.entry(conversation)
                .and_modify(|at| *at = (*at).min(observed))
                .or_insert(observed);
        }
        Ok(Self { firsts, seen })
    }

    pub(super) fn anchors(&self) -> HashSet<Uuid> {
        self.firsts
            .values()
            .filter(|first| {
                let (at, _, _) = first.order;
                first
                    .conversation
                    .as_ref()
                    .and_then(|conversation| self.seen.get(conversation))
                    .is_none_or(|observed| *observed > at)
            })
            .map(|first| first.order.2)
            .collect()
    }

    pub(super) fn floor(&self, session: &str, conversation: &str) -> Option<Timestamp> {
        let claimed = self.firsts.get(session).map(|first| first.order.0);
        let observed = self.seen.get(conversation).copied();
        match (claimed, observed) {
            (Some(claimed), Some(observed)) => Some(claimed.min(observed)),
            (found, None) | (None, found) => found,
        }
    }
}
