use std::path::{Path, PathBuf};
use std::time::Duration;

use wire::gateway::{CloudPolicy, HubPolicy};

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(transparent)]
    Config(#[from] config::ConfigError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub hostname: String,
    pub node: String,
    pub allowed_origins: Vec<String>,
    pub allowed_hosts: Vec<String>,
    pub static_dir: Option<PathBuf>,
    pub root_redirect: Option<String>,
    pub state_dir: PathBuf,
    pub private_ca: Option<PathBuf>,
    pub request_deadline: Duration,
    pub policy: Option<HubPolicy>,
}

pub const REQUEST_DEADLINE: Duration = Duration::from_secs(30);

pub fn state_dir(env: &config::Environment) -> Result<PathBuf, config::ConfigError> {
    Ok(canonical_dir(
        match configured_path(env, "RIVETHUB_STATE_DIR", "RIVETOS_DEN_STATE_DIR") {
            Some(path) => path,
            None => config::Paths::new(env)?.state_dir(),
        },
    ))
}

#[must_use]
pub fn managed_web_link(state_dir: &Path) -> PathBuf {
    state_dir.join("web").join("current")
}

fn validate_managed_web_version(raw: &str) -> std::io::Result<String> {
    if raw.is_empty() || raw.contains(['/', '\\', '\0']) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed web version must be a single path segment",
        ));
    }
    let mut components = Path::new(raw).components();
    match components.next() {
        Some(std::path::Component::Normal(part))
            if components.next().is_none() && part == std::ffi::OsStr::new(raw) =>
        {
            Ok(raw.to_owned())
        }
        Some(_) | None => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed web version must be a single path segment",
        )),
    }
}

#[cfg(unix)]
pub fn read_managed_web_version(state_dir: &Path) -> std::io::Result<Option<String>> {
    let target = match std::fs::read_link(managed_web_link(state_dir)) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let text = target.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed web version is not valid UTF-8",
        )
    })?;
    validate_managed_web_version(text).map(Some)
}

#[cfg(not(unix))]
pub fn read_managed_web_version(state_dir: &Path) -> std::io::Result<Option<String>> {
    let text = match std::fs::read_to_string(managed_web_link(state_dir)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    validate_managed_web_version(text.trim()).map(Some)
}

#[cfg(unix)]
pub fn write_managed_web_version(state_dir: &Path, version: &str) -> std::io::Result<()> {
    let version = validate_managed_web_version(version)?;
    let link = managed_web_link(state_dir);
    let Some(web_dir) = link.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "managed web link has no parent directory",
        ));
    };
    std::fs::create_dir_all(web_dir)?;
    let temp = web_dir.join(format!(".current.{}.tmp", uuid::Uuid::new_v4().simple()));
    std::os::unix::fs::symlink(&version, &temp)?;
    if let Err(error) = std::fs::rename(&temp, &link) {
        drop(std::fs::remove_file(&temp));
        return Err(error);
    }
    config::fs::sync_dir(web_dir)
}

