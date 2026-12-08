//! Monitored task spawning.
//!
//! [`spawn_logged`] is a drop-in replacement for `tokio::spawn` that
//! logs an `error!` if the spawned future panics. Use it for detached
//! work (debounce timers, one-shot sends, background loops) that would
//! otherwise fail silently.

use std::future::Future;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, warn};

/// Spawn a future on the tokio runtime and log an error if it panics.
///
/// The returned [`JoinHandle`] may be safely discarded — the panic is
/// still surfaced via the tracing log.
pub fn spawn_logged<F>(label: &'static str, future: F) -> JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let inner = tokio::spawn(future);
    tokio::spawn(async move {
        if let Err(e) = inner.await {
            if e.is_panic() {
                error!(task = label, "spawned task panicked: {:?}", e.into_panic());
            } else {
                error!(task = label, "spawned task was cancelled");
            }
        }
    })
}

/// Send `item` on `sender` without blocking the caller.
///
/// Tries the send immediately; if the channel is full the send moves to a
/// background task (so it may land after items sent later). Use it where a
/// service sends to a channel it drains itself, or to one whose consumer
/// may be waiting on the caller: awaiting the send there can deadlock.
///
/// Returns `false` only if the channel is closed and `item` was dropped.
pub fn send_or_spawn<T>(label: &'static str, sender: &mpsc::Sender<T>, item: T) -> bool
where
    T: Send + 'static,
{
    match sender.try_send(item) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(item)) => {
            let sender = sender.clone();
            spawn_logged(label, async move {
                if sender.send(item).await.is_err() {
                    warn!(task = label, "channel closed before deferred send");
                }
            });
            true
        },
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn send_or_spawn_does_not_block_on_a_full_channel() {
        let (tx, mut rx) = mpsc::channel(1);
        assert!(send_or_spawn("test", &tx, 1u32));
        // The channel is full now; a blocking send would hang here forever
        // because this task is also the only consumer.
        let sent = tokio::time::timeout(Duration::from_secs(1), async {
            send_or_spawn("test", &tx, 2u32)
        })
        .await
        .expect("send_or_spawn blocked on a full channel");
        assert!(sent);
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, Some(2));
    }

    #[tokio::test]
    async fn send_or_spawn_reports_a_closed_channel() {
        let (tx, rx) = mpsc::channel::<u32>(1);
        drop(rx);
        assert!(!send_or_spawn("test", &tx, 1));
    }
}
