use kernel::wiki::entity_pass::ENTITY_LOCK_CLASS;
use uuid::Uuid;

use crate::PostgresMemory;
use crate::error::Error;

const COUNT_SQL: &str = "WITH ordered AS (
         SELECT c.actor, c.pinned, c.value,
                lag(c.value) OVER (PARTITION BY f.topic_id, f.key
                                   ORDER BY c.at, c.recorded_at, c.id) AS prior
           FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
     )
     SELECT count(*) AS claims,
            count(*) FILTER (WHERE actor = 'wiki-writer' AND NOT pinned AND value = prior) AS repeats
       FROM ordered";

const TOPICS_SQL: &str = "SELECT DISTINCT topic_id FROM rh_entity_facts ORDER BY topic_id";

const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock($1, hashtext($2))";

const PRUNE_SQL: &str = "DELETE FROM rh_entity_fact_claims gone USING (
         SELECT c.id, c.actor, c.pinned, c.value,
                lag(c.value) OVER (PARTITION BY f.key ORDER BY c.at, c.recorded_at, c.id) AS prior
           FROM rh_entity_fact_claims c JOIN rh_entity_facts f ON f.id = c.fact_id
          WHERE f.topic_id = $1
     ) ordered
      WHERE gone.id = ordered.id
        AND ordered.actor = 'wiki-writer' AND NOT ordered.pinned AND ordered.value = ordered.prior";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct FactRepeats {
    pub claims: u64,
    pub repeats: u64,
    pub removed: u64,
}

impl PostgresMemory {
    pub async fn fact_repeats(&self) -> Result<FactRepeats, Error> {
        let (claims, repeats): (i64, i64) =
            sqlx::query_as(COUNT_SQL)
                .fetch_one(&self.pool)
                .await
                .map_err(|source| Error::operation("count fact repeats", source))?;
        Ok(FactRepeats {
            claims: u64::try_from(claims)?,
            repeats: u64::try_from(repeats)?,
            removed: 0,
        })
    }

    pub async fn prune_fact_repeats(&self) -> Result<FactRepeats, Error> {
        let before = self.fact_repeats().await?;
        let topics: Vec<Uuid> = sqlx::query_scalar(TOPICS_SQL)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| Error::operation("list fact topics", source))?;
        let mut removed = 0;
        for topic in topics {
            removed += self.prune_topic(topic).await?;
        }
        Ok(FactRepeats { removed, ..before })
    }

    async fn prune_topic(&self, topic: Uuid) -> Result<u64, Error> {
        let failed = |source| Error::operation("prune fact repeats", source);
        let mut tx = self.pool.begin().await.map_err(failed)?;
        sqlx::query(LOCK_SQL)
            .bind(ENTITY_LOCK_CLASS)
            .bind(format!("id:{topic}"))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let gone = sqlx::query(PRUNE_SQL)
            .bind(topic)
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .rows_affected();
        tx.commit().await.map_err(failed)?;
        Ok(gone)
    }
}
