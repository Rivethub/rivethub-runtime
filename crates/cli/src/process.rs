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
async fn signal_stop(env: &Environment, pid: u32) -> Result<StopOutcome, Error> {
    if !config::process_alive(pid) {
        return Ok(StopOutcome::NotRunning);
    }
    let state_dir = Paths::new(env)?.state_dir();
    let marker = stop_marker_path(&state_dir, pid);
    let write_marker = marker.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        if let Some(parent) = write_marker.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&write_marker, b"stop\n")?;
        Ok(())
    })
    .await??;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while config::process_alive(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    if config::process_alive(pid) {
        tokio::task::spawn_blocking(move || terminate_windows(pid)).await??;
        let kill_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while config::process_alive(pid) && tokio::time::Instant::now() < kill_deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    let cleanup = marker;
    drop(tokio::task::spawn_blocking(move || std::fs::remove_file(cleanup)).await);
    Ok(StopOutcome::Stopped {
        message: format!("Stopped PID {pid}\n"),
    })
}

#[cfg(windows)]
fn terminate_windows(pid: u32) -> Result<(), Error> {
    let target = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new()
        .map_err(|error| Error::Signal(std::io::Error::other(error.to_string())))?;
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[target]),
        false,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    if let Some(process) = system.process(target) {
        let _: bool = process.kill();
    }
    Ok(())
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
    if config::process_alive(pid) {
        Ok(format!(
            "RivetHub is running (PID {pid}; health unavailable).\n"
        ))
    } else {
        Ok("RivetHub is not running (stale PID file).\n".to_owned())
    }
}
