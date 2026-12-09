use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;

use super::PID_FILE_NAME;
use crate::NodeClaim;
use crate::StateError;

#[cfg(windows)]
const PID_LOCK_FILE_NAME: &str = "rivethub.pid.lock";
#[cfg(windows)]
const PID_IDENTITY_FILE_NAME: &str = "rivethub.pid.identity";

#[cfg(unix)]
fn open_no_follow(path: &Path, options: &mut OpenOptions) -> std::io::Result<File> {
    options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    options.open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path, options: &OpenOptions) -> std::io::Result<File> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to follow symlink",
        )),
        Ok(_) => options.open(path),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => options.open(path),
        Err(source) => Err(source),
    }
}

pub(super) fn ensure_directory(directory: &Path) -> Result<(), StateError> {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(StateError::Symlink {
            path: directory.to_owned(),
        }),
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(StateError::Inspect {
            path: directory.to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "state path is not a directory",
            ),
        }),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(directory).map_err(|source| StateError::Inspect {
                path: directory.to_owned(),
                source,
            })?;
            match std::fs::symlink_metadata(directory) {
                Ok(metadata) if metadata.file_type().is_symlink() => Err(StateError::Symlink {
                    path: directory.to_owned(),
                }),
                Ok(_) => Ok(()),
                Err(source) => Err(StateError::Inspect {
                    path: directory.to_owned(),
                    source,
                }),
            }
        }
        Err(source) => Err(StateError::Inspect {
            path: directory.to_owned(),
            source,
        }),
    }
}

#[cfg(unix)]
fn valid_claim_pid(pid: u32) -> bool {
    pid > 1 && i32::try_from(pid).is_ok()
}

#[cfg(not(unix))]
fn valid_claim_pid(pid: u32) -> bool {
    pid > 0 && i32::try_from(pid).is_ok()
}

