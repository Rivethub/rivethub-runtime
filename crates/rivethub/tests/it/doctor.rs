#![cfg(test)]

use std::time::Duration;

use cli::doctor::{Check, CheckName, CheckStatus, DoctorReport};
use cli::{Cli, Dispatch, Exit, Report};
use config::Environment;
use sqlx::ConnectOptions;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn setup(extra: &str) -> (TempDir, Environment) {
    let home = tempfile::tempdir().expect("home");
    std::fs::create_dir(home.path().join(".rivethub")).expect("state");
    let text = format!(
        "runtime:\n  workspace: /home/user/work\n  default_agent: main\nagents:\n  main:\n    provider: p\nproviders:\n  p:\n    type: openai-compatible\n    base_url: http://127.0.0.1:1/v1\n    model: m\n{extra}"
    );
    std::fs::write(home.path().join(".rivethub/config.yaml"), text).expect("configuration");
    let env = Environment::from_vars([("HOME".as_ref(), home.path().as_os_str())]);
    (home, env)
}

async fn output(env: &Environment) -> Report {
    let command = Cli::parse_args(["rh", "doctor", "--json"].map(Into::into)).expect("doctor args");
    let shutdown = CancellationToken::new();
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        cli::dispatch(command, env, &shutdown),
    )
    .await
    .expect("doctor deadline");
    let Dispatch::Complete(report) = output else {
        panic!("unexpected service start")
    };
    report
}

async fn doctor(env: &Environment) -> (Exit, DoctorReport) {
    let output = output(env).await;
    let report: DoctorReport = serde_json::from_str(&output.stdout).expect("typed doctor report");
    assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        report.summary.pass + report.summary.warn + report.summary.fail,
        report.checks.len()
    );
    (output.exit, report)
}

fn memory(report: &DoctorReport) -> &Check {
    report
        .checks
        .iter()
        .find(|check| check.name == CheckName::Memory)
        .expect("memory check")
}

#[tokio::test]
async fn sqlite_doctor_checks_current_and_behind_without_migrating() {
    let db = tempfile::tempdir().expect("database directory");
    let path = db.path().join("memory.sqlite");
    let (_home, env) = setup(&format!(
        "memory:\n  backend: sqlite\n  sqlite:\n    path: {}\n",
        path.display()
    ));
    let required = memory_sqlite::SCHEMA_VERSION;
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Failure);
    assert_eq!(memory(&report).status, CheckStatus::Fail);
    assert!(
        memory(&report).message.contains("Schema 0 is not current"),
        "{report:?}"
    );
    assert_eq!(
        memory(&report).message,
        format!(
            "Schema 0 is not current; required {required}, pending {required}. Run rivethub-migrate explicitly."
        )
    );
    assert!(!path.exists(), "doctor must not create missing stores");
    migrate::sqlite(&path).expect("test schema");
    let before = std::fs::read(&path).expect("before");
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Ok, "{report:?}");
    assert_eq!(memory(&report).status, CheckStatus::Pass);
    assert_eq!(
        memory(&report).message,
        format!("Schema {required} is current.")
    );
    assert!(
        report
            .checks
            .iter()
            .all(|check| check.name != CheckName::Models),
        "{report:?}"
    );
    assert_eq!(std::fs::read(&path).expect("after"), before);
    let connection = rusqlite::Connection::open(&path).expect("fixture database");
    connection
        .pragma_update(None, "user_version", 6)
        .expect("fixture version");
    drop(connection);
    let before = std::fs::read(&path).expect("before old schema");
    let pending = required - 6;
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Failure);
    assert_eq!(memory(&report).status, CheckStatus::Fail);
    assert_eq!(
        memory(&report).message,
        format!(
            "Schema 6 is not current; required {required}, pending {pending}. Run rivethub-migrate explicitly."
        )
    );
    assert_eq!(std::fs::read(&path).expect("after old schema"), before);
}

#[tokio::test]
async fn postgres_doctor_checks_current_and_behind_without_migrating() {
    let db = crate::pgdb::TestDb::bare().await.expect("test database");
    let pool = db.pool();
    let url = pool.connect_options().to_url_lossy().to_string();
    let (home, _) = setup(
        "memory:\n  backend: postgres\n  postgres:\n    connection_string: ${RIVETHUB_PG_URL}\n",
    );
    let env = Environment::from_vars([
        (
            "HOME".to_owned(),
            home.path().to_str().expect("home").to_owned(),
        ),
        (config::POSTGRES_URL_VARIABLE.to_owned(), url),
    ]);
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Failure);
    assert_eq!(memory(&report).status, CheckStatus::Fail);
    assert!(
        memory(&report).message.contains("Schema 0 is not current"),
        "{report:?}"
    );
    assert_eq!(
        migrate::postgres_status_pool(&pool)
            .await
            .expect("schema status")
            .current,
        0
    );
    migrate::postgres_pool(&pool).await.expect("test schema");
    let before = migrate::postgres_status_pool(&pool).await.expect("before");
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Failure, "the superuser login served");
    assert!(
        memory(&report)
            .message
            .contains("serve memory with a login"),
        "{report:?}"
    );
    let env = Environment::from_vars([
        (
            "HOME".to_owned(),
            home.path().to_str().expect("home").to_owned(),
        ),
        (
            config::POSTGRES_URL_VARIABLE.to_owned(),
            db.served_url().await.expect("serving login"),
        ),
    ]);
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Ok, "{report:?}");
    assert_eq!(memory(&report).status, CheckStatus::Pass);
    assert_eq!(
        migrate::postgres_status_pool(&pool).await.expect("after"),
        before
    );
}

