use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use config::{Environment, Paths};

use crate::{Error, Report};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    NoPidFile,
    NotRunning,
    Stopped { message: String },
}

pub fn stop_marker_path(state_dir: &Path, pid: u32) -> PathBuf {
    state_dir.join("run").join(format!("stop.{pid}"))
}

pub fn write_stop_marker(state_dir: &Path, pid: u32) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static STOP_SEQ: AtomicU64 = AtomicU64::new(0);
    let marker = stop_marker_path(state_dir, pid);
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
        config::fs::set_private_dir(parent)?;
    }
    let seq = STOP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut staged_os = marker.as_os_str().to_os_string();
    staged_os.push(format!(".{}.{seq}.tmp", std::process::id()));
    let staged = PathBuf::from(staged_os);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0);
    }
    let mut file = options.open(&staged)?;
    let write_result = config::fs::set_private_file(&staged).and_then(|()| {
        #[cfg(windows)]
        if config::fs::is_shared_file_handle(&file)? {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "staged stop marker retained shared Windows ACL",
            ));
        }
        file.write_all(b"stop\n")?;
        file.sync_all()
    });
    drop(file);
    if let Err(error) = write_result {
        drop(std::fs::remove_file(&staged));
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&staged, &marker) {
        drop(std::fs::remove_file(&staged));
        return Err(error);
    }
    Ok(marker)
}

pub fn stop_marker_triggered(marker: &Path) -> std::io::Result<bool> {
    let meta = match std::fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(false);
    }
    let file = match OpenOptions::new().read(true).open(marker) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        Ok(!config::fs::is_shared_file_handle(&file)?)
    }
    #[cfg(not(windows))]
    {
        Ok(true)
    }
}

pub(crate) async fn read_pid(env: &Environment) -> Result<Option<u32>, Error> {
    let paths = Paths::new(env)?;
    let root = paths.state_dir();
    let path = paths.pid_file();
    tokio::task::spawn_blocking(move || read_file(&root, &path)).await?
}

fn read_file(root: &Path, path: &Path) -> Result<Option<u32>, Error> {
    match std::fs::symlink_metadata(path) {
        #[cfg(unix)]
        Ok(_) => {}
        #[cfg(not(unix))]
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(Error::Pid);
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    if !std::fs::symlink_metadata(root)?.is_dir() {
        return Err(Error::Pid);
    }
    let root = config::fs::canonical_path(root)?;
    let target = config::fs::canonical_path(path)?;
    if !target.starts_with(&root) {
        return Err(Error::Pid);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits());
    let file = options.open(target)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Pid);
    }
    let mut text = String::new();
    file.take(33).read_to_string(&mut text)?;
    if text.len() > 32 {
        return Err(Error::Pid);
    }
    let number: u32 = text.trim().parse().map_err(|_| Error::Pid)?;
    if number <= 1 {
        return Err(Error::Pid);
    }
    #[cfg(unix)]
    if i32::try_from(number).is_err() {
        return Err(Error::Pid);
    }
    Ok(Some(number))
}

pub(crate) async fn stop_detailed(env: &Environment) -> Result<StopOutcome, Error> {
    let Some(pid) = read_pid(env).await? else {
        return Ok(StopOutcome::NoPidFile);
    };
    signal_stop(env, pid).await
}

pub(crate) async fn stop(env: &Environment) -> Result<Report, Error> {
    let message = match stop_detailed(env).await? {
        StopOutcome::NoPidFile => "No running instance found (no PID file).\n".to_owned(),
        StopOutcome::NotRunning => "PID file exists but process is not running.\n".to_owned(),
        StopOutcome::Stopped { message } => message,
    };
    Ok(Report::success(message))
}

#[cfg(unix)]
#[expect(clippy::unused_async)]
async fn signal_stop(_env: &Environment, pid: u32) -> Result<StopOutcome, Error> {
    let raw = i32::try_from(pid).map_err(|_| Error::Pid)?;
    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(raw),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        Ok(()) => Ok(StopOutcome::Stopped {
            message: format!("Sent SIGTERM to PID {pid}\n"),
        }),
        Err(nix::errno::Errno::ESRCH) => Ok(StopOutcome::NotRunning),
        Err(error) => Err(Error::Signal(error.into())),
    }
}

