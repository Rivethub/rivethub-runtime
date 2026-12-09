use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum CommandField {
    Line(String),
    Argv(Vec<String>),
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct McpServer {
    command: Option<CommandField>,
    #[serde(default)]
    args: Vec<String>,
    url: Option<String>,
}

impl McpServer {
    pub(super) fn from_command(command: &str, args: &[String]) -> Self {
        Self {
            command: Some(CommandField::Line(command.to_owned())),
            args: args.to_vec(),
            url: None,
        }
    }

    pub(super) fn invocation(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        match &self.command {
            Some(CommandField::Line(line)) => parts.push(line),
            Some(CommandField::Argv(argv)) => parts.extend(argv.iter().map(String::as_str)),
            None => {}
        }
        parts.extend(self.args.iter().map(String::as_str));
        parts.extend(self.url.as_deref());
        parts.join(" ")
    }

    pub(super) fn runs_rh_mcp(&self) -> bool {
        let mut argv: Vec<&str> = match &self.command {
            Some(CommandField::Line(line)) => vec![line.as_str()],
            Some(CommandField::Argv(argv)) => argv.iter().map(String::as_str).collect(),
            None => return false,
        };
        argv.extend(self.args.iter().map(String::as_str));
        match argv.as_slice() {
            [rh, "mcp", ..] => is_rh(rh),
            [bash, "-c", script] => is_named(bash, "bash") && wrapper_runs_rh_mcp(script),
            _ => false,
        }
    }
}

const SHELL_WORD: &str = r#"(?:'[^']*'|"(?:[^"\\]|\\.)*"|\\.|[^\s'";&|<>()`\\#])(?:'[^']*'|"(?:[^"\\]|\\.)*"|\\.|[^\s'";&|<>()`\\])*"#;

#[expect(clippy::expect_used)]
static WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^set -a; \. {SHELL_WORD}(?: >/dev/null 2>&1)?; set \+a; exec ({SHELL_WORD}) mcp$"
    ))
    .expect("the wrapper pattern compiles")
});

