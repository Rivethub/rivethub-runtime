use std::path::Path;
use std::path::PathBuf;

use config::Environment;
use config::Paths;

use super::registry::Base;
use super::registry::Location;
use crate::listing::StoreRoots;
use crate::listing::claude_config_file;
use crate::listing::store_roots;

#[derive(Debug, Clone)]
pub struct Locator {
    home: Option<PathBuf>,
    xdg_config: Option<PathBuf>,
    claude_json_dir: Option<PathBuf>,
    antigravity_config: Option<PathBuf>,
    roots: StoreRoots,
    path_dirs: Vec<PathBuf>,
    #[cfg(windows)]
    pathext: Vec<String>,
    opencode_plugin: Option<PathBuf>,
    env_file: Result<PathBuf, String>,
}

impl Locator {
    #[must_use]
    pub fn new(env: &Environment) -> Self {
        let home = env
            .home()
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        let xdg_config = env
            .text("XDG_CONFIG_HOME")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".config")));
        let claude_json_dir =
            claude_config_file(env).and_then(|file| file.parent().map(Path::to_path_buf));
        let antigravity_config = env
            .text("ANTIGRAVITY_CONFIG_DIR")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".gemini/config")));
        let path_dirs = env
            .get("PATH")
            .map(|paths| std::env::split_paths(paths).collect())
            .unwrap_or_default();
        #[cfg(windows)]
        let pathext = windows_pathext(env);
        Self {
            home,
            xdg_config,
            claude_json_dir,
            antigravity_config,
            roots: store_roots(env),
            env_file: Paths::new(env)
                .map(|paths| paths.env_file())
                .map_err(|error| error.to_string()),
            path_dirs,
            #[cfg(windows)]
            pathext,
            opencode_plugin: env
                .text("RIVETHUB_OPENCODE_PLUGIN")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        }
    }

    #[must_use]
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    pub fn env_file(&self) -> Result<&Path, &str> {
        self.env_file.as_deref().map_err(String::as_str)
    }

    #[must_use]
    pub fn opencode_plugin(&self) -> Option<&Path> {
        self.opencode_plugin.as_deref()
    }

    fn bases(&self, base: Base) -> Vec<PathBuf> {
        let single = |path: Option<&PathBuf>| path.cloned().into_iter().collect();
        match base {
            Base::Home => single(self.home.as_ref()),
            Base::XdgConfig => single(self.xdg_config.as_ref()),
            Base::OpencodeConfig => self
                .xdg_config
                .iter()
                .map(|config| config.join("opencode"))
                .collect(),
            Base::ClaudeDir => single(self.roots.claude.as_ref()),
            Base::ClaudeJsonDir => single(self.claude_json_dir.as_ref()),
            Base::Grok => single(self.roots.grok.as_ref()),
            Base::Hermes => single(self.roots.hermes.as_ref()),
            Base::Kimi => single(self.roots.kimi.as_ref()),
            Base::Codex => single(self.roots.codex.as_ref()),
            Base::OpencodeData => single(self.roots.opencode.as_ref()),
            Base::Omp => single(self.roots.omp.as_ref()),
            Base::Cursor => single(self.roots.cursor.as_ref()),
            Base::Dsh => single(self.roots.dsh.as_ref()),
            Base::Cowork => self.roots.cowork.clone(),
            Base::AntigravityConfig => single(self.antigravity_config.as_ref()),
            Base::AntigravityData => self.roots.antigravity.clone(),
        }
    }

    #[must_use]
    pub fn candidates(&self, location: Location) -> Vec<PathBuf> {
        self.bases(location.base)
            .into_iter()
            .map(|base| {
                if location.relative.is_empty() {
                    base
                } else {
                    base.join(location.relative)
                }
            })
            .collect()
    }

    #[must_use]
    pub fn existing(&self, location: Location) -> Option<PathBuf> {
        self.candidates(location)
            .into_iter()
            .find(|path| path.exists())
    }

    #[must_use]
    pub fn target(&self, location: Location) -> Option<PathBuf> {
        let candidates = self.candidates(location);
        candidates
            .iter()
            .find(|path| path.exists())
            .or_else(|| candidates.first())
            .cloned()
    }

    #[must_use]
    pub fn which(&self, binary: &str) -> Option<PathBuf> {
        #[cfg(windows)]
        let has_extension = Path::new(binary).extension().is_some();
        for dir in &self.path_dirs {
            let candidate = dir.join(binary);
            if candidate.is_file() {
                return Some(candidate);
            }
            #[cfg(windows)]
            if !has_extension {
                for extension in &self.pathext {
                    let mut with_ext = candidate.as_os_str().to_os_string();
                    with_ext.push(extension);
                    let path = PathBuf::from(with_ext);
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
        None
    }
}

#[cfg(windows)]
fn windows_pathext(env: &Environment) -> Vec<String> {
    let raw = env.text("PATHEXT").unwrap_or(".COM;.EXE;.BAT;.CMD");
    let list: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_owned()
            } else {
                format!(".{ext}")
            }
        })
        .collect();
    if list.is_empty() {
        vec![
            ".COM".to_owned(),
            ".EXE".to_owned(),
            ".BAT".to_owned(),
            ".CMD".to_owned(),
        ]
    } else {
        list
    }
}
