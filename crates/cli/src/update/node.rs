#[cfg(any(target_os = "linux", windows, test))]
use std::ffi::{OsStr, OsString};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::Duration;

use config::Environment;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::UpdateError;
use crate::service::command::{capture, require_success};
#[cfg(any(target_os = "linux", windows, test))]
use crate::{Cli, Command};
use crate::{Error, Report, process};

const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const READY_SECONDS: &str = "30";
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Restart {
    #[cfg(unix)]
    Service,
    Standalone,
    Skipped,
}

impl Restart {
    #[cfg(unix)]
    pub(super) async fn plan(unit: &Path, no_restart: bool) -> Result<Self, UpdateError> {
        if no_restart {
            return Ok(Self::Skipped);
        }
        match tokio::fs::metadata(unit).await {
            Ok(metadata) if metadata.is_file() => Ok(Self::Service),
            Ok(_) => Err(UpdateError::Path(unit.to_path_buf())),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(Self::Standalone),
            Err(source) => Err(UpdateError::Unit {
                path: unit.to_path_buf(),
                source,
            }),
        }
    }
}

pub(super) async fn restart_standalone(
    binary: &Path,
    env: &Environment,
    shutdown: &CancellationToken,
    report: &mut Report,
) -> Result<(), UpdateError> {
    let pid = process::read_pid(env)
        .await
        .map_err(|source| failed("read the node's PID file", source))?;
    let Some(pid) = pid else {
        report
            .stdout
            .push_str("No RivetHub node is running, so none needed a restart.\n");
        return Ok(());
    };
    let state_dir = config::Paths::new(env)
        .map_err(|source| failed("resolve state directory", source.into()))?
        .state_dir();
    let alive = tokio::task::spawn_blocking(move || config::node_pid_alive(&state_dir, pid))
        .await
        .map_err(|source| failed("check node process state", Error::from(source)))?
        .map_err(|source| failed("check node process state", source.into()))?;
    if !alive {
        report
            .stdout
            .push_str("No RivetHub node is running (stale PID file), so none needed a restart.\n");
        return Ok(());
    }
    let Some(flags) = local_flags(pid).await? else {
        report.stdout.extend([
            "The RivetHub node running as PID ",
            &pid.to_string(),
            " was not started by `rh local`; restart it to run the new binary.\n",
        ]);
        return Ok(());
    };
    report
        .stdout
        .extend(["Stopping the local node (PID ", &pid.to_string(), ")...\n"]);
    stop_running(env, pid).await?;
    wait_gone(pid, shutdown).await?;
    report
        .stdout
        .push_str("Starting the local node with the new binary...\n");
    let mut command = tokio::process::Command::new(binary);
    command
        .env_clear()
        .envs(env.iter())
        .kill_on_drop(true)
        .args(["local", "--ensure", "--wait", READY_SECONDS])
        .args(&flags);
    let started = capture(command, "rh", shutdown)
        .await
        .and_then(require_success)
        .map_err(|source| {
            failed(
                format!("start {} local --ensure", binary.display()),
                source.into(),
            )
        })?;
    report.stdout.push_str(&started.stdout);
    report.stderr.push_str(&started.stderr);
    Ok(())
}

#[cfg(unix)]
#[expect(clippy::unused_async)]
async fn stop_running(_env: &Environment, pid: u32) -> Result<(), UpdateError> {
    let raw =
        i32::try_from(pid).map_err(|_| failed(format!("send SIGTERM to PID {pid}"), Error::Pid))?;
    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(raw),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(error) => Err(failed(
            format!("send SIGTERM to PID {pid}"),
            Error::Signal(error.into()),
        )),
    }
}

