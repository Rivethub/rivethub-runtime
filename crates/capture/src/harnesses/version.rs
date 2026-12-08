use std::fmt;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use thiserror::Error;

const ANSWER_WITHIN: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    pub(super) const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub(super) const fn major(self) -> u64 {
        self.major
    }

    pub(super) fn parse(output: &str) -> Result<Self, Unread> {
        let not_a_version = || Unread::NotAVersion(output.trim().to_owned());
        let word = output.split_whitespace().last().ok_or_else(not_a_version)?;
        let number = word.strip_prefix('v').unwrap_or(word);
        let parts = number
            .split('.')
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| not_a_version())?;
        match parts.as_slice() {
            [major, minor, patch] => Ok(Self::new(*major, *minor, *patch)),
            _ => Err(not_a_version()),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Error)]
pub(super) enum Unread {
    #[error("could not run it: {0}")]
    Run(#[from] std::io::Error),
    #[error("gave no answer within five seconds (stopping it: {stopped:?})")]
    Silent { stopped: std::io::Result<()> },
    #[error("exited with {0}")]
    Failed(ExitStatus),
    #[error("answered {0:?}, which is not a version")]
    NotAVersion(String),
}

pub(super) fn installed(binary: &Path) -> Result<Version, Unread> {
    Version::parse(&answer(Command::new(binary).arg("--version"))?)
}

pub(super) fn answer(command: &mut Command) -> Result<String, Unread> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("child stdout was not captured"))?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = stdout.read_to_end(&mut output).map(|_| output);
        drop(sender.send(result));
    });
    let deadline = Instant::now() + ANSWER_WITHIN;
    let Ok(output) = receiver.recv_timeout(ANSWER_WITHIN) else {
        let stopped = child.kill();
        drop(child.wait());
        return Err(Unread::Silent { stopped });
    };
    let output = output?;
    let (_hold, wait) = mpsc::channel::<()>();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let stopped = child.kill();
            drop(child.wait());
            return Err(Unread::Silent { stopped });
        };
        match wait.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(()) | Err(_) => {}
        }
    };
    if !status.success() {
        return Err(Unread::Failed(status));
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

pub(super) fn known(binary: &Path) -> Option<Version> {
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let version = installed(binary).ok();
    version
}
