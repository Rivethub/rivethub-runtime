use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use crate::error::Error;

pub(crate) fn acquire(path: &Path) -> Result<(File, PathBuf), Error> {
    let database = resolved_database(path).map_err(|source| Error::Inspect {
        path: path.to_path_buf(),
        source,
    })?;
    let mut name = database.as_os_str().to_os_string();
    name.push(".migrate.lock");
    let lock_path = PathBuf::from(name);
    let failed = |source| Error::Inspect {
        path: lock_path.clone(),
        source,
    };
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(failed(io::Error::other(
                "migration lock must be a regular file",
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => Ok((lock, database)),
        Err(TryLockError::WouldBlock) => Err(Error::MigrationBusy {
            path: path.to_path_buf(),
        }),
        Err(TryLockError::Error(error)) => Err(failed(error)),
    }
}

fn resolved_database(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(database) => Ok(database),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Ok(_) => return fs::canonicalize(path),
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => return Err(source),
            }
            let file = path.file_name().ok_or(error)?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Ok(fs::canonicalize(parent)?.join(file))
        }
        Err(error) => Err(error),
    }
}
