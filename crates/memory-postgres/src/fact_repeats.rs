use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

use jiff::Timestamp;
use kernel::facts::Author;
use kernel::facts::StoredClaim;
use kernel::wiki::entity_pass::ENTITY_LOCK_CLASS;
use sqlx::PgConnection;
use sqlx::Postgres;
use sqlx::Transaction;
use uuid::Uuid;

use crate::PostgresMemory;
use crate::error::Error;
use crate::summary_replace;
use crate::summary_replace::FenceError;

pub const PRUNE_BATCH: u64 = 20_000;

const HELD_SQL: &str = "WITH held AS (
         SELECT f.key, c.id, c.value, c.actor, c.pinned, c.settled, c.session_id, c.summary_id,
                c.owner_user_id, c.at, c.recorded_at
           FROM rh_entity_facts f JOIN rh_entity_fact_claims c ON c.fact_id = f.id
          WHERE f.topic_id = $1 AND f.key = ANY($2)
     ), shared AS (
         SELECT s.session_id, array_agg(DISTINCT v.visibility ORDER BY v.visibility) AS spaces
           FROM (SELECT DISTINCT session_id FROM held WHERE session_id IS NOT NULL) s
           JOIN rh_conversations v
             ON v.session_key IN (s.session_id, substring(s.session_id FROM '^claude-code:(.+)$'))
          WHERE v.visibility <> 'private'
          GROUP BY s.session_id
     )
     SELECT h.key, h.id, h.value, h.at, h.recorded_at, h.summary_id, h.owner_user_id, h.pinned,
            h.settled, h.session_id, coalesce(o.spaces, '{}') AS spaces
       FROM held h LEFT JOIN shared o ON o.session_id = h.session_id";

const SPACES_SQL: &str =
    "SELECT coalesce(array_agg(DISTINCT v.visibility ORDER BY v.visibility), '{}')
       FROM rh_conversations v
      WHERE v.session_key IN ($1, substring($1 FROM '^claude-code:(.+)$'))
        AND v.visibility <> 'private'";

const ANCHORS_SQL: &str = "WITH firsts AS (
         SELECT DISTINCT ON (c.session_id) c.id, c.at, c.summary_id, s.conversation_id
           FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
           LEFT JOIN rh_summaries s ON s.id = c.summary_id
          WHERE f.topic_id = $1 AND c.session_id IS NOT NULL
          ORDER BY c.session_id, c.at, c.recorded_at, c.id
     )
     SELECT a.id, a.summary_id FROM firsts a
      WHERE NOT EXISTS (SELECT 1 FROM rh_entity_type_seen t JOIN rh_summaries o ON o.id = t.summary_id
                         WHERE t.entity_id = $1 AND o.conversation_id = a.conversation_id
                           AND t.observed_at <= a.at)";

const COVERING_SEEN_SQL: &str = "WITH firsts AS (
         SELECT DISTINCT ON (c.session_id) c.id, c.at, s.conversation_id
           FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
           JOIN rh_summaries s ON s.id = c.summary_id
          WHERE f.topic_id = $1 AND c.session_id IS NOT NULL
          ORDER BY c.session_id, c.at, c.recorded_at, c.id
     )
     SELECT DISTINCT ON (a.conversation_id) t.summary_id
       FROM firsts a
       JOIN rh_summaries o ON o.conversation_id = a.conversation_id
       JOIN rh_entity_type_seen t ON t.summary_id = o.id
      WHERE a.id = ANY($2)
        AND t.entity_id = $1
        AND t.observed_at <= a.at
      ORDER BY a.conversation_id, t.observed_at, t.summary_id";

const FLOOR_SQL: &str = "SELECT least(
         (SELECT min(c.at) FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
           WHERE f.topic_id = $1 AND c.session_id = $2),
         (SELECT min(t.observed_at) FROM rh_entity_type_seen t
            JOIN rh_summaries o ON o.id = t.summary_id
            JOIN rh_summaries s ON s.conversation_id = o.conversation_id
           WHERE t.entity_id = $1 AND s.id = $3))";

const DROP_SQL: &str = "DELETE FROM rh_entity_fact_claims WHERE id = ANY($1)";