#[cfg(not(windows))]
pub(super) fn claim(directory: &Path, pid: u32) -> Result<NodeClaim, StateError> {
    let pid_path = directory.join(PID_FILE_NAME);
    if !valid_claim_pid(pid) {
        return Err(StateError::InvalidOwner { path: pid_path });
    }
    ensure_directory(directory)?;
    let locks = match check(directory) {
        Ok(locks) => locks,
        Err(StateError::Locked { path }) if path == pid_path => {
            return Err(node_already_running(&pid_path));
        }
        Err(StateError::LiveOwner { path, pid }) if path == pid_path => {
            return Err(StateError::AlreadyRunning { pid });
        }
        Err(error) => return Err(error),
    };
    let mut held = None;
    for (path, file) in locks {
        if path == pid_path {
            held = Some(file);
        } else {
            drop(file);
        }
    }
    let mut file = match held {
        Some(file) => file,
        None => match open_locked(&pid_path) {
            Ok(file) => file,
            Err(StateError::Locked { path }) if path == pid_path => {
                return Err(node_already_running(&pid_path));
            }
            Err(error) => return Err(error),
        },
    };
    match rewrite(&mut file, &pid_path, pid) {
        Ok(()) => Ok(NodeClaim::hold(file, pid_path)),
        Err(StateError::LiveOwner { path, pid }) if path == pid_path => {
            Err(StateError::AlreadyRunning { pid })
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
pub(super) fn claim(directory: &Path, pid: u32) -> Result<NodeClaim, StateError> {
    let pid_path = directory.join(PID_FILE_NAME);
    let lock_path = directory.join(PID_LOCK_FILE_NAME);
    let identity_path = directory.join(PID_IDENTITY_FILE_NAME);
    if !valid_claim_pid(pid) {
        return Err(StateError::InvalidOwner { path: pid_path });
    }
    ensure_directory(directory)?;
    let lock_file = match open_locked(&lock_path) {
        Ok(file) => file,
        Err(StateError::Locked { path }) if path == lock_path => {
            return Err(node_already_running(&pid_path));
        }
        Err(error) => return Err(error),
    };
    crate::fs::set_private_file(&lock_path).map_err(|source| inspect(&lock_path, source))?;
    if crate::fs::is_shared_file_handle(&lock_file).map_err(|source| inspect(&lock_path, source))? {
        return Err(inspect(
            &lock_path,
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "node lock file retained shared Windows ACL",
            ),
        ));
    }
    let other_locks = match check_windows_with_lock(directory, Some(&lock_path)) {
        Ok(locks) => locks,
        Err(StateError::LiveOwner { path, pid }) if path == pid_path => {
            return Err(StateError::AlreadyRunning { pid });
        }
        Err(error) => return Err(error),
    };
    drop(other_locks);
    verify_windows_pid_claimable(directory, &pid_path, pid)?;
    write_windows_private_staged(&pid_path, &format!("{pid}\n"))?;
    write_windows_identity(&identity_path, pid)?;
    Ok(NodeClaim::hold(lock_file, pid_path, identity_path))
}

#[cfg(windows)]
fn verify_windows_pid_claimable(
    directory: &Path,
    pid_path: &Path,
    pid: u32,
) -> Result<(), StateError> {
    let mut file = match open_no_follow(pid_path, OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(inspect(pid_path, source)),
    };
    let text = read_text(&mut file, pid_path)?;
    match owner_state(pid_path, &text)? {
        OwnerState::Empty | OwnerState::Stale => Ok(()),
        OwnerState::Live(owner) if owner == pid => Ok(()),
        OwnerState::Live(owner) => {
            if windows_pid_matches_live_node(directory, owner)
                .map_err(|source| inspect(pid_path, source))?
            {
                Err(StateError::AlreadyRunning { pid: owner })
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(windows)]
fn windows_pid_matches_live_node(directory: &Path, pid: u32) -> std::io::Result<bool> {
    let Some((recorded_pid, recorded_created)) = read_node_identity(directory)? else {
        return Ok(true);
    };
    if recorded_pid != pid {
        return Ok(true);
    }
    match win_custody::Process::open(pid, win_custody::ProcessAccess::QueryLimited)
        .and_then(|process| process.creation_time())
    {
        Ok(live_created) => Ok(live_created == recorded_created),
        Err(_) => Ok(false),
    }
}

#[cfg_attr(not(windows), expect(clippy::unnecessary_wraps, unused_variables))]
pub(super) fn node_pid_alive(directory: &Path, pid: u32) -> std::io::Result<bool> {
    if !crate::process_alive(pid) {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        windows_pid_matches_live_node(directory, pid)
    }
    #[cfg(not(windows))]
    {
        Ok(true)
    }
}

#[cfg(windows)]
fn write_windows_private_staged(destination: &Path, content: &str) -> Result<(), StateError> {
    use std::hash::{BuildHasher as _, RandomState};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = RandomState::new().hash_one((std::process::id(), seq));
    let mut staged_os = destination.as_os_str().to_os_string();
    staged_os.push(format!(".{}.{seq}-{nonce:016x}.tmp", std::process::id()));
    let staged = PathBuf::from(staged_os);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0);
    let mut file = open_no_follow(&staged, &options).map_err(|source| inspect(&staged, source))?;
    let outcome = crate::fs::set_private_file(&staged).and_then(|()| {
        if crate::fs::is_shared_file_handle(&file)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "staged state file retained shared Windows ACL",
            ));
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()
    });
    drop(file);
    if let Err(source) = outcome {
        drop(std::fs::remove_file(&staged));
        return Err(inspect(&staged, source));
    }
    if let Err(source) = std::fs::rename(&staged, destination) {
        drop(std::fs::remove_file(&staged));
        return Err(inspect(destination, source));
    }
    Ok(())
}

#[cfg(windows)]
fn write_windows_identity(identity_path: &Path, pid: u32) -> Result<(), StateError> {
    let creation_time =
        match win_custody::Process::open(pid, win_custody::ProcessAccess::QueryLimited)
            .and_then(|process| process.creation_time())
        {
            Ok(created) => Some(created),
            Err(_) => None,
        };
    let Some(created) = creation_time else {
        if let Err(source) = std::fs::remove_file(identity_path)
            && source.kind() != std::io::ErrorKind::NotFound
        {
            return Err(inspect(identity_path, source));
        }
        return Ok(());
    };
    write_windows_private_staged(identity_path, &format!("{pid} {created}\n"))
}

#[cfg(windows)]
pub(super) fn read_node_identity(directory: &Path) -> std::io::Result<Option<(u32, u64)>> {
    let identity_path = directory.join(PID_IDENTITY_FILE_NAME);
    let mut file = match open_no_follow(&identity_path, OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if crate::fs::is_shared_file_handle(&file)? {
        return Ok(None);
    }
    let mut text = String::new();
    Read::by_ref(&mut file)
        .take(129)
        .read_to_string(&mut text)?;
    let mut parts = text.split_whitespace();
    let (Some(pid_str), Some(created_str), None) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    let (Ok(pid), Ok(created)) = (pid_str.parse::<u32>(), created_str.parse::<u64>()) else {
        return Ok(None);
    };
    if pid == 0 {
        return Ok(None);
    }
    Ok(Some((pid, created)))
}

pub(super) fn is_node_lock_held(directory: &Path) -> std::io::Result<bool> {
    #[cfg(windows)]
    let lock_path = directory.join(PID_LOCK_FILE_NAME);
    #[cfg(not(windows))]
    let lock_path = directory.join(PID_FILE_NAME);
    let file = match open_no_follow(&lock_path, OpenOptions::new().read(true).write(true)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    #[cfg(windows)]
    if crate::fs::is_shared_file_handle(&file)? {
        return Ok(false);
    }
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn node_already_running(path: &Path) -> StateError {
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let Ok(mut file) = open_no_follow(path, OpenOptions::new().read(true)) else {
        return StateError::Locked {
            path: path.to_owned(),
        };
    };
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let Ok(text) = read_text(&mut file, path) else {
        return StateError::Locked {
            path: path.to_owned(),
        };
    };
    match owner_state(path, &text) {
        Ok(OwnerState::Live(pid)) => StateError::AlreadyRunning { pid },
        _ => StateError::Locked {
            path: path.to_owned(),
        },
    }
}

#[cfg(not(windows))]
pub(super) fn check(directory: &Path) -> Result<Vec<(PathBuf, File)>, StateError> {
    let entries = std::fs::read_dir(directory).map_err(|source| StateError::Inspect {
        path: directory.to_owned(),
        source,
    })?;
    let mut locks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| StateError::Inspect {
            path: directory.to_owned(),
            source,
        })?;
        let path = entry.path();
        let extension = path.extension().and_then(std::ffi::OsStr::to_str);
        if !matches!(extension, Some("pid" | "lock")) {
            continue;
        }
        if directory_lock_is_stale(&entry, &path)? {
            continue;
        }
        let mut file =
            open_no_follow(&path, OpenOptions::new().read(true).write(true)).map_err(|source| {
                StateError::Inspect {
                    path: path.clone(),
                    source,
                }
            })?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(StateError::Locked { path }),
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(StateError::Inspect { path, source });
            }
        }
        let text = read_text(&mut file, &path)?;
        if text.trim().is_empty() && extension == Some("lock") {
            locks.push((path, file));
            continue;
        }
        match owner_state(&path, &text)? {
            OwnerState::Live(pid) => return Err(StateError::LiveOwner { path, pid }),
            OwnerState::Stale => locks.push((path, file)),
            OwnerState::Empty => return Err(StateError::InvalidOwner { path }),
        }
    }
    Ok(locks)
}

#[cfg(windows)]
pub(super) fn check(directory: &Path) -> Result<Vec<(PathBuf, File)>, StateError> {
    check_windows_with_lock(directory, None)
}

#[cfg(windows)]
fn check_windows_with_lock(
    directory: &Path,
    held_lock_path: Option<&Path>,
) -> Result<Vec<(PathBuf, File)>, StateError> {
    let pid_path = directory.join(PID_FILE_NAME);
    let lock_path = directory.join(PID_LOCK_FILE_NAME);
    let entries = std::fs::read_dir(directory).map_err(|source| StateError::Inspect {
        path: directory.to_owned(),
        source,
    })?;
    let mut locks = Vec::new();
    let mut lock_held = held_lock_path == Some(lock_path.as_path());
    for entry in entries {
        let entry = entry.map_err(|source| StateError::Inspect {
            path: directory.to_owned(),
            source,
        })?;
        let path = entry.path();
        if Some(path.as_path()) == held_lock_path {
            continue;
        }
        let extension = path.extension().and_then(std::ffi::OsStr::to_str);
        if !matches!(extension, Some("pid" | "lock")) {
            continue;
        }
        if directory_lock_is_stale(&entry, &path)? {
            continue;
        }
        if path == pid_path {
            if !lock_held {
                let sidecar = open_locked(&lock_path)?;
                locks.push((lock_path.clone(), sidecar));
                lock_held = true;
            }
            let mut file = open_no_follow(&path, OpenOptions::new().read(true))
                .map_err(|source| inspect(&path, source))?;
            let text = read_text(&mut file, &path)?;
            match owner_state(&path, &text)? {
                OwnerState::Live(pid) => {
                    if windows_pid_matches_live_node(directory, pid)
                        .map_err(|source| inspect(&path, source))?
                    {
                        return Err(StateError::LiveOwner { path, pid });
                    }
                }
                OwnerState::Stale => {}
                OwnerState::Empty => return Err(StateError::InvalidOwner { path }),
            }
            continue;
        }
        if path == lock_path {
            if lock_held {
                continue;
            }
            let sidecar = open_locked(&lock_path)?;
            locks.push((lock_path.clone(), sidecar));
            lock_held = true;
            continue;
        }
        let mut file =
            open_no_follow(&path, OpenOptions::new().read(true).write(true)).map_err(|source| {
                StateError::Inspect {
                    path: path.clone(),
                    source,
                }
            })?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(StateError::Locked { path }),
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(StateError::Inspect { path, source });
            }
        }
        let text = read_text(&mut file, &path)?;
        if text.trim().is_empty() && extension == Some("lock") {
            locks.push((path, file));
            continue;
        }
        match owner_state(&path, &text)? {
            OwnerState::Live(pid) => return Err(StateError::LiveOwner { path, pid }),
            OwnerState::Stale => locks.push((path, file)),
            OwnerState::Empty => return Err(StateError::InvalidOwner { path }),
        }
    }
    Ok(locks)
}

