use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use kernel::memory::MemoryScope;
use kernel::tenancy::Scope;
use parking_lot::Mutex;
use sqlx::pool::PoolConnection;
use sqlx::{Connection as _, PgConnection, Postgres, Transaction};
use tokio::sync::OwnedSemaphorePermit;

use crate::error::Error;
use crate::search::{ArmKind, ArmRow, SearchOptions, SearchRead, TagFilter};
use crate::search_literal::Patience;
use crate::search_sql::ArmContext;

const MAX_FORKS: usize = 3;
const FORK_LOCK_WAIT: &str = "100ms";
const WARM_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Half {
    Messages,
    Summaries,
}

impl Half {
    pub(crate) const fn of(scope: MemoryScope) -> &'static [Self] {
        match scope {
            MemoryScope::Messages => &[Self::Messages],
            MemoryScope::Summaries => &[Self::Summaries],
            MemoryScope::Both => &[Self::Messages, Self::Summaries],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    Lexical {
        kind: ArmKind,
        half: Half,
        patience: Patience,
    },
    Vector {
        half: Half,
        ef_search: u64,
    },
}

impl Unit {
    const fn half(self) -> Half {
        match self {
            Self::Lexical { half, .. } | Self::Vector { half, .. } => half,
        }
    }
}

pub(crate) struct Inputs<'a> {
    pub(crate) options: &'a SearchOptions,
    pub(crate) tag_filter: Option<&'a TagFilter>,
    pub(crate) query: Option<&'a [f32]>,
}

pub(crate) struct Ran(Found);

impl Ran {
    fn take(&mut self, wanted: impl Fn(Unit) -> bool) -> Result<Vec<ArmRow>, Error> {
        let (mut taken, kept) = std::mem::take(&mut self.0)
            .into_iter()
            .partition::<Vec<_>, _>(|(unit, _)| wanted(*unit));
        self.0 = kept;
        taken.sort_by_key(|(unit, _)| unit.half());
        let mut rows = Vec::new();
        for (_, found) in taken {
            rows.append(&mut found?);
        }
        Ok(rows)
    }

    pub(crate) fn lexical(&mut self, wanted: ArmKind) -> Result<Vec<ArmRow>, Error> {
        let mut rows =
            self.take(|unit| matches!(unit, Unit::Lexical { kind, .. } if kind == wanted))?;
        crate::search_sql::sort_lexical(&mut rows, wanted, false);
        Ok(rows)
    }

