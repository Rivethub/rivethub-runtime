pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub mod guard;
pub mod provider;

#[cfg(unix)]
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use nix::sys::signal::Signal;
#[cfg(unix)]
use tokio::io::AsyncReadExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use guard::{Guarded, SpawnGuarded};

pub const DEAD_POSTGRES: &str = "postgres://127.0.0.1:1/none";

pub fn preserve_system_env(command: &mut Command) {
    #[cfg(windows)]
    {
        let host = config::Environment::from_process();
        for key in ["SYSTEMROOT", "WINDIR", "SystemDrive", "TEMP", "TMP", "PATH"] {
            if let Some(value) = host.get(key) {
                command.env(key, value);
            }
        }
    }
    #[cfg(not(windows))]
    let _: &mut Command = command;
}

pub fn provider_at(home: &Path, base: &str, extra: &str) -> String {
    format!(
        "runtime:\n  workspace: {home}\n  default_agent: main\nagents:\n  main:\n    provider: p\n    model: m\nproviders:\n  p:\n    type: openai-compatible\n    base_url: {base}\n    model: m\n{extra}",
        home = home.display()
    )
}

pub fn provider_config(home: &Path, postgres: impl std::fmt::Display, extra: &str) -> String {
    provider_at(
        home,
        "http://127.0.0.1:1",
        &format!("memory:\n  postgres:\n    connection_string: {postgres}\n{extra}"),
    )
}

pub fn write_state(home: &Path, body: &str) -> TestResult {
    let state = home.join(".rivethub");
    std::fs::create_dir_all(&state)?;
    std::fs::write(state.join("config.yaml"), body)?;
    Ok(())
}

#[cfg(unix)]
pub fn signal(pid: u32, signal: Signal) -> TestResult {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(i32::try_from(pid)?), signal)?;
    Ok(())
}

#[cfg(unix)]
pub fn terminate(pid: u32) -> TestResult {
    signal(pid, Signal::SIGTERM)
}

#[cfg(unix)]
#[derive(Debug)]
pub struct Blackhole {
    pub address: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for Blackhole {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(unix)]
pub async fn blackhole() -> TestResult<Blackhole> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0_u8; 1024];
                while matches!(stream.read(&mut buf).await, Ok(read) if read > 0) {}
            });
        }
    });
    Ok(Blackhole { address, task })
}

#[derive(Debug)]
pub struct Started {
    pub child: Guarded,
    pub logs: tokio::task::JoinHandle<std::io::Result<String>>,
    pub state_dir: Option<PathBuf>,
}

pub async fn start(mut command: Command, needles: &'static [&str]) -> TestResult<Started> {
    let mut child = command
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn_guarded()?;
    let stderr = child.stderr.take().ok_or("missing stderr")?;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let logs = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut text = String::new();
        let mut pending: Vec<&str> = needles.to_vec();
        let mut ready = Some(ready_tx);
        while let Some(line) = lines.next_line().await? {
            if let Some(index) = pending.iter().position(|needle| line.contains(needle)) {
                pending.swap_remove(index);
            }
            if pending.is_empty()
                && let Some(sender) = ready.take()
                && sender.send(()).is_err()
            {
                return Err(std::io::Error::other("readiness listener dropped"));
            }
            text.push_str(&line);
            text.push('\n');
        }
        Ok(text)
    });
    if tokio::time::timeout(Duration::from_secs(30), ready_rx).await == Ok(Ok(())) {
        return Ok(Started {
            child,
            logs,
            state_dir: None,
        });
    }
    if child.try_wait()?.is_none() {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            terminate(pid)?;
        }
        #[cfg(not(unix))]
        drop(child.kill().await);
    }
    let text = tokio::time::timeout(Duration::from_secs(30), logs).await???;
    Err(format!("{needles:?} did not appear: {text}").into())
}

pub async fn stop(started: Started) -> TestResult<String> {
    let Started {
        mut child,
        logs,
        state_dir,
    } = started;
    #[cfg(unix)]
    {
        drop(state_dir);
        terminate(child.id().ok_or("process already stopped")?)?;
    }
    #[cfg(not(unix))]
    {
        let pid = child.id().ok_or("process already stopped")?;
        if let Some(state_dir) = state_dir {
            let marker = cli::stop_marker_path(&state_dir, pid);
            if let Some(parent) = marker.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&marker, b"stop\n")?;
        } else {
            child.kill().await?;
        }
    }
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait()).await??;
    let text = tokio::time::timeout(Duration::from_secs(30), logs).await???;
    if status.success() {
        Ok(text)
    } else {
        Err(format!("exit {status}\n{text}").into())
    }
}