const FACTS_SQL: &str = "SELECT f.topic_id, f.key, count(*) AS claims
       FROM rh_entity_facts f JOIN rh_entity_fact_claims c ON c.fact_id = f.id
      GROUP BY f.topic_id, f.key
      ORDER BY f.topic_id, f.key";

const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock($1, hashtext($2))";

#[derive(sqlx::FromRow)]
struct HeldRow {
    key: String,
    id: Uuid,
    value: String,
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    at: Timestamp,
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    recorded_at: Timestamp,
    summary_id: Option<Uuid>,
    owner_user_id: String,
    pinned: bool,
    settled: bool,
    session_id: Option<String>,
    spaces: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct HeldFact {
    pub(crate) claims: Vec<StoredClaim>,
    pub(crate) summaries: Vec<Uuid>,
    pub(crate) claim_summaries: HashMap<Uuid, Uuid>,
}

pub(crate) async fn held_claims(
    conn: &mut PgConnection,
    entity: Uuid,
    keys: &[&str],
) -> Result<BTreeMap<String, HeldFact>, sqlx::Error> {
    let rows = sqlx::query_as::<_, HeldRow>(HELD_SQL)
        .bind(entity)
        .bind(keys)
        .fetch_all(&mut *conn)
        .await?;
    let mut held: BTreeMap<String, HeldFact> = BTreeMap::new();
    for row in rows {
        let fact = held.entry(row.key).or_default();
        if let Some(summary_id) = row.summary_id {
            fact.summaries.push(summary_id);
            fact.claim_summaries.insert(row.id, summary_id);
        }
        fact.claims.push(StoredClaim {
            id: row.id,
            value: row.value,
            at: row.at,
            recorded_at: row.recorded_at,
            author: match row.session_id {
                None => Author::Person { pinned: row.pinned },
                Some(session) => Author::Session {
                    session,
                    settled: row.settled,
                    owner: row.owner_user_id,
                    spaces: row.spaces,
                },
            },
            kept: false,
        });
    }
    Ok(held)
}

pub(crate) async fn session_spaces(
    conn: &mut PgConnection,
    session: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(SPACES_SQL)
        .bind(session)
        .fetch_one(&mut *conn)
        .await
}

pub(crate) async fn link_floor(
    conn: &mut PgConnection,
    entity: Uuid,
    session: &str,
    summary: Uuid,
) -> Result<Option<Timestamp>, sqlx::Error> {
    let floor: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(FLOOR_SQL)
        .bind(entity)
        .bind(session)
        .bind(summary)
        .fetch_one(&mut *conn)
        .await?;
    Ok(floor.map(jiff_sqlx::Timestamp::to_jiff))
}

struct Anchors {
    ids: HashSet<Uuid>,
    summaries: Vec<Uuid>,
}

pub(crate) async fn drop_repeats(
    tx: &mut Transaction<'_, Postgres>,
    entity: Uuid,
    keys: &[&str],
) -> Result<u64, sqlx::Error> {
    let mut held = held_claims(&mut *tx, entity, keys).await?;
    let anchors = link_anchors(&mut *tx, entity).await?;
    let gone = linked_repeats(&mut held, &anchors.ids);
    if gone.is_empty() {
        return Ok(0);
    }
    let covering = covering_seen(&mut *tx, entity, &gone).await?;
    let to_fence = fence_set(&held, &anchors, &covering, &gone);
    if !summary_replace::try_shared_visible(tx, &to_fence).await? {
        return Ok(0);
    }
    let fenced: HashSet<Uuid> = to_fence.into_iter().collect();
    let mut held = held_claims(&mut *tx, entity, keys).await?;
    let anchors = link_anchors(&mut *tx, entity).await?;
    let gone = linked_repeats(&mut held, &anchors.ids);
    if gone.is_empty() {
        return Ok(0);
    }
    let covering = covering_seen(&mut *tx, entity, &gone).await?;
    if !fence_set(&held, &anchors, &covering, &gone)
        .iter()
        .all(|id| fenced.contains(id))
    {
        return Ok(0);
    }
    drop_claims(&mut *tx, &gone).await
}

async fn link_anchors(conn: &mut PgConnection, entity: Uuid) -> Result<Anchors, sqlx::Error> {
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(ANCHORS_SQL)
        .bind(entity)
        .fetch_all(&mut *conn)
        .await?;
    let mut ids = HashSet::with_capacity(rows.len());
    let mut summaries = Vec::new();
    for (id, summary) in rows {
        ids.insert(id);
        summaries.extend(summary);
    }
    Ok(Anchors { ids, summaries })
}

async fn covering_seen(
    conn: &mut PgConnection,
    entity: Uuid,
    gone: &[Uuid],
) -> Result<Vec<Uuid>, sqlx::Error> {
    if gone.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(COVERING_SEEN_SQL)
        .bind(entity)
        .bind(gone)
        .fetch_all(&mut *conn)
        .await
}

fn fence_set(
    held: &BTreeMap<String, HeldFact>,
    anchors: &Anchors,
    covering: &[Uuid],
    gone: &[Uuid],
) -> Vec<Uuid> {
    let gone: HashSet<&Uuid> = gone.iter().collect();
    let mut summaries: BTreeSet<Uuid> = anchors
        .summaries
        .iter()
        .chain(covering.iter())
        .copied()
        .collect();
    for fact in held.values() {
        for claim in &fact.claims {
            if !gone.contains(&claim.id)
                && let Some(summary) = fact.claim_summaries.get(&claim.id)
            {
                summaries.insert(*summary);
            }
        }
    }
    summaries.into_iter().collect()
}

fn linked_repeats(held: &mut BTreeMap<String, HeldFact>, anchors: &HashSet<Uuid>) -> Vec<Uuid> {
    for claim in held.values_mut().flat_map(|fact| fact.claims.iter_mut()) {
        claim.kept |= anchors.contains(&claim.id);
    }
    held.values()
        .flat_map(|fact| kernel::facts::repeats(&fact.claims))
        .collect()
}

async fn drop_claims(conn: &mut PgConnection, ids: &[Uuid]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(DROP_SQL)
        .bind(ids)
        .execute(&mut *conn)
        .await?
        .rows_affected())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Tally {
    pub claims: u64,
    pub repeats: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct FactRepeats {
    pub shared: Tally,
    pub private: Tally,
    pub removed: u64,
}

impl FactRepeats {
    #[must_use]
    pub const fn claims(&self) -> u64 {
        self.shared.claims + self.private.claims
    }

    #[must_use]
    pub const fn repeats(&self) -> u64 {
        self.shared.repeats + self.private.repeats
    }

    fn add(&mut self, other: Self) {
        self.shared.claims += other.shared.claims;
        self.shared.repeats += other.shared.repeats;
        self.private.claims += other.private.claims;
        self.private.repeats += other.private.repeats;
        self.removed += other.removed;
    }

    fn count(&mut self, held: &BTreeMap<String, HeldFact>, repeats: &[Uuid]) {
        let repeats: HashSet<&Uuid> = repeats.iter().collect();
        for claim in held.values().flat_map(|fact| &fact.claims) {
            let tally = match &claim.author {
                Author::Session { spaces, .. } if spaces.is_empty() => &mut self.private,
                Author::Person { .. } | Author::Session { .. } => &mut self.shared,
            };
            tally.claims += 1;
            tally.repeats += u64::from(repeats.contains(&claim.id));
        }
    }
}

struct Batch {
    entity: Uuid,
    keys: Vec<String>,
}

fn batches(facts: Vec<(Uuid, String, i64)>, limit: u64) -> Vec<Batch> {
    let mut batches: Vec<Batch> = Vec::new();
    let mut size: u64 = 0;
    for (entity, key, claims) in facts {
        let claims = claims.unsigned_abs();
        match batches.last_mut() {
            Some(batch) if batch.entity == entity && size.saturating_add(claims) <= limit => {
                batch.keys.push(key);
                size += claims;
            }
            Some(_) | None => {
                batches.push(Batch {
                    entity,
                    keys: vec![key],
                });
                size = claims;
            }
        }
    }
    batches
}

impl PostgresMemory {
    pub async fn fact_repeats(&self) -> Result<FactRepeats, Error> {
        self.walk_repeats(false, PRUNE_BATCH).await
    }

    pub async fn prune_fact_repeats(&self) -> Result<FactRepeats, Error> {
        self.walk_repeats(true, PRUNE_BATCH).await
    }

    pub async fn prune_fact_repeats_by(&self, limit: u64) -> Result<FactRepeats, Error> {
        self.walk_repeats(true, limit).await
    }

    async fn walk_repeats(&self, apply: bool, limit: u64) -> Result<FactRepeats, Error> {
        let facts: Vec<(Uuid, String, i64)> = sqlx::query_as(FACTS_SQL)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| Error::operation("list facts", source))?;
        let mut found = FactRepeats::default();
        let mut anchors: Option<(Uuid, Anchors)> = None;
        for batch in batches(facts, limit) {
            if apply {
                found.add(self.prune_batch_apply(&batch).await?);
                continue;
            }
            let entity_anchors = match anchors.take() {
                Some((entity, held)) if entity == batch.entity => held,
                Some(_) | None => {
                    let mut conn = self
                        .pool
                        .acquire()
                        .await
                        .map_err(|source| Error::operation("find fact link anchors", source))?;
                    link_anchors(&mut conn, batch.entity)
                        .await
                        .map_err(|source| Error::operation("find fact link anchors", source))?
                }
            };
            found.add(self.prune_batch_dry(&batch, &entity_anchors.ids).await?);
            anchors = Some((batch.entity, entity_anchors));
        }
        Ok(found)
    }

    async fn prune_batch_dry(
        &self,
        batch: &Batch,
        anchors: &HashSet<Uuid>,
    ) -> Result<FactRepeats, Error> {
        let failed = |source| Error::operation("prune fact repeats", source);
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let keys: Vec<&str> = batch.keys.iter().map(String::as_str).collect();
        let mut held = held_claims(&mut tx, batch.entity, &keys)
            .await
            .map_err(failed)?;
        let gone = linked_repeats(&mut held, anchors);
        let mut found = FactRepeats::default();
        found.count(&held, &gone);
        tx.commit().await.map_err(failed)?;
        Ok(found)
    }

    async fn prune_batch_apply(&self, batch: &Batch) -> Result<FactRepeats, Error> {
        let failed = |source| Error::operation("prune fact repeats", source);
        let keys: Vec<&str> = batch.keys.iter().map(String::as_str).collect();
        for _ in 0..8 {
            let mut tx = self.pool.begin().await.map_err(failed)?;
            sqlx::query(LOCK_SQL)
                .bind(ENTITY_LOCK_CLASS)
                .bind(format!("id:{}", batch.entity))
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            let mut held = held_claims(&mut tx, batch.entity, &keys)
                .await
                .map_err(failed)?;
            let anchors = link_anchors(&mut tx, batch.entity).await.map_err(failed)?;
            let gone = linked_repeats(&mut held, &anchors.ids);
            if gone.is_empty() {
                let mut found = FactRepeats::default();
                found.count(&held, &gone);
                tx.commit().await.map_err(failed)?;
                return Ok(found);
            }
            let covering = covering_seen(&mut tx, batch.entity, &gone)
                .await
                .map_err(failed)?;
            let to_fence = fence_set(&held, &anchors, &covering, &gone);
            match summary_replace::shared_visible(&mut tx, &to_fence).await {
                Ok(_) => {}
                Err(FenceError::Reference(_)) => {
                    tx.rollback().await.map_err(failed)?;
                    continue;
                }
                Err(FenceError::Query(source)) => return Err(failed(source)),
            }
            let fenced: HashSet<Uuid> = to_fence.into_iter().collect();
            let mut held = held_claims(&mut tx, batch.entity, &keys)
                .await
                .map_err(failed)?;
            let anchors = link_anchors(&mut tx, batch.entity).await.map_err(failed)?;
            let gone = linked_repeats(&mut held, &anchors.ids);
            let covering = covering_seen(&mut tx, batch.entity, &gone)
                .await
                .map_err(failed)?;
            if !gone.is_empty()
                && !fence_set(&held, &anchors, &covering, &gone)
                    .iter()
                    .all(|id| fenced.contains(id))
            {
                tx.rollback().await.map_err(failed)?;
                continue;
            }
            let mut found = FactRepeats::default();
            found.count(&held, &gone);
            found.removed = drop_claims(&mut tx, &gone).await.map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            return Ok(found);
        }
        Err(failed(sqlx::Error::Io(std::io::Error::other(format!(
            "summary fence stayed stale while pruning entity {}",
            batch.entity
        )))))
    }
}
