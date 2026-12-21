use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("inspecting memory file {path} failed: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("connecting to postgres failed: {}", database_reason(.0))]
    PostgresConnect(#[source] sqlx::Error),
    #[error("applying the postgres migrations failed{}", migration_reason(.0))]
    PostgresMigrate(#[source] sqlx::migrate::MigrateError),
    #[error("reading the applied postgres schema version failed: {}", database_reason(.0))]
    PostgresVersion(#[source] sqlx::Error),
    #[error("backfilling the postgres memory counts failed: {}", database_reason(.0))]
    PostgresBackfill(#[source] sqlx::Error),
    #[error("missing _rivetos_migrations rows: {missing}")]
    TrackingMissing { missing: String },
    #[error("the postgres migration set is empty")]
    PostgresEmpty,
    #[error(
        "nothing was migrated: after this upgrade the database believes the person a connection names only from members of rh_gateway, and no login that could serve is a member yet, so the next start would refuse; create the serving and worker logins, grant them rh_gateway and rh_maintenance, then migrate as the owner (README: Postgres logins on a shared hub)"
    )]
    NoServingLogin,
    #[error("the memory file at {path} could not be opened")]
    SqliteOpen {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("a memory schema pragma failed")]
    SqlitePragma(#[source] rusqlite::Error),
    #[error("the memory schema could not be created")]
    SqliteCreate(#[source] rusqlite::Error),
    #[error("the memory schema upgrade to version {version} failed: {source}")]
    SqliteUpgrade {
        version: i64,
        #[source]
        source: rusqlite::Error,
    },
    #[error("the memory schema version {found} is not supported by this build")]
    Unsupported { found: i64 },
    #[error("backing up {path} to {backup} failed: {source}")]
    Backup {
        path: PathBuf,
        backup: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("a backup already exists at {path} — refusing to replace it")]
    BackupExists { path: PathBuf },
    #[error("another SQLite migration is running for {path} — wait for it to finish and try again")]
    MigrationBusy { path: PathBuf },
    #[error(
        "{path} is in use, so its backup would miss recent changes — stop whatever has it open and try again"
    )]
    InUse { path: PathBuf },
    #[error("{path} could not be prepared for its backup: {source}")]
    BackupPrepare {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("a legacy summary kind has no depth mapping")]
    UnmappedSummaryKind,
    #[error("reading foreign schema objects failed: {0}")]
    SqliteForeign(#[source] rusqlite::Error),
}

fn migration_reason(error: &sqlx::migrate::MigrateError) -> String {
    if let sqlx::migrate::MigrateError::ExecuteMigration(source, version) = error {
        if matches!(version, 76..=80)
            && source
                .as_database_error()
                .is_some_and(|db| db.code().as_deref() == Some("55P03"))
        {
            return format!(
                " at {version:04}: the live store is busy and the migration could not acquire a lock ({}). It is safe to rerun after the blocking transactions finish.",
                database_reason(source),
            );
        }
        return format!(" at {version:04}: {}", database_reason(source));
    }
    if let sqlx::migrate::MigrateError::Execute(source) = error {
        return format!(": {}", database_reason(source));
    }
    format!(": {error}")
}

fn database_reason(error: &sqlx::Error) -> String {
    let Some(database) = error.as_database_error() else {
        return error.to_string();
    };
    let mut reason = database.message().to_owned();
    if let Some(postgres) = database.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
        reason.extend(
            [("detail", postgres.detail()), ("hint", postgres.hint())]
                .into_iter()
                .filter_map(|(label, text)| text.map(|text| format!("\n{label}: {text}"))),
        );
    }
    reason
}

pub(crate) fn relation_missing(source: &sqlx::Error) -> bool {
    source
        .as_database_error()
        .is_some_and(|error| error.code().as_deref() == Some("42P01"))
}