fn wrapper_runs_rh_mcp(script: &str) -> bool {
    WRAPPER
        .captures(script)
        .and_then(|captures| captures.get(1))
        .and_then(|rh| shlex::split(rh.as_str()))
        .is_some_and(|words| matches!(words.as_slice(), [rh] if is_rh(rh)))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct JsonServers {
    #[serde(default, rename = "mcpServers")]
    pub(super) standard: BTreeMap<String, McpServer>,
    #[serde(default)]
    pub(super) mcp: BTreeMap<String, McpServer>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct TomlServers {
    #[serde(default)]
    pub(super) mcp_servers: BTreeMap<String, McpServer>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct YamlServers {
    #[serde(default)]
    pub(super) mcp_servers: Option<BTreeMap<String, McpServer>>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HookFile {
    #[serde(default)]
    pub(super) hooks: BTreeMap<String, Vec<HookGroup>>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HookGroup {
    #[serde(default)]
    pub(super) hooks: Vec<HookCommand>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HookCommand {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
}

impl HookCommand {
    pub(super) fn capture_harness(&self) -> Option<String> {
        if self.args.is_empty() {
            return self.command.as_deref().and_then(capture_hook_harness);
        }
        let binary = self.command.as_deref()?;
        if !is_rh(binary) {
            return None;
        }
        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["capture", "hook", rest @ ..] => {
                let named = rest
                    .windows(2)
                    .find(|pair| matches!(pair, [flag, _] if *flag == "--harness"))
                    .and_then(|pair| pair.get(1).copied());
                Some(named.unwrap_or("claude-code").to_owned())
            }
            _ => None,
        }
    }

    pub(super) fn is_standalone_capture(&self, harness: &str) -> bool {
        if self.args.is_empty() {
            return self
                .command
                .as_deref()
                .and_then(standalone_shell_capture_harness)
                == Some(harness);
        }
        let Some(binary) = self.command.as_deref() else {
            return false;
        };
        if !is_rh(binary) {
            return false;
        }
        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        matches!(args.as_slice(), ["capture", "hook"] if harness == "claude-code")
            || matches!(args.as_slice(), ["capture", "hook", "--harness", named] if *named == harness)
    }
}

fn command_segments(line: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut current_seg = Vec::new();
    let mut current_word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some('"') if ch == '\\' && (!cfg!(windows) || chars.peek() == Some(&'"')) => {
                if let Some(next) = chars.next() {
                    current_word.push(next);
                }
            }
            Some(_) => current_word.push(ch),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_word = true;
                }
                '\\' if !cfg!(windows) => {
                    if let Some(next) = chars.next() {
                        current_word.push(next);
                        in_word = true;
                    }
                }
                '#' if !in_word => break,
                c if c.is_whitespace() => {
                    if in_word {
                        current_seg.push(std::mem::take(&mut current_word));
                        in_word = false;
                    }
                }
                ';' | '&' | '|' | '(' | ')' => {
                    if in_word {
                        current_seg.push(std::mem::take(&mut current_word));
                        in_word = false;
                    }
                    if !current_seg.is_empty() {
                        segments.push(std::mem::take(&mut current_seg));
                    }
                }
                _ => {
                    current_word.push(ch);
                    in_word = true;
                }
            },
        }
    }
    if in_word {
        current_seg.push(current_word);
    }
    if !current_seg.is_empty() {
        segments.push(current_seg);
    }
    segments
}

fn is_named(word: &str, binary: &str) -> bool {
    let Some(name) = Path::new(word).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    #[cfg(windows)]
    {
        let lower = name.to_ascii_lowercase();
        let target = binary.to_ascii_lowercase();
        lower == target || lower.strip_suffix(".exe") == Some(target.as_str())
    }
    #[cfg(not(windows))]
    {
        name == binary
    }
}

fn is_rh(word: &str) -> bool {
    is_named(word, "rh")
}

pub(super) fn capture_hook_harness(text: &str) -> Option<String> {
    for line in text.lines() {
        for segment in command_segments(line) {
            let mut words = segment.as_slice();
            while let Some((first, rest)) = words.split_first() {
                if is_shell_assignment(first) || first == "exec" {
                    words = rest;
                } else {
                    break;
                }
            }
            if let [binary, capture, hook, rest @ ..] = words
                && is_rh(binary)
                && capture == "capture"
                && hook == "hook"
            {
                let named = rest
                    .windows(2)
                    .find(|pair| matches!(pair, [flag, _] if flag == "--harness"))
                    .and_then(|pair| pair.get(1).cloned());
                return Some(named.unwrap_or_else(|| "claude-code".to_owned()));
            }
        }
    }
    None
}

fn has_shell_operator(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '`' | '$' | '%' | '\'' | '"'
        )
    })
}