#[cfg(windows)]
const WINDOWS_GRACEFUL_STOP: std::time::Duration = std::time::Duration::from_secs(12);
#[cfg(windows)]
const WINDOWS_FORCE_STOP: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(windows)]
const ERROR_INVALID_PARAMETER: i32 = 87;

#[cfg(windows)]
fn open_verified_windows_node(
    state_dir: &Path,
    pid: u32,
) -> Result<Option<win_custody::Process>, Error> {
    if !config::is_node_lock_held(state_dir).map_err(Error::Signal)? {
        return Ok(None);
    }
    let Some((identity_pid, expected_created)) =
        config::read_node_identity(state_dir).map_err(Error::Signal)?
    else {
        return Ok(None);
    };
    if identity_pid != pid {
        return Ok(None);
    }
    let process = match win_custody::Process::open(pid, win_custody::ProcessAccess::Terminate) {
        Ok(process) => process,
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) => return Ok(None),
        Err(error) => return Err(Error::Signal(error)),
    };
    if process.pid().map_err(Error::Signal)? != pid
        || process.creation_time().map_err(Error::Signal)? != expected_created
    {
        return Ok(None);
    }
    if process.exit_code().map_err(Error::Signal)?.is_some() {
        return Ok(None);
    }
    if !config::is_node_lock_held(state_dir).map_err(Error::Signal)? {
        return Ok(None);
    }
    Ok(Some(process))
}

#[cfg(windows)]
async fn signal_stop(env: &Environment, pid: u32) -> Result<StopOutcome, Error> {
    let state_dir = Paths::new(env)?.state_dir();
    let open_dir = state_dir.clone();
    let Some(process) =
        tokio::task::spawn_blocking(move || open_verified_windows_node(&open_dir, pid)).await??
    else {
        return Ok(StopOutcome::NotRunning);
    };
    let marker_dir = state_dir.clone();
    let marker = tokio::task::spawn_blocking(move || write_stop_marker(&marker_dir, pid)).await??;
    let wait_result = tokio::task::spawn_blocking(move || -> Result<(), Error> {
        match process
            .wait(Some(WINDOWS_GRACEFUL_STOP))
            .map_err(Error::Signal)?
        {
            win_custody::WaitOutcome::Signaled | win_custody::WaitOutcome::Abandoned => Ok(()),
            win_custody::WaitOutcome::TimedOut => {
                if let Err(error) = process.terminate(1) {
                    if process.exit_code().map_err(Error::Signal)?.is_some() {
                        return Ok(());
                    }
                    return Err(Error::Signal(error));
                }
                match process
                    .wait(Some(WINDOWS_FORCE_STOP))
                    .map_err(Error::Signal)?
                {
                    win_custody::WaitOutcome::Signaled | win_custody::WaitOutcome::Abandoned => {
                        Ok(())
                    }
                    win_custody::WaitOutcome::TimedOut => Err(Error::Signal(
                        std::io::Error::other(format!("PID {pid} did not exit after termination")),
                    )),
                }
            }
        }
    })
    .await?;
    let cleanup = marker;
    drop(tokio::task::spawn_blocking(move || std::fs::remove_file(cleanup)).await);
    wait_result?;
    Ok(StopOutcome::Stopped {
        message: format!("Stopped PID {pid}\n"),
    })
}

#[cfg(not(any(unix, windows)))]
#[expect(clippy::unused_async)]
async fn signal_stop(_env: &Environment, _pid: u32) -> Result<StopOutcome, Error> {
    Err(Error::Signal(std::io::Error::new(
        ErrorKind::Unsupported,
        "process signaling is unsupported on this platform",
    )))
}

pub(crate) async fn status(env: &Environment) -> Result<String, Error> {
    let Some(pid) = read_pid(env).await? else {
        return Ok("RivetHub is not running (no PID file).\n".to_owned());
    };
    let state_dir = Paths::new(env)?.state_dir();
    let alive =
        tokio::task::spawn_blocking(move || config::node_pid_alive(&state_dir, pid)).await??;
    if alive {
        Ok(format!(
            "RivetHub is running (PID {pid}; health unavailable).\n"
        ))
    } else {
        Ok("RivetHub is not running (stale PID file).\n".to_owned())
    }
}
