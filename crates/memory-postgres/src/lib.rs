mod access;
pub mod admin;
mod backfills;
mod bundle;
pub mod capture;
mod changes;
mod cleanup;
mod conversation;
mod deletion;
mod digest;
pub mod dump;
pub mod embed;
mod embedding_store;
mod entity_builder;
pub mod error;
pub mod fact_repeats;
mod facts;
mod flagged;
mod graphile;
mod graphile_sql;
mod jobs;
mod listen;
mod loss;
mod memory_jobs;
pub mod merge;
mod model_calls;
pub mod queue;
pub mod read;
mod review;
pub mod search;
mod search_cap;
mod search_complete;
mod search_content;
mod search_details;
mod search_fts;
mod search_lanes;
mod search_literal;
mod search_recent;
mod search_sql;
mod search_vector;
#[doc(hidden)]
pub use search_vector::explain_chunk_arm_without_full_sorts;
mod session_activity;
mod session_catalog;
mod session_marks;
mod session_messages;
mod settlement;
mod stats;
mod stats_cache;
mod store_impl;
mod summary_backend;
mod summary_conversion;
mod summary_dag;
mod summary_index;
mod summary_opening;
mod summary_rehearsal;
mod summary_replace;
#[doc(hidden)]
pub use summary_replace::ReplaceSummaryError;
mod summary_store;
mod summary_watch;
mod tags;
mod team;
mod tenancy;
mod tidy;
pub mod time;
mod title;
mod topics;
mod wiki;
mod wiki_builder;
mod wiki_citations;
mod wiki_redirect;
mod wiki_scope;
pub use wiki_files::wiki_writer;
mod worker_pauses;

#[cfg(test)]
mod resilience;
mod scope;
pub use scope::scoped;

pub use cleanup::DatabaseIdentity;
pub use tenancy::PostgresTenancy;
pub use title::Untitled;

use std::cmp::Ordering;
use std::time::Duration;

pub use capture::CaptureOptions;
pub use capture::CaptureWriter;
pub use capture::ConversationDates;
pub use capture::ConversationUpsert;
pub use capture::MessageRow;
pub use capture::UpsertedConversation;
pub use embed::QueryEmbed;
pub use error::Error;
pub use queue::PostgresQueue;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

