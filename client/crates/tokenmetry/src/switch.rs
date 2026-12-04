//! `tokenmetry switch --server <url>`: moves this queue to another ledger without losing or
//! double-billing usage. Everything queued is first sent to the current destination, under
//! the pins it was recorded against; only an empty queue changes destination, and the pins
//! for the old server are dropped in the same transaction so the new server is pinned fresh.

use crate::config::ServerConfig;
use crate::receiver::SharedQueue;
use crate::sync::{self, SyncError};
use anyhow::{Result, anyhow, bail};

/// Events arriving while the queue drains can delay the rebind; give up after this many rounds.
const MAX_ROUNDS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    /// The queue was already bound to the target.
    Already,
    /// Drained to the previous destination (this many events sent), then rebound.
    Rebound { sent: usize },
}

fn local(error: anyhow::Error) -> anyhow::Error {
    anyhow!("local queue: {error:#}")
}

/// Drains `queue` to `current` and binds it to `target`. `current` is the configured
/// destination; with nothing queued it may be absent or unreachable.
pub async fn drain_and_rebind(
    client: &reqwest::Client,
    current: Option<&ServerConfig>,
    queue: &SharedQueue,
    target: &str,
) -> Result<Moved> {
    let lock = || queue.lock().map_err(|_| anyhow!("queue lock poisoned"));
    let bound = lock()?.meta(sync::DESTINATION_META_KEY).map_err(local)?;
    if bound.as_deref() == Some(target) {
        return Ok(Moved::Already);
    }
    let mut sent = 0;
    for _ in 0..MAX_ROUNDS {
        let pending = lock()?.stats().map_err(local)?.pending;
        if pending > 0 {
            let Some(current) = current else {
                bail!(
                    "{pending} events are queued but no destination is configured to send them to; nothing was switched"
                );
            };
            match sync::sync_once(client, current, queue).await {
                Ok(report) => sent += report.synced,
                Err(SyncError::Fatal(reason) | SyncError::Transient(reason)) => bail!(
                    "could not send the {pending} queued events to {}: {reason}; nothing was switched",
                    current.url
                ),
            }
        }
        let clear = [sync::INSTALLATION_META_KEY, sync::DEVICE_META_KEY];
        match lock()?.rebind_when_drained(&clear, sync::DESTINATION_META_KEY, target).map_err(local)? {
            None => return Ok(Moved::Rebound { sent }),
            Some(_) => continue,
        }
    }
    bail!("usage kept arriving while the queue drained; nothing was switched. Try again")
}
