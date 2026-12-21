use jiff::Timestamp;
use std::fs::File;
use std::path::Path;

use rusqlite::Connection;

use crate::Status;
use crate::error::Error;
use crate::upgrade;
use crate::version::SchemaVersion;

const CURRENT: SchemaVersion = SchemaVersion::V47;

const SCHEMA_SQL: &str = include_str!("schema/schema_v7.sql");

pub(crate) const TAIL_INDEXES_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_ros_messages_unembedded ON ros_messages (created_at)
          WHERE embedding IS NULL AND embed_status IS NULL;
CREATE INDEX IF NOT EXISTS idx_ros_conversations_owner ON ros_conversations (owner_user_id)
          WHERE owner_user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_ros_tags_removal_state ON ros_tags (removal_state)
          WHERE removal_state = 'suggested';
";

const CONNECTION_PRAGMAS: &str = "PRAGMA journal_mode = wal;\nPRAGMA foreign_keys = ON;";

pub fn sqlite(path: &Path) -> Result<Status, Error> {
    sqlite_with_backup(path, |_| {})
}

pub fn sqlite_with_backup(path: &Path, backed_up: impl FnOnce(&Path)) -> Result<Status, Error> {
    migrate_at(path, Timestamp::now(), backed_up)
}

pub fn sqlite_at(path: &Path, now: Timestamp) -> Result<Status, Error> {
    migrate_at(path, now, |_| {})
}

fn migrate_at(path: &Path, now: Timestamp, backed_up: impl FnOnce(&Path)) -> Result<Status, Error> {
    let installed = sqlite_status(path)?;
    if installed.current == CURRENT.number() {
        return Ok(installed);
    }
    let (_migration_lock, database) = crate::migration_lock::acquire(path)?;
    if !exists(&database)? {
        let mut conn = open_writing(&database)?;
        create_fresh(&mut conn)?;
        return Ok(current());
    }
    let found = user_version_read_only(&database)?;
    if found == 0 {
        let mut conn = open_writing(&database)?;
        create_fresh(&mut conn)?;
        return Ok(current());
    }
    let from = SchemaVersion::try_from(found)?;
    if from == CURRENT {
        return Ok(current());
    }
    let failed = |source| crate::backup::backup_error(path, from, source);
    let mut input = File::open(&database).map_err(failed)?;
    let still = crate::still::hold(&database, path)?;
    if still.version()? != found {
        return Err(Error::InUse {
            path: path.to_path_buf(),
        });
    }
    let size = input.metadata().map_err(failed)?.len();
    let backup = crate::backup::create(path, from, &mut input, size, still.connection())?;
    still.release();
    drop(input);
    backed_up(&backup);
    let mut conn = open_writing(&database)?;
    bring_through(&mut conn, from, now)?;
    Ok(current())
}

pub fn sqlite_status(path: &Path) -> Result<Status, Error> {
    let required = CURRENT.number();
    if !exists(path)? {
        return Ok(Status {
            current: 0,
            required,
            pending: 1 + steps(SchemaVersion::V1),
        });
    }
    let database = std::fs::canonicalize(path).map_err(|source| Error::Inspect {
        path: path.to_path_buf(),
        source,
    })?;
    match user_version_read_only(&database)? {
        0 => Ok(Status {
            current: 0,
            required,
            pending: 1 + steps(SchemaVersion::V1),
        }),
        found => {
            let from = SchemaVersion::try_from(found)?;
            Ok(Status {
                current: from.number(),
                required,
                pending: steps(from),
            })
        }
    }
}

fn current() -> Status {
    Status {
        current: CURRENT.number(),
        required: CURRENT.number(),
        pending: 0,
    }
}

fn steps(from: SchemaVersion) -> usize {
    std::iter::successors(from.next(), |version| version.next()).count()
}

fn open_writing(path: &Path) -> Result<Connection, Error> {
    let conn = Connection::open(path).map_err(|source| Error::SqliteOpen {
        path: path.to_path_buf(),
        source,
    })?;
    conn.execute_batch(CONNECTION_PRAGMAS)
        .map_err(Error::SqlitePragma)?;
    Ok(conn)
}

fn user_version_read_only(path: &Path) -> Result<i64, Error> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|source| Error::SqliteOpen {
            path: path.to_path_buf(),
            source,
        })?;
    user_version(&conn)
}