#[tokio::test]
async fn postgres_doctor_fails_when_a_search_operator_lost_its_leakproof_mark() {
    let db = crate::pgdb::TestDb::bare().await.expect("test database");
    let pool = db.pool();
    let (home, _) = setup(
        "memory:\n  backend: postgres\n  postgres:\n    connection_string: ${RIVETHUB_PG_URL}\n",
    );
    migrate::postgres_pool(&pool).await.expect("test schema");
    sqlx::raw_sql(
        "ALTER FUNCTION ts_match_vq(tsvector, tsquery) NOT LEAKPROOF;
         ALTER FUNCTION texticlike(text, text) NOT LEAKPROOF",
    )
    .execute(&pool)
    .await
    .expect("marks dropped");
    let env = Environment::from_vars([
        (
            "HOME".to_owned(),
            home.path().to_str().expect("home").to_owned(),
        ),
        (
            config::POSTGRES_URL_VARIABLE.to_owned(),
            db.served_url().await.expect("serving login"),
        ),
    ]);
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Failure);
    let check = memory(&report);
    assert_eq!(check.status, CheckStatus::Fail);
    assert!(
        check
            .message
            .contains("LEAKPROOF: texticlike(text,text), ts_match_vq(tsvector,tsquery). "),
        "{}",
        check.message
    );
}

#[tokio::test]
async fn doctor_reports_missing_state_and_invalid_config_as_failures() {
    let (home, env) = setup("");
    std::fs::remove_dir_all(home.path().join(".rivethub")).expect("remove state");
    let (exit, report) = doctor(&env).await;
    assert_eq!(exit, Exit::Failure);
    assert_eq!(report.summary.fail, 4);
    assert!(!home.path().join(".rivethub").exists());
}

#[tokio::test]
async fn deprecated_alias_notice_is_reported_once_on_success_and_failure() {
    let db = tempfile::tempdir().expect("database directory");
    let path = db.path().join("memory.sqlite");
    migrate::sqlite(&path).expect("test database");
    let (home, _) = setup(&format!(
        "memory:\n  backend: sqlite\n  sqlite:\n    path: {}\n",
        path.display()
    ));
    let env = Environment::from_vars([
        ("HOME".as_ref(), home.path().as_os_str()),
        (
            "RIVETOS_PG_URL".as_ref(),
            "postgres://127.0.0.1:1/unused".as_ref(),
        ),
    ]);
    for corrupt in [false, true] {
        if corrupt {
            std::fs::write(&path, "invalid database").expect("corrupt fixture");
        }
        let report = output(&env).await;
        let complete = format!("{}{}", report.stdout, report.stderr);
        assert_eq!(
            complete.matches("RIVETOS_PG_URL is deprecated").count(),
            1,
            "{complete}"
        );
        assert_eq!(report.exit, if corrupt { Exit::Failure } else { Exit::Ok });
    }
}

#[tokio::test]
async fn absent_memory_section_uses_the_environment_postgres_url() {
    let db = crate::pgdb::TestDb::migrated()
        .await
        .expect("test database");
    let (home, _) = setup("");
    let url = db.served_url().await.expect("serving login");
    let env = Environment::from_vars([
        ("HOME".as_ref(), home.path().as_os_str()),
        (config::POSTGRES_URL_VARIABLE.as_ref(), url.as_ref()),
    ]);
    let (_, report) = doctor(&env).await;
    assert_eq!(memory(&report).status, CheckStatus::Pass);
    assert_eq!(
        memory(&report).message,
        format!("Schema {} is current.", memory_postgres::SCHEMA_VERSION)
    );
}

#[tokio::test]
async fn pending_import_overrides_explicit_postgres_in_doctor() {
    let (_home, env) = setup(
        "memory:\n  backend: postgres\n  postgres:\n    embedded:\n      data_dir: /home/user/import\n",
    );
    let (_, report) = doctor(&env).await;
    assert_eq!(memory(&report).status, CheckStatus::Fail);
    assert_eq!(memory(&report).message, cli::Error::SqlitePath.to_string());
}
