mod antigravity_hooks;
mod codex_trust;
mod dsh;
mod dsh_plugin;
mod entries;
mod install;
mod json_edit;
mod locate;
mod opencode_plugin;
mod opencode_version;
mod plan;
mod recall;
mod registry;
mod service;
mod toml_text;
mod version;
mod yaml_text;

pub use locate::Locator;
pub use registry::HarnessSpec;
pub use registry::REGISTRY;
pub use registry::spec;
pub use service::HarnessSetupService;
pub use service::SetupChange;

pub(super) fn powershell_quote(value: &str) -> Result<String, String> {
    if value.contains(['\0', '\n', '\r']) {
        return Err("argument contains an unsupported control character".to_owned());
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(ch);
        }
        out.push(ch);
    }
    out.push('\'');
    Ok(out)
}

#[cfg(not(windows))]
pub(super) fn shell_quote(value: &str) -> Result<String, String> {
    shlex::try_quote(value)
        .map(std::borrow::Cow::into_owned)
        .map_err(|error| error.to_string())
}

#[cfg(windows)]
pub(super) fn shell_quote(value: &str) -> Result<String, String> {
    if value.contains('\0') {
        return Err("argument contains a NUL byte".to_owned());
    }
    let normalized = value.replace('\\', "/");
    if !normalized.is_empty()
        && !normalized.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\'' | '&' | '|' | '<' | '>' | '^' | '%' | '(' | ')' | '[' | '{'
                )
        })
    {
        return Ok(normalized);
    }
    let mut out = String::with_capacity(normalized.len() + 2);
    out.push('"');
    for ch in normalized.chars() {
        if ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}