    pub(crate) fn optional_lexical(
        &mut self,
        wanted: ArmKind,
    ) -> Result<Option<Vec<ArmRow>>, Error> {
        match self.lexical(wanted) {
            Ok(rows) => Ok(Some(rows)),
            Err(error) if error.timed_out() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn vector(&mut self) -> Result<Vec<ArmRow>, Error> {
        let mut rows = self.take(|unit| matches!(unit, Unit::Vector { .. }))?;
        rows.sort_by(|a, b| {
            b.arm_score
                .total_cmp(&a.arm_score)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(rows)
    }
}

pub(crate) fn lexical_plan(kind: ArmKind, scope: MemoryScope, patience: Patience) -> Vec<Unit> {
    Half::of(scope)
        .iter()
        .map(|&half| Unit::Lexical {
            kind,
            half,
            patience,
        })
        .collect()
}

pub(crate) fn vector_plan(scope: MemoryScope, ef_search: u64) -> Vec<Unit> {
    Half::of(scope)
        .iter()
        .map(|&half| Unit::Vector { half, ef_search })
        .collect()
}

pub(crate) fn hybrid_plan(scope: MemoryScope, literal: bool, ef_search: Option<u64>) -> Vec<Unit> {
    let mut units = Vec::new();
    if literal {
        units.extend(lexical_plan(ArmKind::Trigram, scope, Patience::Optional));
    }
    units.extend(lexical_plan(ArmKind::Fts, scope, Patience::Asked));
    if let Some(ef_search) = ef_search {
        units.extend(vector_plan(scope, ef_search));
    }
    units
}

impl SearchRead<'_> {
    pub(crate) async fn run_plan(
        &mut self,
        units: &[Unit],
        inputs: &Inputs<'_>,
    ) -> Result<Ran, Error> {
        let memory = self.memory;
        let queue = Queue::new(units);
        let (setup, claimed) = self
            .forks(units.len().saturating_sub(1).min(MAX_FORKS))
            .await?
            .map_or((None, Vec::new()), |(setup, claimed)| {
                (Some(setup), claimed)
            });
        let forks: Vec<_> = claimed
            .into_iter()
            .filter_map(|fork| Some(fork_lane(memory, setup.as_ref()?, &queue, inputs, fork)))
            .collect();
        let (mut ran, forked) = futures::try_join!(
            exporter_lane(&mut self.tx, memory, &queue, inputs),
            futures::future::try_join_all(forks),
        )?;
        ran.extend(forked.into_iter().flatten());
        ran.extend(exporter_lane(&mut self.tx, memory, &queue, inputs).await?);
        Ok(Ran(ran))
    }

    async fn forks(&mut self, wanted: usize) -> Result<Option<(ForkSetup, Vec<Fork>)>, Error> {
        if wanted == 0 || !self.memory.may_fork() {
            return Ok(None);
        }
        let Some(setup) = self.fork_setup().await? else {
            return Ok(None);
        };
        let claimed = self.memory.claim_forks(wanted);
        Ok((!claimed.is_empty()).then_some((setup, claimed)))
    }

    async fn fork_setup(&mut self) -> Result<Option<ForkSetup>, Error> {
        let (snapshot, now, settings): (Option<String>, String, Vec<String>) = sqlx::query_as(
            "SELECT CASE WHEN pg_is_in_recovery() THEN NULL ELSE pg_export_snapshot() END,
                    now()::text,
                    ARRAY(SELECT coalesce(current_setting(s.name, true), '')
                            FROM unnest($1::text[]) WITH ORDINALITY AS s(name, n)
                           ORDER BY s.n)",
        )
        .bind(crate::scope::Setting::names())
        .fetch_one(&mut *self.tx)
        .await
        .map_err(|source| Error::operation("search snapshot", source))?;
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        if !snapshot.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err(Error::protocol(format!(
                "the search snapshot id {snapshot} is not a snapshot id"
            )));
        }
        Ok(Some(ForkSetup {
            snapshot,
            now,
            settings,
        }))
    }
}

impl crate::PostgresMemory {
    fn may_fork(&self) -> bool {
        self.search_forks.available_permits() > 0
            && (self.pool.num_idle() > 0
                || self.pool.size() < self.pool.options().get_max_connections())
    }

    fn claim_forks(&self, wanted: usize) -> Vec<Fork> {
        let mut forks = Vec::new();
        while forks.len() < wanted {
            let Ok(permit) = Arc::clone(&self.search_forks).try_acquire_owned() else {
                break;
            };
            let Some(conn) = self.pool.try_acquire() else {
                drop(permit);
                self.warm_for_forks(wanted - forks.len());
                break;
            };
            forks.push(Fork {
                conn,
                permit: Some(permit),
            });
        }
        forks
    }

    fn warm_for_forks(&self, missing: usize) {
        let pool = self.pool.clone();
        let roomy = move || {
            let unopened = (pool.options().get_max_connections() as usize)
                .saturating_sub(pool.size() as usize);
            pool.num_idle() == 0 && unopened >= 2 * missing
        };
        if !roomy() {
            return;
        }
        let pool = self.pool.clone();
        tokio::spawn(Scope::Closed.run(async move {
            if !roomy() {
                return;
            }
            let opening = (0..missing).map(|_| tokio::time::timeout(WARM_WAIT, pool.acquire()));
            drop(futures::future::join_all(opening).await);
        }));
    }
}

struct Fork {
    conn: PoolConnection<Postgres>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for Fork {
    fn drop(&mut self) {
        let permit = self.permit.take();
        let returned = self.conn.return_to_pool();
        tokio::spawn(async move {
            returned.await;
            drop(permit);
        });
    }
}

struct ForkSetup {
    snapshot: String,
    now: String,
    settings: Vec<String>,
}

impl ForkSetup {
    async fn begin<'c>(
        &self,
        conn: &'c mut PgConnection,
    ) -> Result<Transaction<'c, Postgres>, sqlx::Error> {
        let mut fork = conn
            .begin_with(sqlx::AssertSqlSafe(format!(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT '{}'",
                self.snapshot
            )))
            .await?;
        sqlx::query(
            "SELECT set_config(name, value, true)
               FROM unnest($1::text[] || ARRAY['rh.search_now', 'lock_timeout'],
                           $2::text[] || ARRAY[$3::text, $4::text]) AS setting(name, value)",
        )
        .bind(crate::scope::Setting::names())
        .bind(&self.settings)
        .bind(&self.now)
        .bind(FORK_LOCK_WAIT)
        .execute(&mut *fork)
        .await?;
        Ok(fork)
    }
}

struct Queue {
    pending: Mutex<Pending>,
}

struct Pending {
    shared: VecDeque<Unit>,
    handed_back: Vec<Unit>,
}

impl Queue {
    fn new(units: &[Unit]) -> Self {
        Self {
            pending: Mutex::new(Pending {
                shared: units.iter().copied().collect(),
                handed_back: Vec::new(),
            }),
        }
    }

