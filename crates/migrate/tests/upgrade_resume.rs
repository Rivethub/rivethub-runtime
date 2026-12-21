use std::path::Path;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn a_second_process_cannot_upgrade_while_the_first_holds_its_backup() -> TestResult {
    const TARGET: &str = "RIVETHUB_TEST_MIGRATION_LOCK_TARGET";
    const TEST: &str = "a_second_process_cannot_upgrade_while_the_first_holds_its_backup";
    if let Some(target) = config::Environment::from_process().get(TARGET) {
        let path = std::path::PathBuf::from(target);
        match migrate::sqlite(&path) {
            Err(migrate::Error::MigrationBusy { path: reported }) => assert_eq!(reported, path),
            other => return Err(format!("expected a busy migration, got {other:?}").into()),
        }
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("memory.sqlite");
    std::fs::copy(
        testkit::paths::recording("memory-sqlite/upgrade-v5.sqlite"),
        &path,
    )?;
    let mut child = std::process::Command::new(std::env::current_exe()?);
    child
        .args(["--exact", TEST])
        .env(TARGET, dir.path().join(".").join("memory.sqlite"));
    let mut contender = None;
    let status = migrate::sqlite_with_backup(&path, |_| contender = Some(child.output()));
    let output = contender.ok_or("upgrade never reached the backup callback")??;
    assert!(
        output.status.success(),
        "contending migration failed the lock check: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(status?.current, memory_sqlite::SCHEMA_VERSION);
    assert_eq!(migrate::sqlite(&path)?.pending, 0);
    assert!(!dir.path().join("memory.sqlite.v5.2.bak").try_exists()?);
    Ok(())
}

#[test]
fn an_interrupted_upgrade_resumes_from_the_last_finished_step() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("memory.sqlite");
    std::fs::copy(
        testkit::paths::recording("memory-sqlite/upgrade-v5.sqlite"),
        &path,
    )?;
    rusqlite::Connection::open(&path)?.execute_batch("CREATE TABLE rh_agent_presets (obstacle)")?;
    match migrate::sqlite(&path) {
        Err(migrate::Error::SqliteUpgrade { version, .. }) => assert_eq!(version, 44),
        other => return Err(format!("expected step 44 to fail, got {other:?}").into()),
    }
    assert_eq!(user_version(&path)?, 43);
    rusqlite::Connection::open(&path)?.execute_batch("DROP TABLE rh_agent_presets")?;
    let status = migrate::sqlite(&path)?;
    assert_eq!(
        (status.current, status.pending),
        (memory_sqlite::SCHEMA_VERSION, 0)
    );
    for kept in ["memory.sqlite.v5.bak", "memory.sqlite.v43.bak"] {
        assert!(dir.path().join(kept).try_exists()?, "{kept}");
    }
    let fresh = dir.path().join("fresh.sqlite");
    migrate::sqlite(&fresh)?;
    assert_eq!(definitions(&path)?, definitions(&fresh)?);
    Ok(())
}

fn user_version(path: &Path) -> rusqlite::Result<i64> {
    rusqlite::Connection::open(path)?.query_row("PRAGMA user_version", [], |row| row.get(0))
}

fn definitions(path: &Path) -> rusqlite::Result<Vec<(String, String, String)>> {
    let conn = rusqlite::Connection::open(path)?;
    let mut objects = conn.prepare(
        "SELECT name, type, CASE type WHEN 'table' THEN '' ELSE coalesce(sql, '') END
         FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name, type",
    )?;
    let mut found: Vec<(String, String, String)> = objects
        .query_map([], |row| {
            let sql: String = row.get(2)?;
            Ok((row.get(0)?, row.get(1)?, sql.replace("\r\n", "\n")))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut columns = conn.prepare(
        "SELECT m.name, c.name, c.type || ' ' || c.\"notnull\" || ' ' || coalesce(c.dflt_value, '') || ' ' || c.pk
         FROM sqlite_master m JOIN pragma_table_info(m.name) c
         WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%' ORDER BY m.name, c.name",
    )?;
    let described = columns
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
    found.extend(described);
    Ok(found)
}

#[test]
fn the_backup_holds_changes_still_in_the_write_ahead_log() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("memory.sqlite");
    std::fs::copy(
        testkit::paths::recording("memory-sqlite/upgrade-v5.sqlite"),
        &path,
    )?;
    let holder = rusqlite::Connection::open(&path)?;
    holder.execute_batch("PRAGMA journal_mode = wal; PRAGMA wal_autocheckpoint = 0;")?;
    let writer = rusqlite::Connection::open(&path)?;
    writer.execute_batch(
        "PRAGMA wal_autocheckpoint = 0; CREATE TABLE late_note (body TEXT);
         INSERT INTO late_note VALUES ('committed before the backup');",
    )?;
    drop(writer);
    assert!(std::fs::metadata(dir.path().join("memory.sqlite-wal"))?.len() > 0);
    migrate::sqlite(&path)?;
    drop(holder);
    let restored = dir.path().join("restored.sqlite");
    std::fs::copy(dir.path().join("memory.sqlite.v5.bak"), &restored)?;
    assert_eq!(user_version(&restored)?, 5);
    let backup = rusqlite::Connection::open(&restored)?;
    let kept: String = backup.query_row("SELECT body FROM late_note", [], |row| row.get(0))?;
    assert_eq!(kept, "committed before the backup");
    let integrity: String = backup.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(integrity, "ok");
    Ok(())
}

#[test]
fn a_file_another_reader_holds_is_not_backed_up_or_upgraded() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("memory.sqlite");
    std::fs::copy(
        testkit::paths::recording("memory-sqlite/upgrade-v5.sqlite"),
        &path,
    )?;
    let reader = rusqlite::Connection::open(&path)?;
    reader.execute_batch("PRAGMA journal_mode = wal; PRAGMA wal_autocheckpoint = 0;")?;
    let writer = rusqlite::Connection::open(&path)?;
    writer.execute_batch("PRAGMA wal_autocheckpoint = 0; CREATE TABLE first_note (body TEXT)")?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM sqlite_master;")?;
    writer.execute_batch("CREATE TABLE second_note (body TEXT)")?;
    drop(writer);
    match migrate::sqlite(&path) {
        Err(migrate::Error::InUse { path: reported }) => assert_eq!(reported, path),
        other => return Err(format!("expected InUse, got {other:?}").into()),
    }
    assert!(!dir.path().join("memory.sqlite.v5.bak").try_exists()?);
    reader.execute_batch("COMMIT")?;
    drop(reader);
    assert_eq!(user_version(&path)?, 5);
    Ok(())
}
