use std::fs::{DirBuilder, File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Stdio;
use std::time::Duration;

use config::model::GatewaySection;
use config::{Config, Environment, Paths};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::time::Instant;

use super::{apply_bind, bind_host, bind_port, refuse_cloud_left_on};
use crate::exit::Exit;
use crate::status::{Endpoint, probe_endpoint};
use crate::{Error, Report, process};

const LOCK_DIRECTORY: &str = "run";
const LOCK_FILE: &str = "local-start.lock";
const LOG_FILE: &str = "local.log";
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy)]
pub(crate) struct Ensure {
    pub(crate) port: Option<u16>,
    pub(crate) no_lan: bool,
    pub(crate) no_cloud: bool,
    pub(crate) wait_seconds: u64,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    AlreadyRunning,
    Started,
}

pub(crate) struct Ready {
    outcome: Outcome,
    origin: String,
    port: u16,
    pid: Option<u32>,
    health: NodeIdentity,
    adopted: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NodeIdentity {
    name: String,
    node: String,
    version: Option<String>,
    policy: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct CloudPolicy {
    cloud: Option<String>,
}

impl NodeIdentity {
    fn cloud_disabled(&self) -> bool {
        self.policy.as_ref().is_some_and(|raw| {
            matches!(
                serde_json::from_str::<CloudPolicy>(raw.get()),
                Ok(CloudPolicy { cloud: Some(cloud) }) if cloud == "disabled"
            )
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Unrecognized {
    #[error("only 200 and 503 come from a RivetHub node")]
    Status,
    #[error("the body is not a RivetHub health body: {0}")]
    Body(#[from] serde_json::Error),
    #[error("the health body names no node")]
    Anonymous,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error(
        "port {port} is in use by something that is not a RivetHub node ({origin}/healthz answered {status} without a RivetHub health body); stop it or use --port"
    )]
    PortInUse {
        origin: String,
        port: u16,
        status: reqwest::StatusCode,
        source: Unrecognized,
    },
    #[error(
        "RivetHub local node did not answer at {origin} within {seconds}s{cause}; its output is in {}",
        log.display()
    )]
    NotReady {
        origin: String,
        port: u16,
        seconds: u64,
        cause: String,
        log: PathBuf,
    },
}

enum Probe {
    Silent,
    Node(Box<NodeIdentity>),
    Foreign {
        status: reqwest::StatusCode,
        source: Unrecognized,
    },
}

struct Target {
    endpoint: Endpoint,
    origin: String,
    port: u16,
}

impl Target {
    fn foreign(&self, status: reqwest::StatusCode, source: Unrecognized) -> Refusal {
        Refusal::PortInUse {
            origin: self.origin.clone(),
            port: self.port,
            status,
            source,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Summary<'a> {
    Started(Running<'a>),
    AlreadyRunning(Running<'a>),
    Failed(Failure<'a>),
}

#[derive(Serialize)]
struct Running<'a> {
    origin: &'a str,
    port: u16,
    pid: Option<u32>,
    node: &'a str,
    version: Option<&'a str>,
}

#[derive(Serialize)]
struct Failure<'a> {
    reason: FailureReason,
    error: String,
    origin: Option<&'a str>,
    port: Option<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum FailureReason {
    PortInUse,
    NotReady,
    Error,
}

pub(crate) async fn ensure(
    env: &Environment,
    request: Ensure,
) -> Result<Result<Ready, Refusal>, Error> {
    if request.port == Some(0) {
        return Err(Error::GatewayPort);
    }
    let (config, adopted) = bound_config(env, request).await?;
    let endpoint = probe_endpoint(env, &config).await?;
    let origin = endpoint.url.origin().ascii_serialization();
    let port = endpoint.url.port_or_known_default().ok_or(Error::Address)?;
    let target = Target {
        endpoint,
        origin,
        port,
    };
    let (outcome, health) = match probe(&target, PROBE_TIMEOUT).await? {
        Probe::Node(health) => (Outcome::AlreadyRunning, *health),
        Probe::Foreign { status, source } => return Ok(Err(target.foreign(status, source))),
        Probe::Silent => match start(env, request, &target).await? {
            Ok(ready) => ready,
            Err(refusal) => return Ok(Err(refusal)),
        },
    };
    if request.no_cloud && !health.cloud_disabled() {
        return Err(Error::NodeCloudLeftOn {
            origin: target.origin,
        });
    }
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let pid = process::read_pid(env).await.unwrap_or_default();
    Ok(Ok(Ready {
        outcome,
        origin: target.origin,
        port: target.port,
        pid,
        health,
        adopted,
    }))
}

pub(crate) fn render(result: Result<Result<Ready, Refusal>, Error>, json: bool) -> Report {
    match (result, json) {
        (Ok(Ok(ready)), false) => human(&ready),
        (Ok(Ok(ready)), true) => {
            let running = Running {
                origin: &ready.origin,
                port: ready.port,
                pid: ready.pid,
                node: &ready.health.node,
                version: ready.health.version.as_deref(),
            };
            let mut report = machine(
                &match ready.outcome {
                    Outcome::Started => Summary::Started(running),
                    Outcome::AlreadyRunning => Summary::AlreadyRunning(running),
                },
                Exit::Ok,
            );
            report.stderr = notice(&ready);
            report
        }
        (Ok(Err(refusal)), false) => Report::failure(&refusal),
        (Ok(Err(refusal)), true) => {
            let (reason, origin, port) = match &refusal {
                Refusal::PortInUse { origin, port, .. } => (FailureReason::PortInUse, origin, port),
                Refusal::NotReady { origin, port, .. } => (FailureReason::NotReady, origin, port),
            };
            failed(Failure {
                reason,
                error: refusal.to_string(),
                origin: Some(origin),
                port: Some(*port),
            })
        }
        (Err(error), false) => Report::failure(&error),
        (Err(error), true) => failed(Failure {
            reason: FailureReason::Error,
            error: error.to_string(),
            origin: None,
            port: None,
        }),
    }
}

fn human(ready: &Ready) -> Report {
    let origin = &ready.origin;
    let mut report = Report::success(match ready.outcome {
        Outcome::AlreadyRunning => format!("RivetHub local node is running at {origin}\n"),
        Outcome::Started => format!("Started RivetHub local node at {origin}\n"),
    });
    report.stderr = notice(ready);
    report
}

fn notice(ready: &Ready) -> String {
    match &ready.adopted {
        Some(notice) => format!("{notice}\n"),
        None => String::new(),
    }
}

fn failed(failure: Failure<'_>) -> Report {
    let stderr = format!("Error: {}\n", failure.error);
    let mut report = machine(&Summary::Failed(failure), Exit::Failure);
    report.stderr = stderr;
    report
}

fn machine(summary: &Summary<'_>, exit: Exit) -> Report {
    match serde_json::to_string(summary) {
        Ok(line) => Report {
            stdout: format!("{line}\n"),
            stderr: String::new(),
            exit,
            stdout_raw: Vec::new(),
        },
        Err(error) => Report::failure(&Error::from(error)),
    }
}

async fn start(
    env: &Environment,
    request: Ensure,
    target: &Target,
) -> Result<Result<(Outcome, NodeIdentity), Refusal>, Error> {
    let paths = Paths::new(env)?;
    let deadline = Instant::now() + Duration::from_secs(request.wait_seconds);
    let run = paths.state_dir().join(LOCK_DIRECTORY);
    let logs = paths.logs_dir();
    let held = tokio::task::spawn_blocking(move || lock(&run)).await??;
    let outcome = match &held {
        Some(_) => match probe(target, PROBE_TIMEOUT).await? {
            Probe::Silent => {
                spawn(env, request, paths.home(), &logs)?;
                Outcome::Started
            }
            Probe::Node(health) => return Ok(Ok((Outcome::AlreadyRunning, *health))),
            Probe::Foreign { status, source } => return Ok(Err(target.foreign(status, source))),
        },
        None => Outcome::AlreadyRunning,
    };
    let last = wait_until(target, deadline).await?;
    drop(held);
    Ok(match last {
        Probe::Node(health) => Ok((outcome, *health)),
        Probe::Foreign { status, source } => Err(target.foreign(status, source)),
        Probe::Silent => Err(Refusal::NotReady {
            origin: target.origin.clone(),
            port: target.port,
            seconds: request.wait_seconds,
            cause: refused_token(env)?,
            log: logs.join(LOG_FILE),
        }),
    })
}

fn refused_token(env: &Environment) -> Result<String, Error> {
    let state = gateway::state_dir(env)?;
    Ok(match gateway::local_owner::read_token(&state) {
        Err(error) => format!(" ({error})"),
        Ok(_) => String::new(),
    })
}

async fn bound_config(
    env: &Environment,
    request: Ensure,
) -> Result<(Config, Option<String>), Error> {
    let env = env.clone();
    let Ensure { port, no_lan, .. } = request;
    tokio::task::spawn_blocking(move || {
        let adopted = config::adopt_legacy_state(&env)?;
        let mut config = match config::resolve_config_path(&env)? {
            Some(location) => {
                let config = Config::load(&env, &location)?.config;
                refuse_cloud_left_on(&config, request.no_cloud, location.path())?;
                config
            }
            None => generated(&env, port, no_lan)?,
        };
        apply_bind(&mut config, port, no_lan);
        Ok((config, adopted))
    })
    .await?
}

fn generated(env: &Environment, port: Option<u16>, no_lan: bool) -> Result<Config, Error> {
    Ok(Config {
        gateway: Some(GatewaySection {
            host: Some(bind_host(env, no_lan)?.to_owned()),
            port: bind_port(port),
            ..GatewaySection::default()
        }),
        ..Config::default()
    })
}

async fn probe(target: &Target, timeout: Duration) -> Result<Probe, Error> {
    let sent = target
        .endpoint
        .client
        .get(target.endpoint.url.clone())
        .timeout(timeout)
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) if error.is_connect() || error.is_timeout() => return Ok(Probe::Silent),
        Err(error) => return Err(error.into()),
    };
    let status = response.status();
    if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::SERVICE_UNAVAILABLE {
        return Ok(Probe::Foreign {
            status,
            source: Unrecognized::Status,
        });
    }
    let body = response.bytes().await?;
    Ok(match serde_json::from_slice::<NodeIdentity>(&body) {
        Ok(health) if health.name.trim().is_empty() || health.node.trim().is_empty() => {
            Probe::Foreign {
                status,
                source: Unrecognized::Anonymous,
            }
        }
        Ok(health) => Probe::Node(Box::new(health)),
        Err(source) => Probe::Foreign {
            status,
            source: source.into(),
        },
    })
}

async fn wait_until(target: &Target, deadline: Instant) -> Result<Probe, Error> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Probe::Silent);
        }
        match probe(target, remaining.min(PROBE_TIMEOUT)).await? {
            Probe::Silent => tokio::time::sleep(remaining.min(POLL_INTERVAL)).await,
            answered @ (Probe::Node(_) | Probe::Foreign { .. }) => return Ok(answered),
        }
    }
}

fn lock(run: &Path) -> Result<Option<File>, Error> {
    let mut dir = DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    dir.mode(0o700);
    dir.create(run)?;
    #[cfg(windows)]
    config::fs::set_private_dir(run)?;
    let lock_path = run.join(LOCK_FILE);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(&lock_path)?;
    #[cfg(windows)]
    config::fs::set_private_file(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn spawn(env: &Environment, request: Ensure, home: &Path, logs: &Path) -> Result<(), Error> {
    let executable = crate::service::executable()?;
    let mut dir = DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    dir.mode(0o700);
    dir.create(logs)?;
    #[cfg(windows)]
    config::fs::set_private_dir(logs)?;
    let log_path = logs.join(LOG_FILE);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let output = options.open(&log_path)?;
    #[cfg(windows)]
    config::fs::set_private_file(&log_path)?;
    spawn_detached(executable, env, request, home, output)
}

#[cfg(not(windows))]
fn spawn_detached(
    executable: std::path::PathBuf,
    env: &Environment,
    request: Ensure,
    home: &Path,
    output: File,
) -> Result<(), Error> {
    let mut command = tokio::process::Command::new(executable);
    command.arg("local");
    if let Some(port) = request.port {
        command.arg("--port").arg(port.to_string());
    }
    if request.no_lan {
        command.arg("--no-lan");
    }
    if request.no_cloud {
        command.arg("--no-cloud");
    }
    command
        .env_clear()
        .envs(env.iter())
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output);
    #[cfg(unix)]
    command.process_group(0);
    command.spawn()?;
    Ok(())
}

#[cfg(windows)]
fn spawn_detached(
    executable: std::path::PathBuf,
    env: &Environment,
    request: Ensure,
    home: &Path,
    output: File,
) -> Result<(), Error> {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut launch = win_custody::Launch::new(executable);
    launch.arg("local");
    if let Some(port) = request.port {
        launch.arg("--port").arg(port.to_string());
    }
    if request.no_lan {
        launch.arg("--no-lan");
    }
    if request.no_cloud {
        launch.arg("--no-cloud");
    }
    launch.env_clear();
    for (key, value) in env.iter() {
        launch.env(key, value);
    }
    launch
        .current_dir(home)
        .stdout(&output)
        .stderr(&output)
        .create_no_window(true)
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    let _child = launch.spawn()?;
    Ok(())
}