pub const SCHEMA_VERSION: i64 = 88;
pub(crate) const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct PostgresMemory {
    own_weight: f64,
    wiki_directory: Option<std::path::PathBuf>,
    wiki_owner: Option<kernel::owner::Owner>,
    pool: PgPool,
    embed: Option<embed::EmbedArm>,
    summary_index_key: Option<[u8; 32]>,
    access: std::sync::Arc<access::AccessLog>,
    stats_cache: std::sync::Arc<stats_cache::StatsCache>,
    backfills: std::sync::Arc<backfills::Backfills>,
    summaries_written: tokio::sync::broadcast::Sender<kernel::memory::WrittenSummary>,
    missing: MissingModels,
    search_forks: std::sync::Arc<tokio::sync::Semaphore>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MissingModels {
    pub language: bool,
    pub embeddings: bool,
}

const SUMMARY_WRITTEN_BUFFER: usize = 256;
const SEARCH_FORK_SHARE: usize = 4;

impl PostgresMemory {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        let search_forks = pool.options().get_max_connections() as usize / SEARCH_FORK_SHARE;
        Self {
            own_weight: 1.25,
            wiki_directory: None,
            wiki_owner: None,
            pool,
            embed: None,
            summary_index_key: None,
            access: std::sync::Arc::default(),
            stats_cache: std::sync::Arc::default(),
            backfills: std::sync::Arc::default(),
            summaries_written: tokio::sync::broadcast::channel(SUMMARY_WRITTEN_BUFFER).0,
            missing: MissingModels::default(),
            search_forks: std::sync::Arc::new(tokio::sync::Semaphore::new(search_forks)),
        }
    }

    #[must_use]
    pub fn with_own_weight(mut self, weight: f64) -> Self {
        self.own_weight = weight;
        self
    }

    #[must_use]
    pub fn with_wiki_directory(mut self, directory: std::path::PathBuf) -> Self {
        self.wiki_directory = Some(directory);
        self
    }

    #[must_use]
    pub fn with_missing_models(mut self, missing: MissingModels) -> Self {
        self.missing = missing;
        self
    }

    #[must_use]
    pub fn with_wiki_owner(mut self, owner: kernel::owner::Owner) -> Self {
        self.wiki_owner = Some(owner);
        self
    }

    #[must_use]
    pub fn with_summary_index_key(mut self, key: [u8; 32]) -> Self {
        self.summary_index_key = Some(key);
        self
    }

    #[must_use]
    pub fn with_query_embed(mut self, embed: QueryEmbed) -> Self {
        self.embed = Some(embed::EmbedArm::new(embed));
        self
    }

    pub async fn connect(url: &str) -> Result<Self, Error> {
        let pool = open_pool(url, POOL_CONNECTIONS, Some(Pooling::OnDemand.idle()))
            .await
            .map_err(Error::Connection)?;
        Self::prepare(&pool).await?;
        Ok(Self::new(pool))
    }

    pub async fn connect_deferred(url: &str, pooling: Pooling) -> Result<Self, Error> {
        let options = pool_options(POOL_CONNECTIONS, Some(pooling.idle()));
        match options.connect(url).await {
            Ok(pool) => {
                Self::prepare_serving(&pool).await?;
                Ok(Self::new(pool))
            }
            Err(error) if loss::unreachable(&error) => {
                tracing::warn!(
                    %error,
                    "the memory database is unreachable; memory stays unavailable until it answers and passes its schema and login checks"
                );
                let gate = std::sync::Arc::new(scope::Gate::default());
                let pool = scope::gated(
                    bare_options(POOL_CONNECTIONS, Some(pooling.idle())),
                    std::sync::Arc::clone(&gate),
                )
                .connect_lazy(url)
                .map_err(Error::Connection)?;
                tokio::spawn(check_when_reachable(url.to_owned(), gate));
                Ok(Self::new(pool))
            }
            Err(error) => Err(Error::Connection(error)),
        }
    }

    pub async fn prepare_serving(pool: &PgPool) -> Result<(), Error> {
        Self::prepare(pool).await?;
        Self::check_serving_login(pool).await
    }

    pub async fn check_serving_url(url: &str) -> Result<(), Error> {
        let pool = bare_options(1, None)
            .connect(url)
            .await
            .map_err(Error::Connection)?;
        let checked = Self::check_serving_login(&pool).await;
        pool.close().await;
        checked
    }

    pub async fn check_serving_login(pool: &PgPool) -> Result<(), Error> {
        let (login, bypasses, owns, trusted): (String, bool, bool, bool) = sqlx::query_as(
            "SELECT current_user::text, r.rolsuper OR r.rolbypassrls,
                    pg_has_role(current_user, (SELECT n.nspowner FROM pg_namespace n
                                                WHERE n.oid = current_schema()::regnamespace), 'MEMBER')
                        OR EXISTS (SELECT 1 FROM pg_class c
                                    WHERE c.relnamespace = current_schema()::regnamespace
                                      AND c.relname LIKE 'rh\\_%' AND c.relkind IN ('r', 'p')
                                      AND pg_has_role(current_user, c.relowner, 'MEMBER')),
                    rh_scope_pin() IS NOT NULL
                        OR coalesce(pg_has_role(current_user, to_regrole('rh_gateway'), 'MEMBER'), false)
               FROM pg_roles r WHERE r.rolname = current_user",
        )
        .fetch_one(pool)
        .await
        .map_err(|source| Error::operation("serving login check", source))?;
        if bypasses {
            return Err(Error::BypassingLogin { login });
        }
        if owns {
            return Err(Error::OwningLogin { login });
        }
        if !trusted {
            return Err(Error::UntrustedLogin { login });
        }
        let unpinned: Vec<String> = sqlx::query_scalar(
            "SELECT r.rolname::text FROM pg_roles r
              WHERE r.rolcanlogin AND NOT r.rolsuper AND r.rolname <> current_user
                AND NOT EXISTS (SELECT 1 FROM rh_role_principals p WHERE p.role_name = r.rolname)
                AND (coalesce(pg_has_role(r.oid, to_regrole('rh_gateway'), 'MEMBER'), false)
                     OR coalesce(pg_has_role(r.oid, to_regrole('rh_maintenance'), 'MEMBER'), false))
              ORDER BY 1",
        )
        .fetch_all(pool)
        .await
        .map_err(|source| Error::operation("unpinned login check", source))?;
        if !unpinned.is_empty() {
            tracing::warn!(
                logins = %unpinned.join(", "),
                "these unpinned database logins can act as any person or turn on maintenance; keep their credentials with the gateway and workers only"
            );
        }
        Ok(())
    }

    pub async fn prepare(pool: &PgPool) -> Result<(), Error> {
        let found = newest_applied(pool).await?;
        match found.cmp(&SCHEMA_VERSION) {
            Ordering::Equal => Ok(()),
            Ordering::Greater => {
                tracing::warn!(
                    "the memory schema reports version {found}, this build requires {SCHEMA_VERSION} — rolling updates migrate first; continuing"
                );
                Ok(())
            }
            Ordering::Less => Err(Error::SchemaBehind {
                found,
                required: SCHEMA_VERSION,
            }),
        }
    }

    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) async fn ping(&self) -> Result<(), Error> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|source| Error::operation("probe", source))
    }

    pub async fn queue(&self) -> Result<PostgresQueue, Error> {
        PostgresQueue::connect(self.pool.clone()).await
    }
}