fn open_locked(path: &Path) -> Result<File, StateError> {
    let file = open_no_follow(path, OpenOptions::new().read(true).write(true).create(true))
        .map_err(|source| StateError::Inspect {
            path: path.to_owned(),
            source,
        })?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(StateError::Locked {
            path: path.to_owned(),
        }),
        Err(std::fs::TryLockError::Error(source)) => Err(StateError::Inspect {
            path: path.to_owned(),
            source,
        }),
    }
}

#[cfg(not(windows))]
fn rewrite(file: &mut File, path: &Path, pid: u32) -> Result<(), StateError> {
    let text = read_text(file, path)?;
    match owner_state(path, &text)? {
        OwnerState::Empty | OwnerState::Stale => {}
        OwnerState::Live(owner) if owner == pid => {}
        OwnerState::Live(owner) => {
            return Err(StateError::LiveOwner {
                path: path.to_owned(),
                pid: owner,
            });
        }
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|source| inspect(path, source))?;
    file.set_len(0).map_err(|source| inspect(path, source))?;
    writeln!(file, "{pid}").map_err(|source| inspect(path, source))?;
    file.sync_all().map_err(|source| inspect(path, source))?;
    Ok(())
}

fn read_text(file: &mut File, path: &Path) -> Result<String, StateError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|source| inspect(path, source))?;
    let mut text = String::new();
    Read::by_ref(file)
        .take(1025)
        .read_to_string(&mut text)
        .map_err(|source| inspect(path, source))?;
    Ok(text)
}

