use std::path::PathBuf;

use config::{Config, Environment};

fn workspace(env: &Environment, value: &str) -> Result<Option<PathBuf>, config::ConfigError> {
    let text = format!(
        "runtime:\n  workspace: {value}\n  default_agent: main\nagents:\n  main:\n    provider: p\nproviders:\n  p:\n    model: m\n"
    );
    Ok(Config::from_str(env, &text)?
        .config
        .runtime
        .and_then(|runtime| runtime.workspace))
}

#[cfg(unix)]
const TEST_HOME: &str = "/home/user";
#[cfg(not(unix))]
const TEST_HOME: &str = r"C:\Users\user";

fn home() -> Environment {
    Environment::from_vars([("HOME", TEST_HOME)])
}

#[test]
fn a_tilde_workspace_resolves_against_home() -> Result<(), config::ConfigError> {
    assert_eq!(
        workspace(&home(), "~/.rivetos/workspace")?,
        Some(PathBuf::from(TEST_HOME).join(".rivetos").join("workspace"))
    );
    Ok(())
}

#[test]
fn a_bare_tilde_workspace_is_home() -> Result<(), config::ConfigError> {
    assert_eq!(workspace(&home(), "\"~\"")?, Some(PathBuf::from(TEST_HOME)));
    Ok(())
}

#[test]
fn an_absolute_workspace_is_unchanged() -> Result<(), config::ConfigError> {
    assert_eq!(
        workspace(&home(), "/srv/work")?,
        Some(PathBuf::from("/srv/work"))
    );
    Ok(())
}

#[test]
fn another_users_tilde_is_not_expanded() -> Result<(), config::ConfigError> {
    assert_eq!(
        workspace(&home(), "~other/work")?,
        Some(PathBuf::from("~other/work"))
    );
    Ok(())
}

#[test]
fn without_home_a_tilde_workspace_is_refused() {
    assert!(matches!(
        workspace(&Environment::default(), "~/work"),
        Err(config::ConfigError::Home)
    ));
}
