use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

#[cfg(unix)]
pub fn sync_dir(path: &Path) -> io::Result<()> {
    let canonical = std::fs::canonicalize(path)?;
    std::fs::File::open(canonical)?.sync_all()
}

#[cfg(not(unix))]
pub fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_private_dir(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
pub fn set_private_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_private_file(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub fn set_private_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}