fn is_shell_assignment(word: &str) -> bool {
    let Some((lhs, _)) = word.split_once('=') else {
        return false;
    };
    let lhs = lhs.strip_suffix('+').unwrap_or(lhs);
    let name = lhs.split_once('[').map_or(
        lhs,
        |(name, rest)| if rest.ends_with(']') { name } else { lhs },
    );
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn standalone_shell_capture_harness(command: &str) -> Option<&str> {
    let trimmed = command.trim();
    if trimmed.contains(['\n', '\r']) {
        return None;
    }
    let (exe, after) = if let Some(rest) = trimmed.strip_prefix('"') {
        let (exe, after) = rest.split_once('"')?;
        if !after.starts_with(char::is_whitespace) || exe.contains(['$', '`', '%']) {
            return None;
        }
        (exe, after)
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        let (exe, after) = rest.split_once('\'')?;
        if !after.starts_with(char::is_whitespace) || exe.contains(['$', '`', '%']) {
            return None;
        }
        (exe, after)
    } else {
        let (exe, after) = trimmed.split_once(char::is_whitespace)?;
        if exe.starts_with(['#', '~'])
            || is_shell_assignment(exe)
            || has_shell_operator(exe)
            || exe.contains(['*', '?', '[', '{'])
        {
            return None;
        }
        (exe, after)
    };
    if !is_rh(exe) || has_shell_operator(after) {
        return None;
    }
    let tail: Vec<&str> = after.split_whitespace().collect();
    match tail.as_slice() {
        ["capture", "hook"] => Some("claude-code"),
        ["capture", "hook", "--harness", named] if !named.starts_with('#') => Some(named),
        _ => None,
    }
}

impl HookGroup {
    pub(super) fn runs_capture(&self, harness: &str) -> bool {
        self.hooks
            .iter()
            .any(|hook| hook.capture_harness().as_deref() == Some(harness))
    }

    pub(super) fn is_rh_capture(&self, harness: &str) -> bool {
        !self.hooks.is_empty()
            && self
                .hooks
                .iter()
                .all(|hook| hook.is_standalone_capture(harness))
    }

    #[cfg(windows)]
    pub(super) fn is_legacy_shell_capture(&self, harness: &str) -> bool {
        matches!(
            self.hooks.as_slice(),
            [hook] if hook.args.is_empty() && hook.is_standalone_capture(harness)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_generated_wrappers_count_as_running_rh_mcp() {
        let server = |script: &str| McpServer {
            command: Some(CommandField::Line("bash".to_owned())),
            args: vec!["-c".to_owned(), script.to_owned()],
            url: None,
        };
        assert!(
            server("set -a; . \"$HOME/.rivethub/.env\"; set +a; exec \"$HOME/.local/bin/rh\" mcp")
                .runs_rh_mcp()
        );
        assert!(
            server("set -a; . /h/.env >/dev/null 2>&1; set +a; exec '/h/it'\"'\"'s/rh' mcp")
                .runs_rh_mcp()
        );
        assert!(
            !server("set -a; echo \"set\" \"+a;\" \"exec\" \"/usr/bin/rh\" \"mcp\"").runs_rh_mcp()
        );
        assert!(!server("set -a; . /h/.env; set +a; exec /usr/bin/other mcp").runs_rh_mcp());
        assert!(!server("set -a; . #; set +a; exec /usr/bin/rh mcp").runs_rh_mcp());
        assert!(!server("set -a; . /h/.env; set +a; exec #/usr/bin/rh mcp").runs_rh_mcp());
    }

    #[test]
    fn the_hook_harness_defaults_to_claude_code() {
        assert_eq!(
            capture_hook_harness("/home/u/.local/bin/rh capture hook").as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            capture_hook_harness("/x/rh capture hook --harness codex").as_deref(),
            Some("codex")
        );
        assert_eq!(capture_hook_harness("other capture hook"), None);
        assert_eq!(capture_hook_harness("#/c/Tools/rh capture hook"), None);
        assert_eq!(
            capture_hook_harness("# user hook\necho /c/Tools/rh capture hook"),
            None
        );
        assert_eq!(capture_hook_harness("true # /x/rh capture hook"), None);
        assert_eq!(
            capture_hook_harness("# note\n/c/Tools/rh capture hook").as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            capture_hook_harness("echo ok && /c/Tools/rh capture hook").as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            capture_hook_harness("/x/Tools#1/rh capture hook").as_deref(),
            Some("claude-code")
        );
    }

    #[test]
    fn standalone_legacy_shell_capture_rejects_user_wrapped_commands() {
        assert_eq!(
            standalone_shell_capture_harness("/home/u/.local/bin/rh capture hook"),
            Some("claude-code")
        );
        assert_eq!(
            standalone_shell_capture_harness("/x/Tools#1/rh capture hook"),
            Some("claude-code")
        );
        assert_eq!(
            standalone_shell_capture_harness("/x/Tools=1/rh capture hook"),
            Some("claude-code")
        );
        assert_eq!(
            standalone_shell_capture_harness("\"/home/u/with space/rh\" capture hook"),
            Some("claude-code")
        );
        assert_eq!(
            standalone_shell_capture_harness("'/home/u/with (paren)/rh' capture hook"),
            Some("claude-code")
        );
        assert_eq!(
            standalone_shell_capture_harness("/x/rh capture hook --harness codex"),
            Some("codex")
        );
        assert_eq!(
            standalone_shell_capture_harness("/x/rh capture hook && notify"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("FOO=1 /x/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("FOO=/x/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("FOO+=/x/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("/c/Tools[01]/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("/c/Tools{,-custom}/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("/x/rh capture hook --extra"),
            None
        );
        assert_eq!(standalone_shell_capture_harness("\"/x/rh\"&&notify"), None);
        assert_eq!(
            standalone_shell_capture_harness(
                "\"$(git rev-parse --show-toplevel)/tools/rh\" capture hook"
            ),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("#/c/Tools/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("~/bin/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("%LOCALAPPDATA%/rh capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("\"%LOCALAPPDATA%/rh\" capture hook"),
            None
        );
        assert_eq!(
            standalone_shell_capture_harness("/x/rh\ncapture hook"),
            None
        );
    }
}
