use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read, Seek as _};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::error::Error;
use crate::version::SchemaVersion;

const BACKUP_ATTEMPTS: u16 = 1000;

pub(crate) fn create(
    path: &Path,
    from: SchemaVersion,
    source: &mut File,
    size: u64,
    snapshot: &Connection,
) -> Result<PathBuf, Error> {
    let failed = |error| backup_error(path, from, error);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(failed)?;
    if let Some(backup) = matching_backup(path, from, &parent, source, size).map_err(failed)? {
        verify(snapshot, from).map_err(failed)?;
        config::fs::sync_dir(&parent).map_err(failed)?;
        return Ok(backup);
    }
    source.rewind().map_err(failed)?;
    stage_and_publish(path, from, &parent, source, size)
}

fn matching_backup(
    path: &Path,
    from: SchemaVersion,
    parent: &Path,
    source: &mut File,
    size: u64,
) -> io::Result<Option<PathBuf>> {
    let first = backup_path(path, from, 1);
    let stem = first
        .file_stem()
        .ok_or_else(|| io::Error::other("missing SQLite backup filename"))?;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if !is_backup_name(stem, &entry.file_name()) {
            continue;
        }
        let candidate = entry.path();
        let file = match open_candidate(&candidate, size) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if file_id::get_file_id(path)? == file_id::get_file_id(&candidate)? {
            continue;
        }
        source.rewind()?;
        if same_contents(&mut *source, file)? && !has_sidecars(&candidate)? {
            return Ok(Some(path.with_file_name(entry.file_name())));
        }
    }
    Ok(None)
}

fn is_backup_name(stem: &OsStr, name: &OsStr) -> bool {
    let stem = stem.as_encoded_bytes();
    let name = name.as_encoded_bytes();
    let Some((prefix, suffix)) = name.split_at_checked(stem.len()) else {
        return false;
    };
    let matches = if cfg!(windows) {
        prefix.eq_ignore_ascii_case(stem)
    } else {
        prefix == stem
    };
    if !matches {
        return false;
    }
    if suffix == b".bak" {
        return true;
    }
    let Some(number) = suffix
        .strip_prefix(b".")
        .and_then(|tail| tail.strip_suffix(b".bak"))
    else {
        return false;
    };
    matches!(number.first(), Some(b'1'..=b'9'))
        && std::str::from_utf8(number).is_ok_and(|number| {
            number
                .parse::<u16>()
                .is_ok_and(|attempt| (2..=BACKUP_ATTEMPTS).contains(&attempt))
        })
}

fn open_candidate(path: &Path, size: u64) -> io::Result<Option<File>> {
    let metadata = fs::symlink_metadata(path)?;
    if !is_regular(&metadata) || metadata.len() != size || has_sidecars(path)? {
        return Ok(None);
    }
    let file = File::open(path)?;
    if !is_regular(&file.metadata()?) || config::fs::is_shared_file_handle(&file)? {
        return Ok(None);
    }
    Ok(Some(file))
}

fn same_contents(left: impl Read, right: impl Read) -> io::Result<bool> {
    let mut left = BufReader::new(left);
    let mut right = BufReader::new(right);
    loop {
        let first = left.fill_buf()?;
        let second = right.fill_buf()?;
        let size = first.len().min(second.len());
        if size == 0 {
            return Ok(first.is_empty() && second.is_empty());
        }
        if first.get(..size) != second.get(..size) {
            return Ok(false);
        }
        left.consume(size);
        right.consume(size);
    }
}

fn stage_and_publish(
    path: &Path,
    from: SchemaVersion,
    parent: &Path,
    source: &mut impl Read,
    size: u64,
) -> Result<PathBuf, Error> {
    let failed = |error| backup_error(path, from, error);
    let staging = tempfile::Builder::new()
        .prefix(".rh-sqlite-backup-")
        .tempdir_in(parent)
        .map_err(failed)?;
    config::fs::set_private_dir(staging.path()).map_err(failed)?;
    let staged = staging.path().join("backup.sqlite");
    let mut output = File::create_new(&staged).map_err(failed)?;
    config::fs::set_private_file(&staged).map_err(failed)?;
    if config::fs::is_shared_file_handle(&output).map_err(failed)? {
        return Err(failed(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "staged SQLite backup has shared permissions",
        )));
    }
    if io::copy(source, &mut output).map_err(failed)? != size {
        return Err(failed(io::Error::other(
            "SQLite backup byte count changed during copy",
        )));
    }
    let conn = Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(io::Error::other)
        .map_err(failed)?;
    verify(&conn, from).map_err(failed)?;
    drop(conn);
    output.sync_all().map_err(failed)?;
    drop(output);
    publish(path, from, parent, &staged)
}

