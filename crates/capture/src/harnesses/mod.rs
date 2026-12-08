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
    if !value.is_empty()
        && !value.chars().any(|ch| {
            ch.is_whitespace() || matches!(ch, '"' | '&' | '|' | '<' | '>' | '^' | '%' | '(' | ')')
        })
    {
        return Ok(value.to_owned());
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..backslashes * 2 {
                out.push('\\');
            }
            backslashes = 0;
            out.push('\\');
            out.push('"');
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}
