use std::io;
use std::path::{Path, PathBuf};

use semver::Version;

use super::installed;
use crate::update::UpdateError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    pub path: PathBuf,
    pub build: Option<Build>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub version: Version,
    pub min_rh_version: Version,
}

pub fn active(state: &Path) -> Result<Option<Active>, UpdateError> {
    let Some(resolved) = gateway::resolve_managed_web_root(state)? else {
        return Ok(None);
    };
    let build = match installed(&resolved) {
        Ok(manifest) => Some(Build {
            version: manifest.version,
            min_rh_version: manifest.min_rh_version,
        }),
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    let path = gateway::managed_web_link(state);
    #[cfg(not(unix))]
    let path = resolved;
    Ok(Some(Active { path, build }))
}