fn verify(conn: &Connection, from: SchemaVersion) -> io::Result<()> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(io::Error::other)?;
    if version != from.number() {
        return Err(io::Error::other(format!(
            "SQLite backup has schema {version}, expected {}",
            from.number()
        )));
    }
    let integrity: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(io::Error::other)?;
    if integrity != "ok" {
        return Err(io::Error::other(format!(
            "SQLite backup quick_check failed: {integrity}"
        )));
    }
    Ok(())
}

fn publish(
    path: &Path,
    from: SchemaVersion,
    parent: &Path,
    staged: &Path,
) -> Result<PathBuf, Error> {
    for attempt in 1..=BACKUP_ATTEMPTS {
        let backup = backup_path(path, from, attempt);
        let failed = |source| Error::Backup {
            path: path.to_path_buf(),
            backup: backup.clone(),
            source,
        };
        let file_name = backup
            .file_name()
            .ok_or_else(|| failed(io::Error::other("missing SQLite backup filename")))?;
        let destination = parent.join(file_name);
        if has_sidecars(&destination).map_err(failed)? {
            continue;
        }
        match publish_file(staged, &destination) {
            Ok(()) => {
                config::fs::sync_dir(parent).map_err(failed)?;
                return Ok(backup);
            }
            Err(error) => {
                let Ok(metadata) = fs::symlink_metadata(&destination) else {
                    return Err(failed(error));
                };
                if !is_regular(&metadata) {
                    return Err(Error::BackupExists { path: backup });
                }
            }
        }
    }
    Err(Error::BackupExists {
        path: backup_path(path, from, BACKUP_ATTEMPTS),
    })
}

#[cfg(windows)]
fn publish_file(staged: &Path, destination: &Path) -> io::Result<()> {
    atomicwrites::move_atomic(staged, destination)
}

#[cfg(not(windows))]
fn publish_file(staged: &Path, destination: &Path) -> io::Result<()> {
    let mut staged = tempfile::TempPath::try_from_path(staged)?;
    staged.disable_cleanup(true);
    staged
        .persist_noclobber(destination)
        .map_err(|error| error.error)
}

fn has_sidecars(backup: &Path) -> io::Result<bool> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = backup.as_os_str().to_os_string();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn is_regular(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        const REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_file()
}

fn backup_path(path: &Path, from: SchemaVersion, attempt: u16) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    let version = from.number();
    if attempt == 1 {
        name.push(format!(".v{version}.bak"));
    } else {
        name.push(format!(".v{version}.{attempt}.bak"));
    }
    PathBuf::from(name)
}

pub(crate) fn backup_error(path: &Path, from: SchemaVersion, source: io::Error) -> Error {
    Error::Backup {
        path: path.to_path_buf(),
        backup: backup_path(path, from, 1),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, SchemaVersion, stage_and_publish};
    use std::fs;
    use std::io::{self, Read as _};

    struct FailedRead;

    impl io::Read for FailedRead {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("injected copy failure"))
        }
    }

    #[test]
    fn a_partial_copy_leaves_no_backup_and_the_upgrade_can_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("memory.sqlite");
        let original = fs::read(testkit::paths::recording("memory-sqlite/upgrade-v5.sqlite"))?;
        fs::write(&path, &original)?;
        let mut failing = io::Cursor::new(b"partial backup").chain(FailedRead);
        assert!(matches!(
            stage_and_publish(&path, SchemaVersion::V5, &fs::canonicalize(dir.path())?, &mut failing, original.len().try_into()?),
            Err(Error::Backup { source, .. }) if source.to_string() == "injected copy failure"
        ));
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);

        let status = crate::sqlite(&path)?;
        assert_eq!(status.pending, 0);
        assert_eq!(fs::read(dir.path().join("memory.sqlite.v5.bak"))?, original);
        Ok(())
    }
}
