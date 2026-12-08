use std::fs::{File, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use tempfile::NamedTempFile;
use tempfile::TempDir;

use super::UpdateError;

pub(super) const RH_BIN: &str = if cfg!(windows) { "rh.exe" } else { "rh" };
pub(super) const MIGRATE_BIN: &str = if cfg!(windows) {
    "rivethub-migrate.exe"
} else {
    "rivethub-migrate"
};

#[derive(Debug)]
pub(super) struct Installation {
    pub directory: PathBuf,
    pub binary: PathBuf,
    pub staging: TempDir,
    _lock: File,
}

impl Installation {
    pub(super) fn prepare(binary: PathBuf) -> Result<Self, UpdateError> {
        if !binary.is_absolute() || binary.components().any(|part| part == Component::ParentDir) {
            return Err(UpdateError::Path(binary));
        }
        let directory = config::fs::canonical_path(
            binary
                .parent()
                .ok_or_else(|| UpdateError::Path(binary.clone()))?,
        )?;
        regular(&directory, &binary)?;
        let lock_path = directory.join(".rh-update.lock");
        let lock = lock(&lock_path)?;
        let staging = tempfile::Builder::new()
            .prefix(".rh-update-")
            .tempdir_in(&directory)?;
        Ok(Self {
            directory,
            binary,
            staging,
            _lock: lock,
        })
    }

    pub(super) fn install(&self) -> Result<(), UpdateError> {
        let next = self.staging.path().join(RH_BIN);
        let migration = self.directory.join(MIGRATE_BIN);
        for name in [RH_BIN, MIGRATE_BIN] {
            let path = self.staging.path().join(name);
            regular(self.staging.path(), &path)?;
            File::open(path)?.sync_all()?;
        }
        regular(&self.directory, &self.binary)?;
        #[cfg(unix)]
        self.install_unix(&next, &migration)?;
        #[cfg(windows)]
        self.install_windows(&next, &migration)?;
        #[cfg(not(any(unix, windows)))]
        return Err(UpdateError::Platform);
        config::fs::sync_dir(&self.directory)?;
        Ok(())
    }

    #[cfg(unix)]
    fn install_unix(&self, next: &Path, migration: &Path) -> Result<(), UpdateError> {
        backup(&self.binary)?;
        let previous_migration = match migration.symlink_metadata() {
            Ok(_) => {
                regular(&self.directory, migration)?;
                backup(migration)?;
                Some(previous_path(migration))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        std::fs::rename(self.staging.path().join(MIGRATE_BIN), migration)?;
        if let Err(error) = std::fs::rename(next, &self.binary) {
            if let Some(previous) = previous_migration {
                std::fs::rename(previous, migration)?;
            } else {
                std::fs::remove_file(migration)?;
            }
            return Err(error.into());
        }
        Ok(())
    }

    #[cfg(windows)]
    fn install_windows(&self, next: &Path, migration: &Path) -> Result<(), UpdateError> {
        let previous_binary = previous_path(&self.binary);
        let previous_migration_path = previous_path(migration);
        remove_if_present(&previous_binary)?;
        remove_if_present(&previous_migration_path)?;
        let previous_migration = match migration.symlink_metadata() {
            Ok(_) => {
                regular(&self.directory, migration)?;
                std::fs::rename(migration, &previous_migration_path)?;
                Some(previous_migration_path)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Err(error) = std::fs::rename(self.staging.path().join(MIGRATE_BIN), migration) {
            if let Some(previous) = previous_migration {
                drop(std::fs::rename(previous, migration));
            }
            return Err(error.into());
        }
        if let Err(error) = std::fs::rename(&self.binary, &previous_binary) {
            restore_migration(migration, previous_migration.as_deref());
            return Err(error.into());
        }
        if let Err(error) = std::fs::rename(next, &self.binary) {
            drop(std::fs::rename(&previous_binary, &self.binary));
            restore_migration(migration, previous_migration.as_deref());
            return Err(error.into());
        }
        Ok(())
    }
}

fn previous_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".previous");
    PathBuf::from(os)
}

#[cfg(windows)]
fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn restore_migration(migration: &Path, previous: Option<&Path>) {
    drop(remove_if_present(migration));
    if let Some(previous) = previous {
        drop(std::fs::rename(previous, migration));
    }
}

pub(super) fn lock(lock_path: &Path) -> Result<File, UpdateError> {
    match lock_path.symlink_metadata() {
        Ok(metadata) if !metadata.is_file() => return Err(UpdateError::Path(lock_path.to_owned())),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    let lock = options
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(UpdateError::Busy),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    Ok(lock)
}

pub(super) fn regular(root: &Path, path: &Path) -> Result<(), UpdateError> {
    let canonical_root = config::fs::canonical_path(root)?;
    let normalized = config::normalize(path);
    if path.components().any(|part| part == Component::ParentDir)
        || !(normalized.starts_with(root) || normalized.starts_with(&canonical_root))
        || !config::fs::canonical_path(path)?.starts_with(&canonical_root)
        || !path.symlink_metadata()?.is_file()
    {
        return Err(UpdateError::Path(path.to_owned()));
    }
    Ok(())
}

#[cfg(unix)]
fn backup(path: &Path) -> Result<(), UpdateError> {
    let parent = path
        .parent()
        .ok_or_else(|| UpdateError::Path(path.to_owned()))?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    std::io::copy(&mut File::open(path)?, &mut temporary)?;
    temporary
        .as_file()
        .set_permissions(std::fs::metadata(path)?.permissions())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(previous_path(path))
        .map_err(|error| error.error)?;
    config::fs::sync_dir(parent)?;
    Ok(())
}

pub(super) fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    let mut output = OpenOptions::new().create_new(true).write(true).open(path)?;
    output.write_all(bytes)?;
    #[cfg(unix)]
    output.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    output.sync_all()?;
    Ok(())
}
