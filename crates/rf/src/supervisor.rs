//! Process supervision for launchers without a shared console.
use std::{
    io::{self, IsTerminal},
    sync::{Mutex, OnceLock},
};
use tokio::sync::watch;

/// Return one process-wide subscriber per HTTP server, worker or scheduler.
/// Never run an uninterruptible stdin read on Tokio's blocking pool. Otherwise
/// shutting down the runtime can hang while the supervisor still owns its pipe.
pub(crate) fn parent_pipe() -> io::Result<watch::Receiver<bool>> {
    static PIPE: OnceLock<Mutex<Option<watch::Receiver<bool>>>> = OnceLock::new();
    let mut state = PIPE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| io::Error::other("Parent supervisor lock poisoned"))?;
    if let Some(receiver) = &*state {
        return Ok(receiver.clone());
    }
    let input = io::stdin();
    if input.is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RF_SHUTDOWN_MODE=stdin requires a dedicated pipe from the supervisor",
        ));
    }
    let (tx, rx) = watch::channel(false);
    std::thread::Builder::new()
        .name("rf-parent-pipe".into())
        .spawn(move || {
            // This pipe has no commands. Its lifetime is the only signal.
            if let Err(error) = io::copy(&mut input.lock(), &mut io::sink()) {
                tracing::warn!(%error, "Could not continue monitoring parent pipe");
            }
            tx.send_replace(true);
        })?;
    *state = Some(rx.clone());
    Ok(rx)
}

pub(crate) async fn wait(mut pipe: watch::Receiver<bool>) {
    let _ = pipe.wait_for(|closed| *closed).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn early_and_late_subscribers_observe_the_same_shutdown() {
        let (tx, rx) = watch::channel(false);
        let waiting = wait(rx.clone());
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        tx.send_replace(true);
        drop(tx);
        waiting.await;
        wait(rx).await;
    }

    #[tokio::test]
    async fn lost_reader_is_a_shutdown_signal() {
        let (tx, rx) = watch::channel(false);
        drop(tx);
        wait(rx).await;
    }
}
