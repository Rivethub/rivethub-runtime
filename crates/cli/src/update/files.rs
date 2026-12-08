use std::fs::{File, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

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
        let raw_parent = binary
            .parent()
            .ok_or_else(|| UpdateError::Path(binary.clone()))?;
        let file_name = binary
            .file_name()
            .ok_or_else(|| UpdateError::Path(binary.clone()))?;
        let directory = config::fs::canonical_path(raw_parent)?;
        let binary = directory.join(file_name);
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
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?
                .sync_all()?;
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
        let staged_migration = self.staging.path().join(MIGRATE_BIN);
        replace_windows_file(&staged_migration, migration, previous_migration.as_deref())?;
        if let Err(install_err) =
            replace_windows_file(next, &self.binary, Some(previous_binary.as_path()))
        {
            if let Err(mig_rollback_err) =
                restore_windows_migration(migration, previous_migration.as_deref())
            {
                let mut backups = vec![previous_binary.display().to_string()];
                if let Some(prev_mig) = &previous_migration {
                    backups.push(prev_mig.display().to_string());
                }
                return Err(combine_rollback_error(
                    install_err,
                    format!("restore {}: {mig_rollback_err}", migration.display()),
                    backups.join(", "),
                ));
            }
            return Err(install_err);
        }
        let targets: Vec<&str> = [self.binary.file_name(), migration.file_name()]
            .into_iter()
            .flatten()
            .filter_map(std::ffi::OsStr::to_str)
            .collect();
        sweep_displaced_windows_files(&self.directory, &targets);
        Ok(())
    }
}

fn previous_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".previous");
    PathBuf::from(os)
}

#[cfg(any(windows, test))]
const DISPLACED_MARKER: &str = ".displaced.";

#[cfg(any(windows, test))]
fn is_displaced_name(name: &str, targets: &[&str]) -> bool {
    if targets.contains(&name) {
        return false;
    }
    targets.iter().any(|target| {
        let Some(rest) = name.strip_prefix(target) else {
            return false;
        };
        let Some(suffix) = rest.strip_prefix(DISPLACED_MARKER) else {
            return false;
        };
        let Some((pid, seq)) = suffix.split_once('.') else {
            return false;
        };
        !pid.is_empty()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
            && !seq.is_empty()
            && seq.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[cfg(windows)]
fn displaced_path(target: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static DISPLACED_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = DISPLACED_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut os = target.as_os_str().to_os_string();
    os.push(format!("{DISPLACED_MARKER}{}.{seq}", std::process::id()));
    PathBuf::from(os)
}

#[cfg(windows)]
fn sweep_displaced_windows_files(directory: &Path, targets: &[&str]) {
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            let matches = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| is_displaced_name(name, targets));
            if matches {
                drop(std::fs::remove_file(path));
            }
        }
    }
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
fn replace_windows_file(
    staged: &Path,
    target: &Path,
    backup_path: Option<&Path>,
) -> Result<(), UpdateError> {
    match std::fs::rename(staged, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let displaced = displaced_path(target);
            std::fs::rename(target, &displaced)?;
            if let Err(install_err) = std::fs::rename(staged, target) {
                if let Err(rollback_err) = std::fs::rename(&displaced, target) {
                    let mut backups = vec![displaced.display().to_string()];
                    if let Some(backup_path) = backup_path {
                        backups.push(backup_path.display().to_string());
                    }
                    return Err(UpdateError::Rollback {
                        install: install_err,
                        rollback: format!("restore {}: {rollback_err}", target.display()),
                        backups: backups.join(", "),
                    });
                }
                return Err(install_err.into());
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn restore_windows_migration(migration: &Path, previous: Option<&Path>) -> std::io::Result<()> {
    match previous {
        Some(previous) => {
            std::fs::copy(previous, migration)?;
            Ok(())
        }
        None => remove_if_present(migration),
    }
}

#[cfg(windows)]
fn combine_rollback_error(
    primary: UpdateError,
    extra_rollback: String,
    backups: String,
) -> UpdateError {
    match primary {
        UpdateError::Rollback {
            install, rollback, ..
        } => UpdateError::Rollback {
            install,
            rollback: format!("{rollback}; {extra_rollback}"),
            backups,
        },
        UpdateError::Io(install) => UpdateError::Rollback {
            install,
            rollback: extra_rollback,
            backups,
        },
        other => UpdateError::Rollback {
            install: std::io::Error::other(other.to_string()),
            rollback: extra_rollback,
            backups,
        },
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

fn backup(path: &Path) -> Result<(), UpdateError> {
    let parent = path
        .parent()
        .ok_or_else(|| UpdateError::Path(path.to_owned()))?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    std::io::copy(&mut File::open(path)?, &mut temporary)?;
    #[cfg(unix)]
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

#[cfg(test)]
mod tests {
    use super::{Installation, MIGRATE_BIN, RH_BIN, previous_path, write_executable};

    #[test]
    fn install_flushes_staged_executables_and_creates_previous_backups()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let binary = dir.path().join(RH_BIN);
        let migration = dir.path().join(MIGRATE_BIN);
        std::fs::write(&binary, b"old-rh")?;
        std::fs::write(&migration, b"old-migrate")?;

        let installation = Installation::prepare(binary.clone())?;
        write_executable(&installation.staging.path().join(RH_BIN), b"new-rh")?;
        write_executable(
            &installation.staging.path().join(MIGRATE_BIN),
            b"new-migrate",
        )?;
        installation.install()?;

        assert_eq!(std::fs::read(&binary)?, b"new-rh");
        assert_eq!(std::fs::read(&migration)?, b"new-migrate");
        assert_eq!(std::fs::read(previous_path(&binary))?, b"old-rh");
        assert_eq!(std::fs::read(previous_path(&migration))?, b"old-migrate");
        Ok(())
    }

    #[test]
    fn install_rejects_missing_staged_file_without_touching_live_binaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let binary = dir.path().join(RH_BIN);
        let migration = dir.path().join(MIGRATE_BIN);
        std::fs::write(&binary, b"old-rh")?;
        std::fs::write(&migration, b"old-migrate")?;

        let installation = Installation::prepare(binary.clone())?;
        write_executable(&installation.staging.path().join(RH_BIN), b"new-rh")?;
        assert!(installation.install().is_err());

        assert_eq!(std::fs::read(&binary)?, b"old-rh");
        assert_eq!(std::fs::read(&migration)?, b"old-migrate");
        Ok(())
    }

    #[test]
    fn displaced_name_matches_only_target_prefix_and_numeric_suffix() {
        let targets = ["rh.exe", "rivethub-migrate.exe"];
        assert!(super::is_displaced_name(
            "rh.exe.displaced.1234.0",
            &targets
        ));
        assert!(super::is_displaced_name(
            "rivethub-migrate.exe.displaced.99.42",
            &targets
        ));
        for rejected in [
            "rh.exe",
            "rh.displaced.exe",
            "other.exe.displaced.1234.0",
            "rh.exe.displaced.1234",
            "rh.exe.displaced.1234.0.bak",
            "rh.exe.displaced.abc.0",
        ] {
            assert!(!super::is_displaced_name(rejected, &targets), "{rejected}");
        }
        assert!(!super::is_displaced_name(
            "rh.displaced.1.0.exe",
            &["rh.displaced.1.0.exe", "rivethub-migrate.exe"]
        ));
    }
}