enum OwnerState {
    Empty,
    Stale,
    Live(u32),
}

fn owner_state(path: &Path, text: &str) -> Result<OwnerState, StateError> {
    if text.len() > 1024 {
        return Err(StateError::InvalidOwner {
            path: path.to_owned(),
        });
    }
    if text.trim().is_empty() {
        return Ok(OwnerState::Empty);
    }
    let pid = text
        .trim()
        .parse::<u32>()
        .map_err(|_| StateError::InvalidOwner {
            path: path.to_owned(),
        })?;
    let raw = i32::try_from(pid).map_err(|_| StateError::InvalidOwner {
        path: path.to_owned(),
    })?;
    if raw <= 0 {
        return Err(StateError::InvalidOwner {
            path: path.to_owned(),
        });
    }
    if crate::process_alive(pid) {
        Ok(OwnerState::Live(pid))
    } else {
        Ok(OwnerState::Stale)
    }
}

fn inspect(path: &Path, source: std::io::Error) -> StateError {
    StateError::Inspect {
        path: path.to_owned(),
        source,
    }
}

const DIRECTORY_LOCK_STALE: std::time::Duration = std::time::Duration::from_secs(10);

fn directory_lock_is_stale(entry: &std::fs::DirEntry, path: &Path) -> Result<bool, StateError> {
    let inspect = |source| StateError::Inspect {
        path: path.to_owned(),
        source,
    };
    let kind = entry.file_type().map_err(inspect)?;
    if !kind.is_dir() {
        return Ok(false);
    }
    let modified = entry
        .metadata()
        .map_err(inspect)?
        .modified()
        .map_err(inspect)?;
    let held = match std::time::SystemTime::now().duration_since(modified) {
        Ok(age) => age < DIRECTORY_LOCK_STALE,
        Err(_future) => true,
    };
    if held {
        return Err(StateError::Locked {
            path: path.to_owned(),
        });
    }
    Ok(true)
}