const RECHECK: Duration = Duration::from_secs(5);
const POOL_CONNECTIONS: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pooling {
    OnDemand,
    Serving,
}

impl Pooling {
    const fn idle(self) -> Duration {
        match self {
            Self::OnDemand => Duration::from_secs(30),
            Self::Serving => Duration::from_secs(600),
        }
    }
}

async fn check_when_reachable(url: String, gate: std::sync::Arc<scope::Gate>) {
    let mut refused: Option<String> = None;
    loop {
        tokio::time::sleep(RECHECK).await;
        let probe = match pool_options(1, None).connect(&url).await {
            Ok(probe) => probe,
            Err(error) => {
                tracing::debug!(%error, "the memory database is still unreachable");
                continue;
            }
        };
        let verdict = PostgresMemory::prepare_serving(&probe).await;
        probe.close().await;
        match verdict {
            Ok(()) => {
                gate.open();
                tracing::info!("the memory database answered; memory is available");
                return;
            }
            Err(error) => {
                let reason = error.to_string();
                if refused.as_deref() != Some(reason.as_str()) {
                    tracing::error!(%error, "the memory database answered but cannot serve this build; memory stays unavailable and is checked again");
                    refused = Some(reason);
                }
            }
        }
    }
}

fn bare_options(max_connections: u32, idle_timeout: Option<Duration>) -> PgPoolOptions {
    let options = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .test_before_acquire(false);
    match idle_timeout {
        Some(idle) => options.idle_timeout(idle),
        None => options,
    }
}

fn pool_options(max_connections: u32, idle_timeout: Option<Duration>) -> PgPoolOptions {
    scoped(bare_options(max_connections, idle_timeout))
}

pub(crate) async fn open_pool(
    url: &str,
    max_connections: u32,
    idle_timeout: Option<Duration>,
) -> Result<PgPool, sqlx::Error> {
    const ATTEMPTS: u8 = 3;
    let mut attempt = 1;
    loop {
        match pool_options(max_connections, idle_timeout)
            .connect(url)
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(sqlx::Error::PoolTimedOut) if attempt < ATTEMPTS => {
                tracing::warn!(
                    "memory database connection timed out; retrying (attempt {attempt} of {ATTEMPTS})"
                );
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn newest_applied(pool: &PgPool) -> Result<i64, Error> {
    match sqlx::query!(
        "select coalesce(max(version), 0) as \"applied!\" from _sqlx_migrations where success"
    )
    .fetch_one(pool)
    .await
    {
        Ok(row) => Ok(row.applied),
        Err(source) if Error::relation_missing(&source) => Err(Error::NotAdopted),
        Err(source) => Err(Error::operation("schema version check", source)),
    }
}
