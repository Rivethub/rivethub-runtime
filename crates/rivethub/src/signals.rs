use std::io;
#[cfg(windows)]
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;

use crate::Exit;

#[derive(Debug)]
pub(crate) struct Installed {
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), io::Error>>,
    #[cfg(windows)]
    stop_marker: Option<PathBuf>,
}

impl Installed {
    pub(crate) fn token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub(crate) async fn finish(self) -> Result<(), Exit> {
        self.shutdown.cancel();
        self.task.abort();
        #[cfg(windows)]
        if let Some(marker) = self.stop_marker {
            drop(std::fs::remove_file(marker));
        }
        match self.task.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                tracing::error!("signal handler failed: {error}");
                Err(Exit::Runtime)
            }
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => {
                tracing::error!("signal task failed: {error}");
                Err(Exit::Runtime)
            }
        }
    }
}

pub(crate) fn install() -> Result<Installed, Exit> {
    install_with_state_dir(None)
}

#[cfg(unix)]
pub(crate) fn install_with_state_dir(
    _state_dir: Option<std::path::PathBuf>,
) -> Result<Installed, Exit> {
    use tokio::signal::unix::SignalKind;

    let shutdown = CancellationToken::new();
    let sigterm = match tokio::signal::unix::signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(error) => {
            tracing::error!("installing the SIGTERM handler failed: {error}");
            return Err(Exit::Runtime);
        }
    };
    let token = shutdown.clone();
    let task = tokio::spawn(watch_unix(sigterm, token));
    Ok(Installed { shutdown, task })
}

#[cfg(unix)]
async fn watch_unix(
    mut sigterm: tokio::signal::unix::Signal,
    token: CancellationToken,
) -> Result<(), io::Error> {
    let signal = tokio::select! {
        result = tokio::signal::ctrl_c() => result.map(|()| "SIGINT"),
        signal = sigterm.recv() => signal
            .map(|()| "SIGTERM")
            .ok_or_else(|| io::Error::other("SIGTERM handler closed")),
    };
    let signal = signal?;
    tracing::info!("{signal} received — shutting down");
    token.cancel();
    Ok(())
}

#[cfg(windows)]
pub(crate) fn install_with_state_dir(state_dir: Option<PathBuf>) -> Result<Installed, Exit> {
    let shutdown = CancellationToken::new();
    let ctrl_break = match tokio::signal::windows::ctrl_break() {
        Ok(signal) => signal,
        Err(error) => {
            tracing::error!("installing the CTRL_BREAK handler failed: {error}");
            return Err(Exit::Runtime);
        }
    };
    let ctrl_close = match tokio::signal::windows::ctrl_close() {
        Ok(signal) => signal,
        Err(error) => {
            tracing::error!("installing the CTRL_CLOSE handler failed: {error}");
            return Err(Exit::Runtime);
        }
    };
    let ctrl_shutdown = match tokio::signal::windows::ctrl_shutdown() {
        Ok(signal) => signal,
        Err(error) => {
            tracing::error!("installing the CTRL_SHUTDOWN handler failed: {error}");
            return Err(Exit::Runtime);
        }
    };
    let stop_marker = state_dir.map(|dir| cli::stop_marker_path(&dir, std::process::id()));
    let token = shutdown.clone();
    let marker = stop_marker.clone();
    let task = tokio::spawn(watch_windows(
        ctrl_break,
        ctrl_close,
        ctrl_shutdown,
        marker,
        token,
    ));
    Ok(Installed {
        shutdown,
        task,
        stop_marker,
    })
}

#[cfg(windows)]
async fn watch_windows(
    mut ctrl_break: tokio::signal::windows::CtrlBreak,
    mut ctrl_close: tokio::signal::windows::CtrlClose,
    mut ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
    stop_marker: Option<PathBuf>,
    token: CancellationToken,
) -> Result<(), io::Error> {
    let signal = tokio::select! {
        result = tokio::signal::ctrl_c() => result.map(|()| "CTRL_C"),
        signal = ctrl_break.recv() => signal
            .map(|()| "CTRL_BREAK")
            .ok_or_else(|| io::Error::other("CTRL_BREAK handler closed")),
        signal = ctrl_close.recv() => signal
            .map(|()| "CTRL_CLOSE")
            .ok_or_else(|| io::Error::other("CTRL_CLOSE handler closed")),
        signal = ctrl_shutdown.recv() => signal
            .map(|()| "CTRL_SHUTDOWN")
            .ok_or_else(|| io::Error::other("CTRL_SHUTDOWN handler closed")),
        () = wait_stop_marker(stop_marker.as_deref()) => Ok("STOP_REQUEST"),
    };
    if let Some(marker) = stop_marker {
        drop(std::fs::remove_file(marker));
    }
    let signal = signal?;
    tracing::info!("{signal} received — shutting down");
    token.cancel();
    Ok(())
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
pub(crate) fn install_with_state_dir(
    _state_dir: Option<std::path::PathBuf>,
) -> Result<Installed, Exit> {
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let task = tokio::spawn(async move {
        tokio::signal::ctrl_c().await?;
        tracing::info!("SIGINT received — shutting down");
        token.cancel();
        Ok(())
    });
    Ok(Installed { shutdown, task })
}
