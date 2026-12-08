use std::process::ExitCode;

use config::Environment;
use kernel::shutdown::SHUTDOWN_GRACE;
use rivethub::Exit;

fn main() -> ExitCode {
    let env = Environment::from_process();
    let cli = match cli::Cli::parse_args(std::env::args_os()) {
        Ok(cli) => cli,
        Err(report) => return write(report).code(),
    };
    let exit = match build_runtime() {
        Ok(runtime) => {
            let exit =
                runtime.block_on(kernel::tenancy::Scope::Maintenance.run(dispatch(cli, &env)));
            runtime.shutdown_timeout(SHUTDOWN_GRACE);
            exit
        }
        Err(error) => write(cli::Report {
            stdout: String::new(),
            stderr: format!("Error: the tokio runtime failed to start: {error}\n"),
            exit: Exit::Runtime,
            stdout_raw: Vec::new(),
        }),
    };
    exit.code()
}

fn build_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

async fn dispatch(command: cli::Cli, env: &Environment) -> Exit {
    if matches!(
        command.command,
        Some(
            cli::Command::Start { .. } | cli::Command::Local { .. } | cli::Command::Capture { .. }
        )
    ) {
        rivethub::logging::init(env);
    }
    let shutdown = tokio_util::sync::CancellationToken::new();
    let dispatch = match run_dispatch(command, env, &shutdown).await {
        Ok(dispatch) => dispatch,
        Err(error) => return write(cli::Report::failure(&cli::Error::Io(error))),
    };
    match dispatch {
        cli::Dispatch::Gateway { check, config } => {
            rivethub::logging::init(env);
            let env = overlay(env, config);
            rivethub::service::start_with_check(&env, check).await
        }
        cli::Dispatch::Worker {
            role,
            check,
            config,
        } => {
            rivethub::logging::init(env);
            let env = overlay(env, config);
            rivethub::worker::start(&env, role, check).await
        }
        cli::Dispatch::Mcp { check, config } => {
            rivethub::logging::init(env);
            let env = overlay(env, config);
            rivethub::sidecar::start(&env, check).await
        }
        cli::Dispatch::Local(prepared) => {
            if shutdown.is_cancelled() {
                drop(prepared.release());
                #[cfg(windows)]
                if let Ok(paths) = config::Paths::new(env) {
                    drop(std::fs::remove_file(cli::stop_marker_path(
                        &paths.state_dir(),
                        std::process::id(),
                    )));
                }
                return Exit::Ok;
            }
            rivethub::local::start(env, *prepared).await
        }
        cli::Dispatch::Complete(report) => write(report),
    }
}

#[cfg(unix)]
async fn run_dispatch(
    command: cli::Cli,
    env: &Environment,
    shutdown: &tokio_util::sync::CancellationToken,
) -> std::io::Result<cli::Dispatch> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let operation = cli::dispatch(command, env, shutdown);
    tokio::pin!(operation);
    let dispatch = tokio::select! {
        dispatch = &mut operation => dispatch,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            shutdown.cancel();
            operation.await
        }
        _ = sigterm.recv() => {
            shutdown.cancel();
            operation.await
        }
    };
    Ok(dispatch)
}

#[cfg(windows)]
async fn run_dispatch(
    command: cli::Cli,
    env: &Environment,
    shutdown: &tokio_util::sync::CancellationToken,
) -> std::io::Result<cli::Dispatch> {
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;
    let mut ctrl_close = tokio::signal::windows::ctrl_close()?;
    let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown()?;
    let stop_marker = match config::Paths::new(env) {
        Ok(paths) => Some(cli::stop_marker_path(
            &paths.state_dir(),
            std::process::id(),
        )),
        Err(error) => {
            tracing::debug!(%error, "state directory unavailable for stop watcher");
            None
        }
    };
    if let Some(marker) = &stop_marker {
        drop(std::fs::remove_file(marker));
    }
    let operation = cli::dispatch(command, env, shutdown);
    tokio::pin!(operation);
    let dispatch = tokio::select! {
        dispatch = &mut operation => dispatch,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            shutdown.cancel();
            operation.await
        }
        _ = ctrl_break.recv() => {
            shutdown.cancel();
            operation.await
        }
        _ = ctrl_close.recv() => {
            shutdown.cancel();
            operation.await
        }
        _ = ctrl_shutdown.recv() => {
            shutdown.cancel();
            operation.await
        }
        () = wait_stop_marker(stop_marker.as_deref()) => {
            shutdown.cancel();
            operation.await
        }
    };
    if matches!(dispatch, cli::Dispatch::Complete(_))
        && let Some(marker) = stop_marker
    {
        drop(std::fs::remove_file(marker));
    }
    Ok(dispatch)
}

#[cfg(windows)]
async fn wait_stop_marker(marker: Option<&std::path::Path>) {
    let Some(marker) = marker else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        match cli::stop_marker_triggered(marker) {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                tracing::debug!(%error, "ignoring unreadable stop marker");
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[cfg(not(any(unix, windows)))]
async fn run_dispatch(
    command: cli::Cli,
    env: &Environment,
    shutdown: &tokio_util::sync::CancellationToken,
) -> std::io::Result<cli::Dispatch> {
    let operation = cli::dispatch(command, env, shutdown);
    tokio::pin!(operation);
    let dispatch = tokio::select! {
        dispatch = &mut operation => dispatch,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            shutdown.cancel();
            operation.await
        }
    };
    Ok(dispatch)
}

fn overlay(env: &Environment, config: Option<std::path::PathBuf>) -> Environment {
    match config {
        Some(path) => env
            .clone()
            .with_override(config::CONFIG_PATH_VARIABLE, path),
        None => env.clone(),
    }
}

fn write(report: cli::Report) -> Exit {
    match report.write() {
        Ok(exit) => exit,
        Err(error) => {
            tracing::error!("command output failed: {error}");
            Exit::Failure
        }
    }
}
