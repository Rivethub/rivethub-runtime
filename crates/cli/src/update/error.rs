use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("cannot read this node's hostname: {0}")]
    Hostname(std::io::Error),
    #[error("this node's hostname is not Unicode")]
    HostnameEncoding,
    #[error("{0}; rh update stopped before migrating anything")]
    ServingLogin(String),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    #[error("update requires Linux x86_64 or aarch64, macOS, or Windows x86_64")]
    Platform,
    #[error("invalid release version: {0}")]
    Version(String),
    #[error("the release metadata GitHub answered is not a release")]
    Release,
    #[error("no published release is tagged {0}")]
    NotPublished(String),
    #[error("no published release found")]
    NoRelease,
    #[error("release {0} is a draft, not a published release")]
    Draft(String),
    #[error("the latest release {0} is a prerelease; use --channel beta or --version {0}")]
    Prerelease(String),
    #[error("asked for release {asked} but GitHub answered {answered}")]
    Mismatch { asked: String, answered: String },
    #[error("release {tag} does not have exactly one asset named {name}")]
    Asset { tag: String, name: String },
    #[error("cannot read the service unit {}: {source}", path.display())]
    Unit {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot restart the local node: {action}: {source}")]
    Local {
        action: String,
        #[source]
        source: Box<crate::Error>,
    },
    #[error(
        "the local node (PID {pid}) did not stop within {seconds}s of SIGTERM; the new binary is installed, run `rh stop` and `rh local --ensure`"
    )]
    Stopping { pid: u32, seconds: u64 },
    #[error("release archive must contain exactly one regular file named {0}")]
    Archive(&'static str),
    #[error("release download failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("release asset is too large")]
    AssetSize,
    #[error("Start the node once to adopt its legacy state before installing the web app.")]
    WebLegacyState,
    #[error("the web release manifest does not match the expected schema or release")]
    WebManifest,
    #[error("the web archive has an unsafe or reserved entry at {}", .0.display())]
    WebArchivePath(PathBuf),
    #[error("web release {0} differs from the active copy of that version")]
    WebChanged(semver::Version),
    #[error(
        "web {0} is incompatible with rh {1} on the {2} channel and no replacement was published"
    )]
    WebCompatibility(semver::Version, semver::Version, super::Channel),
    #[error("--from needs --sha256 with the archive's SHA-256 as 64 hex characters")]
    WebPin,
    #[error("web {} needs rh {} or newer and this is rh {}", .0.web, .0.needs, .0.runtime)]
    WebNeedsRuntime(Box<NeedsRuntime>),
    #[error(
        "an explicit static_dir is configured, so an installed web app would not be served; unset it to install with --from"
    )]
    WebExplicit,
    #[error("release checksum manifest is invalid")]
    Manifest,
    #[error("SHA-256 verification failed for {0}")]
    Checksum(String),
    #[error("{0}")]
    Signature(String),
    #[error("update path is outside its root or is not a regular file: {}", .0.display())]
    Path(PathBuf),
    #[error("another update is in progress")]
    Busy,
    #[error("source updates require RIVETHUB_INSTALL_ROOT pointing to a checkout")]
    Source,
    #[error("source checkout must be clean and on branch {0}")]
    Branch(&'static str),
    #[error("source checkout does not match the requested version")]
    Revision,
    #[error("update I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "update replacement failed ({install}) and restoring previous binaries also failed ({rollback}); recover manually from {backups}"
    )]
    Rollback {
        install: std::io::Error,
        rollback: String,
        backups: String,
    },
    #[error("update task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("update command failed: {0}")]
    Command(#[from] crate::service::ServiceError),
    #[error("update cancelled")]
    Cancelled,
    #[error(transparent)]
    Account(#[from] gateway::account::AccountError),
    #[error("rivethub.cloud installs its latest release; pass --source github to install a tag")]
    CloudVersion,
    #[error("rivethub.cloud has no {0} release for this platform")]
    NoCloudRelease(wire::gateway::account::ReleaseChannel),
    #[error(
        "this install is not signed in to rivethub.cloud, so it cannot take updates from there. Sign in from the app (Settings > Account), or run rh update without --source to take the release from GitHub, which needs no account"
    )]
    NotSignedIn,
}

#[derive(Debug)]
pub struct NeedsRuntime {
    pub web: semver::Version,
    pub needs: semver::Version,
    pub runtime: semver::Version,
}