#[cfg(not(unix))]
pub fn write_managed_web_version(state_dir: &Path, version: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    let version = validate_managed_web_version(version)?;
    let link = managed_web_link(state_dir);
    let Some(web_dir) = link.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "managed web link has no parent directory",
        ));
    };
    std::fs::create_dir_all(web_dir)?;
    let temp = web_dir.join(format!(".current.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = file
        .write_all(version.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        drop(std::fs::remove_file(&temp));
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, &link) {
        drop(std::fs::remove_file(&temp));
        return Err(error);
    }
    config::fs::sync_dir(web_dir)
}

#[cfg(unix)]
pub fn resolve_managed_web_root(state_dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let root = match std::fs::canonicalize(managed_web_link(state_dir)) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    managed_root_if_indexed(root)
}

#[cfg(not(unix))]
pub fn resolve_managed_web_root(state_dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let Some(version) = read_managed_web_version(state_dir)? else {
        return Ok(None);
    };
    let candidate = state_dir.join("web").join(version);
    let root = match config::fs::canonical_path(&candidate) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    managed_root_if_indexed(root)
}

fn managed_root_if_indexed(root: PathBuf) -> std::io::Result<Option<PathBuf>> {
    match std::fs::metadata(root.join("index.html")) {
        Ok(metadata) => Ok(metadata.is_file().then_some(root)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn explicit_static_dir(config: &config::Config, env: &config::Environment) -> Option<PathBuf> {
    configured_path(env, "RIVETHUB_STATIC_DIR", "RIVETOS_DEN_STATIC_DIR").or_else(|| {
        config
            .gateway
            .as_ref()
            .and_then(|gateway| gateway.static_dir.clone())
    })
}

impl Settings {
    pub fn from_config_in(
        config: &config::Config,
        env: &config::Environment,
        hostname: String,
        node: String,
    ) -> Result<Self, SettingsError> {
        let section = config.gateway.clone().unwrap_or_default();
        let state_dir = state_dir(env)?;
        let shared_dir = canonical_dir(config::shared_dir(env));
        let private_ca = crate::tls_resolve::private_ca(Some(&section), env, &shared_dir);
        Ok(Self {
            hostname,
            node,
            allowed_origins: section.allowed_origins,
            allowed_hosts: section.allowed_hosts,
            static_dir: explicit_static_dir(config, env),
            root_redirect: match configured_text(
                env,
                "RIVETHUB_ROOT_REDIRECT",
                "RIVETOS_DEN_ROOT_REDIRECT",
            ) {
                Some(target) => Some(target),
                None => section.root_redirect,
            },
            state_dir,
            private_ca,
            request_deadline: section
                .request_deadline_secs
                .map_or(REQUEST_DEADLINE, |secs| Duration::from_secs(secs.get())),
            policy: hub_policy(config),
        })
    }
}

fn hub_policy(config: &config::Config) -> Option<HubPolicy> {
    let share_servers = config.share_allowed_servers().to_vec();
    let cloud = if config.cloud_disabled() {
        CloudPolicy::Disabled
    } else {
        CloudPolicy::Enabled
    };
    (cloud == CloudPolicy::Disabled || !share_servers.is_empty()).then_some(HubPolicy {
        cloud,
        share_servers,
    })
}

fn canonical_dir(path: PathBuf) -> PathBuf {
    let mut missing = Vec::new();
    let mut cursor = path.clone();
    loop {
        match config::fs::canonical_path(&cursor) {
            Ok(mut found) => {
                for name in missing.into_iter().rev() {
                    found.push(name);
                }
                return found;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name().map(std::ffi::OsStr::to_os_string) else {
                    return path;
                };
                missing.push(name);
                if !cursor.pop() {
                    return path;
                }
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "agent path could not be canonicalized"
                );
                return path;
            }
        }
    }
}

fn configured_text(env: &config::Environment, current: &str, legacy: &str) -> Option<String> {
    if let Some(notice) = env.legacy_notice(current, legacy) {
        tracing::warn!("{notice}");
    }
    let text = match env.text(current) {
        Some(value) => Some(value),
        None => env.text(legacy),
    };
    text.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn configured_path(env: &config::Environment, current: &str, legacy: &str) -> Option<PathBuf> {
    configured_text(env, current, legacy).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::{
        managed_web_link, read_managed_web_version, resolve_managed_web_root,
        write_managed_web_version,
    };

    #[test]
    fn managed_web_version_roundtrips_and_validates_segments() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(read_managed_web_version(dir.path())?, None);
        assert_eq!(resolve_managed_web_root(dir.path())?, None);
        assert_eq!(
            managed_web_link(dir.path()),
            dir.path().join("web").join("current")
        );

        for invalid in ["", ".", "..", "1.0/extra", "1.0\\extra", "/etc/passwd"] {
            let error = write_managed_web_version(dir.path(), invalid)
                .expect_err("invalid managed web version");
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{invalid}");
        }

        write_managed_web_version(dir.path(), "1.0.0")?;
        assert_eq!(
            read_managed_web_version(dir.path())?,
            Some("1.0.0".to_owned())
        );
        assert_eq!(resolve_managed_web_root(dir.path())?, None);

        let first = dir.path().join("web").join("1.0.0");
        std::fs::create_dir_all(&first)?;
        assert_eq!(resolve_managed_web_root(dir.path())?, None);
        std::fs::write(first.join("index.html"), b"v1")?;
        let first_canonical = config::fs::canonical_path(&first)?;
        assert_eq!(resolve_managed_web_root(dir.path())?, Some(first_canonical));

        let second = dir.path().join("web").join("2.0.0");
        std::fs::create_dir_all(&second)?;
        std::fs::write(second.join("index.html"), b"v2")?;
        write_managed_web_version(dir.path(), "2.0.0")?;
        assert_eq!(
            read_managed_web_version(dir.path())?,
            Some("2.0.0".to_owned())
        );
        let second_canonical = config::fs::canonical_path(&second)?;
        assert_eq!(
            resolve_managed_web_root(dir.path())?,
            Some(second_canonical)
        );
        Ok(())
    }
}
