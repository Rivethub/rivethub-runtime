use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use super::super::OpenError;

pub(super) fn logged(op: &'static str, error: &std::io::Error) {
    tracing::warn!(op, kind = ?error.kind(), "drop file operation failed");
}

pub(super) fn unlink(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub(super) fn remove(path: &Path, op: &'static str) {
    if let Err(error) = unlink(path) {
        logged(op, &error);
    }
}

#[cfg(unix)]
pub(super) fn nofollow() -> i32 {
    nix::fcntl::OFlag::O_NOFOLLOW.bits()
}

pub(super) async fn open_private_new(path: &Path) -> std::io::Result<tokio::fs::File> {
    let file = private_create_options().open(path).await?;
    #[cfg(windows)]
    {
        let owned = path.to_path_buf();
        tokio::task::spawn_blocking(move || config::fs::set_private_file(&owned))
            .await
            .map_err(std::io::Error::other)??;
    }
    Ok(file)
}

fn private_create_options() -> tokio::fs::OpenOptions {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(nofollow());
    options
}

pub(super) fn digest(file: &mut std::fs::File) -> std::io::Result<(u64, String)> {
    let mut hasher = Hashing(Sha256::new());
    let total = std::io::copy(file, &mut hasher)?;
    Ok((total, hex::encode(hasher.0.finalize())))
}

struct Hashing(Sha256);

impl std::io::Write for Hashing {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn check_root(root: &Path) -> Result<(), OpenError> {
    let failed = |source: std::io::Error| OpenError::Io {
        path: root.to_path_buf(),
        source,
    };
    let meta = std::fs::symlink_metadata(root).map_err(failed)?;
    let unsafe_root = |rule: &'static str| OpenError::Unsafe {
        path: root.to_path_buf(),
        rule,
    };
    if !meta.file_type().is_dir() {
        return Err(unsafe_root(
            "must be a real directory, not a symlink or a file",
        ));
    }
    #[cfg(unix)]
    {
        if meta.uid() != nix::unistd::geteuid().as_raw() {
            return Err(unsafe_root("must be owned by the user rh runs as"));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(unsafe_root(
                "must give no access to group or others (mode 0700)",
            ));
        }
    }
    #[cfg(windows)]
    {
        if config::fs::is_shared_dir(root).map_err(failed)? {
            return Err(unsafe_root(
                "must be owned by the user rh runs as with owner-only permissions",
            ));
        }
    }
    Ok(())
}
