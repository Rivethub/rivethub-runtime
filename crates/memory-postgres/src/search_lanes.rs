use std::collections::VecDeque;
use std::time::Duration;

use kernel::memory::MemoryScope;
use parking_lot::Mutex;
use sqlx::{PgConnection, Postgres, Transaction};

use crate::error::Error;
use crate::search::{ArmKind, ArmRow, SearchOptions, SearchRead, TagFilter};
use crate::search_literal::Patience;
use crate::search_sql::ArmContext;

const MAX_FORKS: usize = 3;
const FORK_WAIT: Duration = Duration::from_millis(250);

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

pub(crate) struct Ran(Vec<(Unit, Result<Vec<ArmRow>, Error>)>);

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
        let mut forks = self
            .forks(units.len().saturating_sub(1).min(MAX_FORKS))
            .await?;
        let memory = self.memory;
        let queue = Mutex::new(units.iter().copied().collect::<VecDeque<_>>());
        let queue = &queue;
        let lanes = std::iter::once(&mut *self.tx).chain(forks.iter_mut().map(|fork| &mut **fork));
        let ran = futures::future::join_all(lanes.map(|conn| async move {
            let mut ran = Vec::new();
            loop {
                let Some(unit) = queue.lock().pop_front() else {
                    break;
                };
                ran.push((unit, run_unit(conn, memory, unit, inputs).await));
            }
            ran
        }))
        .await;
        for fork in forks {
            fork.rollback()
                .await
                .map_err(|source| Error::operation("search fork", source))?;
        }
        Ok(Ran(ran.into_iter().flatten().collect()))
    }

    async fn forks(&mut self, wanted: usize) -> Result<Vec<Transaction<'static, Postgres>>, Error> {
        let pool = &self.memory.pool;
        let spare = || pool.num_idle() > 0 || pool.size() < pool.options().get_max_connections();
        if wanted == 0 || !spare() {
            return Ok(Vec::new());
        }
        let (snapshot, now): (String, String) =
            sqlx::query_as("SELECT pg_export_snapshot(), now()::text")
                .fetch_one(&mut *self.tx)
                .await
                .map_err(|source| Error::operation("search snapshot", source))?;
        if !snapshot.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err(Error::protocol(format!(
                "the search snapshot id {snapshot} is not a snapshot id"
            )));
        }
        let begin = format!(
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT '{snapshot}'; \
             SELECT set_config('rh.search_now', '{}', true)",
            now.replace('\'', "''")
        );
        let mut forks = Vec::with_capacity(wanted);
        while forks.len() < wanted && spare() {
            let opened = tokio::time::timeout(
                FORK_WAIT,
                pool.begin_with(sqlx::AssertSqlSafe(begin.clone())),
            )
            .await;
            match opened {
                Ok(Ok(fork)) => forks.push(fork),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "a search fork failed; the rest of the search runs on fewer connections");
                    break;
                }
                Err(_) => break,
            }
        }
        Ok(forks)
    }
}

async fn run_unit(
    conn: &mut PgConnection,
    memory: &crate::PostgresMemory,
    unit: Unit,
    inputs: &Inputs<'_>,
) -> Result<Vec<ArmRow>, Error> {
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
                return Ok(Vec::new());
            };
            let context = ArmContext {
                options: inputs.options,
                tag_filter: inputs.tag_filter,
                patience: Patience::Asked,
            };
            crate::search_vector::vector_half(conn, memory, &context, vector, ef_search, half).await
        }
    }
}