fn exists(path: &Path) -> Result<bool, Error> {
    path.try_exists().map_err(|source| Error::Inspect {
        path: path.to_owned(),
        source,
    })
}

fn create_fresh(conn: &mut Connection) -> Result<(), Error> {
    let tx = begin(conn)?;
    apply_schema(&tx)?;
    tx.execute_batch(include_str!("schema/search_v8.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topics_v11.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_suggestions_v12.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_pages_v13.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_page_sections_v14.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/session_startup_v15.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/startup_delivery_v16.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_decisions_v17.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_page_unbind_v18.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_closed_v19.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/session_history_v19.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/topic_kinds_v20.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/entities_v20.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/conversation_filing_v21.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/suggestion_parent_v21.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/tidy_v22.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/conversation_node_v23.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/session_tombstones_v24.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/tasks_v25.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/trash_lookups_v26.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/job_priority_v27.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/owners_v28.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/session_keeps_v29.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/visibility_v30.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/session_trash_v31.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/entity_facts_v32.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/review_marks_v33.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/daily_digest_v34.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/merged_from_v34.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/model_calls_v35.sql"))
        .map_err(Error::SqliteCreate)?;
    tx.execute_batch(include_str!("schema/summaries_v36.sql"))
        .map_err(Error::SqliteCreate)?;
    upgrade::add_opening_work(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_transcript_time(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_conversion_second_pass(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_opening_checked_user_count(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_entity_builder(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_summary_passages(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_memory_transfer(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_message_chunks(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_flagged_jobs(&tx).map_err(Error::SqliteCreate)?;
    upgrade::add_wiki_maintenance(&tx).map_err(Error::SqliteCreate)?;
    apply_tail_indexes(&tx)?;
    stamp_current(&tx)?;
    tx.commit().map_err(Error::SqliteCreate)
}

fn bring_through(conn: &mut Connection, from: SchemaVersion, now: Timestamp) -> Result<(), Error> {
    let tx = begin(conn)?;
    apply_schema(&tx)?;
    tx.commit().map_err(Error::SqliteCreate)?;
    upgrade::ladder(conn, from, now)
}

fn stamp_current(tx: &rusqlite::Transaction<'_>) -> Result<(), Error> {
    tx.pragma_update(None, "user_version", CURRENT.number())
        .map_err(Error::SqliteCreate)
}

fn user_version(conn: &Connection) -> Result<i64, Error> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(Error::SqlitePragma)
}

fn begin(conn: &mut Connection) -> Result<rusqlite::Transaction<'_>, Error> {
    conn.transaction().map_err(Error::SqliteCreate)
}

fn apply_schema(tx: &rusqlite::Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(SCHEMA_SQL).map_err(Error::SqliteCreate)
}

fn apply_tail_indexes(tx: &rusqlite::Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(TAIL_INDEXES_SQL)
        .map_err(Error::SqliteCreate)
}

#[cfg(test)]
mod tests {
    use super::sqlite_status;
    use crate::SchemaVersion;

    #[test]
    fn pending_versions_follow_the_ladder() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("memory.sqlite");
        let conn = rusqlite::Connection::open(&path).expect("memory file");
        conn.pragma_update(None, "user_version", SchemaVersion::V41.number())
            .expect("schema stamp");
        drop(conn);
        let status = sqlite_status(&path).expect("schema status");
        assert_eq!(status.current, SchemaVersion::V41.number());
        assert_eq!(status.required, memory_sqlite::SCHEMA_VERSION);
        assert_eq!(status.pending, steps_after(SchemaVersion::V41));
        let missing = dir.path().join("missing.sqlite");
        let fresh = sqlite_status(&missing).expect("missing file status");
        assert_eq!(fresh.current, 0);
        assert_eq!(fresh.pending, steps_from(SchemaVersion::V1));
    }

    fn steps_after(start: SchemaVersion) -> usize {
        let mut version = start;
        let mut count = 0usize;
        while let Some(next) = version.next() {
            count += 1;
            version = next;
        }
        count
    }

    fn steps_from(start: SchemaVersion) -> usize {
        let mut count = 1usize;
        let mut version = start;
        while let Some(next) = version.next() {
            count += 1;
            version = next;
        }
        count
    }
}