    fn next_shared(&self) -> Option<Unit> {
        self.pending.lock().shared.pop_front()
    }

    fn next_for_exporter(&self) -> Option<Unit> {
        let mut pending = self.pending.lock();
        pending
            .handed_back
            .pop()
            .or_else(|| pending.shared.pop_front())
    }

    fn hand_back(&self, unit: Unit) {
        self.pending.lock().handed_back.push(unit);
    }

    fn abandon(&self) {
        self.pending.lock().shared.clear();
    }
}

pub(crate) type Contained = Result<Vec<ArmRow>, Error>;
type Found = Vec<(Unit, Contained)>;

async fn exporter_lane(
    conn: &mut PgConnection,
    memory: &crate::PostgresMemory,
    queue: &Queue,
    inputs: &Inputs<'_>,
) -> Result<Found, Error> {
    let mut ran = Vec::new();
    while let Some(unit) = queue.next_for_exporter() {
        match run_unit(conn, memory, unit, inputs).await {
            Ok(found) => ran.push((unit, found)),
            Err(error) => {
                queue.abandon();
                return Err(error);
            }
        }
    }
    Ok(ran)
}

async fn fork_lane(
    memory: &crate::PostgresMemory,
    setup: &ForkSetup,
    queue: &Queue,
    inputs: &Inputs<'_>,
    mut fork: Fork,
) -> Result<Found, Error> {
    let mut tx = match setup.begin(&mut fork.conn).await {
        Ok(tx) => tx,
        Err(error) => {
            tracing::debug!(%error, "a search fork did not open; the search runs on fewer connections");
            return Ok(Vec::new());
        }
    };
    let mut ran = Vec::new();
    while let Some(unit) = queue.next_shared() {
        let error = match run_unit(&mut tx, memory, unit, inputs).await {
            Ok(Err(error)) if !error.timed_out() => error,
            Ok(found) => {
                ran.push((unit, found));
                continue;
            }
            Err(error) if error.timed_out() => {
                queue.abandon();
                return Err(error);
            }
            Err(error) => error,
        };
        tracing::debug!(%error, "a search fork failed; its part runs on the search connection");
        queue.hand_back(unit);
        break;
    }
    if let Err(error) = tx.rollback().await {
        tracing::debug!(%error, "a search fork did not roll back cleanly");
    }
    tracing::debug!("a search fork ran {} parts", ran.len());
    Ok(ran)
}

async fn run_unit(
    conn: &mut PgConnection,
    memory: &crate::PostgresMemory,
    unit: Unit,
    inputs: &Inputs<'_>,
) -> Result<Contained, Error> {
    match unit {
        Unit::Lexical {
            kind,
            half,
            patience,
        } => {
            let context = ArmContext {
                options: inputs.options,
                tag_filter: inputs.tag_filter,
                patience,
            };
            crate::search_sql::lexical_half(conn, &context, kind, half, inputs.query).await
        }
        Unit::Vector { half, ef_search } => {
            let Some(vector) = inputs.query else {
                return Ok(Ok(Vec::new()));
            };
            let context = ArmContext {
                options: inputs.options,
                tag_filter: inputs.tag_filter,
                patience: Patience::Asked,
            };
            crate::search_vector::vector_half(conn, memory, &context, vector, ef_search, half)
                .await
                .map(Ok)
        }
    }
}