#[cfg(not(unix))]
async fn stop_running(env: &Environment, pid: u32) -> Result<(), UpdateError> {
    let outcome = process::stop_detailed(env)
        .await
        .map_err(|source| failed(format!("stop PID {pid}"), source))?;
    if matches!(
        outcome,
        process::StopOutcome::NoPidFile | process::StopOutcome::NotRunning
    ) && config::process_alive(pid)
    {
        return Err(failed(
            format!("stop PID {pid}"),
            Error::Signal(std::io::Error::other(
                "node process identity could not be verified for shutdown",
            )),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn local_flags(pid: u32) -> Result<Option<Vec<String>>, UpdateError> {
    let path = PathBuf::from(format!("/proc/{pid}/cmdline"));
    let cmdline = tokio::fs::read(&path)
        .await
        .map_err(|source| failed(format!("read {}", path.display()), source.into()))?;
    Ok(local_arguments(&cmdline))
}

#[cfg(windows)]
async fn local_flags(pid: u32) -> Result<Option<Vec<String>>, UpdateError> {
    tokio::task::spawn_blocking(move || {
        let target = sysinfo::Pid::from_u32(pid);
        let mut system = sysinfo::System::new().map_err(|error| {
            failed(
                format!("inspect PID {pid}"),
                Error::Io(std::io::Error::other(error.to_string())),
            )
        })?;
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[target]),
            false,
            sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
        );
        let Some(process) = system.process(target) else {
            return Err(failed(
                format!("inspect PID {pid}"),
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "process not found",
                )),
            ));
        };
        Ok(local_arguments_os(process.cmd()))
    })
    .await?
}

#[cfg(not(any(target_os = "linux", windows)))]
#[expect(clippy::unused_async)]
async fn local_flags(_pid: u32) -> Result<Option<Vec<String>>, UpdateError> {
    Ok(Some(Vec::new()))
}

#[cfg(target_os = "linux")]
fn local_arguments(cmdline: &[u8]) -> Option<Vec<String>> {
    let args: Vec<OsString> = cmdline
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(|argument| OsStr::from_bytes(argument).to_owned())
        .collect();
    local_arguments_os(&args)
}

#[cfg(any(target_os = "linux", windows, test))]
fn local_arguments_os(cmdline: &[OsString]) -> Option<Vec<String>> {
    let mut from_local = cmdline
        .iter()
        .skip(1)
        .skip_while(|argument| argument.as_os_str() != OsStr::new("local"))
        .peekable();
    from_local.peek()?;
    let argv = std::iter::once(OsString::from("rh"))
        .chain(from_local.filter(|argument| !argument.is_empty()).cloned());
    let parsed = Cli::parse_args(argv).ok();
    match parsed {
        Some(Cli {
            command:
                Some(Command::Local {
                    port,
                    no_lan,
                    no_cloud,
                    ..
                }),
        }) => Some(bind_flags(port, no_lan, no_cloud)),
        Some(_) | None => None,
    }
}

#[cfg(any(target_os = "linux", windows, test))]
fn bind_flags(port: Option<u16>, no_lan: bool, no_cloud: bool) -> Vec<String> {
    let mut flags = Vec::new();
    if let Some(port) = port {
        flags.extend(["--port".to_owned(), port.to_string()]);
    }
    if no_lan {
        flags.push("--no-lan".to_owned());
    }
    if no_cloud {
        flags.push("--no-cloud".to_owned());
    }
    flags
}

async fn wait_gone(pid: u32, shutdown: &CancellationToken) -> Result<(), UpdateError> {
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        if !config::process_alive(pid) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(UpdateError::Stopping {
                pid,
                seconds: STOP_TIMEOUT.as_secs(),
            });
        }
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return Err(UpdateError::Cancelled),
            () = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

fn failed(action: impl Into<String>, source: Error) -> UpdateError {
    UpdateError::Local {
        action: action.into(),
        source: Box::new(source),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::local_arguments_os;

    #[test]
    fn local_arguments_os_preserves_port_no_lan_and_no_cloud() {
        let args: Vec<OsString> = [
            "C:\\Program Files\\RivetHub\\rh.exe",
            "local",
            "--port",
            "6123",
            "--no-lan",
            "--no-cloud",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(
            local_arguments_os(&args),
            Some(vec![
                "--port".to_owned(),
                "6123".to_owned(),
                "--no-lan".to_owned(),
                "--no-cloud".to_owned(),
            ])
        );
    }

    #[test]
    fn local_arguments_os_returns_none_for_non_local_commands() {
        let args: Vec<OsString> = ["rh.exe", "start"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(local_arguments_os(&args), None);
    }
}
