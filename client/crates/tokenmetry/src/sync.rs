//! Uploads queued events to the ledger server. Events are marked synced only
//! for ids the server acknowledges, and only to the pinned installation.

use crate::config::ServerConfig;
use crate::queue::{PendingEvent, Queue, Txn};
use crate::receiver::SharedQueue;
use anyhow::{Context, anyhow};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

pub const BATCH_SIZE: usize = 200;
pub const INSTALLATION_META_KEY: &str = "installation_id";
pub const DEVICE_META_KEY: &str = "device_id";
/// The server URL this queue sends to. Bound on the first verified sync and moved only by
/// `tokenmetry switch`, so an agent still running with the old config stops sending.
pub const DESTINATION_META_KEY: &str = "destination_url";

/// Whether this queue may contact `url` at all; checked before any token is sent.
pub fn check_destination(bound: Option<&str>, url: &str) -> Result<(), String> {
    match bound {
        Some(bound) if bound != url => Err(format!(
            "this queue was switched to {bound} but the config sends to {url}; restart the agent so it \
             loads the current config, or run `tokenmetry switch --server {url}`"
        )),
        _ => Ok(()),
    }
}

#[derive(Debug)]
pub enum SyncError {
    /// Configuration or identity problem; retrying will not help until a human acts.
    Fatal(String),
    /// Network or server trouble; retry with backoff.
    Transient(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Fatal(message) => write!(f, "fatal: {message}"),
            SyncError::Transient(message) => write!(f, "transient: {message}"),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub synced: usize,
    pub duplicates: usize,
    pub rejected: usize,
}

/// What the server says it is, and which device the presented token belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub installation_id: String,
    pub device_id: String,
}

/// Identities this queue has already committed to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pins {
    pub installation: Option<String>,
    pub device: Option<String>,
}

/// Decides whether this queue may send to `server`. The stored installation pin is
/// authoritative: configuration may confirm it but never redirect a pinned queue. The
/// device pin guards deduplication, which the server keys on device id: queued events may
/// already have been stored under the pinned device, so a token for another device would
/// bill them twice. With nothing queued, a new device is safe to adopt.
pub fn check_identity(pins: &Pins, configured: Option<&str>, pending: u64, server: &Identity) -> Result<(), String> {
    if let (Some(configured), Some(stored)) = (configured, pins.installation.as_deref())
        && configured != stored
    {
        return Err(format!(
            "the config expects installation {configured} but this queue is pinned to {stored}; refusing to send usage"
        ));
    }
    if let Some(expected) = pins.installation.as_deref().or(configured)
        && expected != server.installation_id
    {
        return Err(format!(
            "server identifies as installation {} but this agent is pinned to {expected}; refusing to send usage",
            server.installation_id
        ));
    }
    match pins.device.as_deref() {
        Some(device) if device != server.device_id && pending > 0 => Err(format!(
            "the token belongs to device {} but {pending} queued events may already be stored as device {device}; \
             sending them as a new device would bill them twice. Rotate device {device}'s token with device:rotate",
            server.device_id
        )),
        _ => Ok(()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestResult {
    installation_id: String,
    acknowledged: Vec<String>,
    duplicates: usize,
}

pub fn read_token(path: &Path) -> Result<String, SyncError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.permissions().mode() & 0o077 != 0
        {
            tracing::warn!(path = %path.display(), "device token file is readable by other users; chmod 600 it");
        }
    }
    let token = std::fs::read_to_string(path).map_err(|error| match error.kind() {
        // Transient: a fresh install queues usage until `tokenmetry login` writes the token.
        std::io::ErrorKind::NotFound => {
            SyncError::Transient(format!("no token file at {}; run `tokenmetry login`", path.display()))
        }
        _ => SyncError::Fatal(format!("reading token file {}: {error}", path.display())),
    })?;
    let token = token.trim();
    if token.is_empty() {
        // Transient: a token being replaced in place is briefly empty, and that must not stop sync.
        return Err(SyncError::Transient(format!("token file {} is empty", path.display())));
    }
    Ok(token.to_string())
}

fn with_queue<T>(queue: &SharedQueue, f: impl FnOnce(&mut Queue) -> anyhow::Result<T>) -> Result<T, SyncError> {
    let mut guard = queue.lock().map_err(|_| SyncError::Fatal("queue lock poisoned".into()))?;
    f(&mut guard).map_err(queue_error)
}

/// A busy, locked or full queue, or a disk I/O error, clears up on its own, so sync retries it
/// with backoff instead of stopping until a restart. Any other queue error stops sync.
fn queue_error(error: anyhow::Error) -> SyncError {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked, DiskFull, SystemIoFailure};
    let passing = error.chain().filter_map(|cause| cause.downcast_ref::<rusqlite::Error>()).any(|cause| {
        matches!(cause.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked | DiskFull | SystemIoFailure))
    });
    let message = format!("local queue: {error:#}");
    if passing { SyncError::Transient(message) } else { SyncError::Fatal(message) }
}

fn transient(error: reqwest::Error) -> SyncError {
    SyncError::Transient(error.to_string())
}

fn status_error(status: StatusCode, what: &str) -> SyncError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => SyncError::Fatal(format!(
            "{what}: device token rejected ({status}); issue a replacement with device:rotate, \
                 not device:create, so queued events keep deduplicating"
        )),
        _ => SyncError::Transient(format!("{what}: server answered {status}")),
    }
}

/// Asks the server who it is and which device the token belongs to; changes nothing.
pub async fn fetch_identity(client: &reqwest::Client, url: &str, token: &str) -> Result<Identity, SyncError> {
    let response =
        client.get(format!("{url}/api/v1/installation")).bearer_auth(token).send().await.map_err(transient)?;
    if !response.status().is_success() {
        return Err(status_error(response.status(), "installation check"));
    }
    response.json().await.map_err(|_| SyncError::Transient("installation check: unreadable answer".into()))
}

/// Runs `decide` in one queue write transaction. `Ok(Err(reason))` is a refusal, reported
/// as fatal; callers refuse before writing anything.
fn decide_in_queue<T>(
    queue: &SharedQueue,
    decide: impl FnOnce(&Txn<'_>) -> anyhow::Result<Result<T, String>>,
) -> Result<T, SyncError> {
    with_queue(queue, |q| q.write_transaction(decide))?.map_err(SyncError::Fatal)
}

fn moved_while_syncing(url: &str, bound: Option<&str>) -> String {
    format!(
        "this queue was moved to {} while syncing with {url}; nothing more is sent there. Restart the agent so it \
         loads the current config",
        bound.unwrap_or("another ledger")
    )
}

/// Asks the server who it is, then accepts that answer only if, in the same transaction, the
/// queue is still bound to this destination and the answer matches its pins. A `switch` that
/// rebinds the queue while the request is in flight therefore wins: the late answer is
/// discarded instead of restoring the old server's pins.
async fn verify_installation(
    client: &reqwest::Client,
    server: &ServerConfig,
    token: &str,
    queue: &SharedQueue,
) -> Result<Identity, SyncError> {
    let identity = fetch_identity(client, &server.url, token).await?;
    let pinned = decide_in_queue(queue, |tx| {
        let bound = tx.meta(DESTINATION_META_KEY)?;
        if bound.as_deref().is_some_and(|bound| bound != server.url) {
            return Ok(Err(moved_while_syncing(&server.url, bound.as_deref())));
        }
        let pins = Pins { installation: tx.meta(INSTALLATION_META_KEY)?, device: tx.meta(DEVICE_META_KEY)? };
        if let Err(reason) = check_identity(&pins, server.installation_id.as_deref(), tx.pending_count()?, &identity) {
            return Ok(Err(reason));
        }
        if bound.is_none() {
            tx.set_meta(DESTINATION_META_KEY, &server.url)?;
        }
        if pins.installation.is_none() {
            tx.set_meta(INSTALLATION_META_KEY, &identity.installation_id)?;
        }
        if pins.device.as_deref() != Some(identity.device_id.as_str()) {
            tx.set_meta(DEVICE_META_KEY, &identity.device_id)?;
        }
        Ok(Ok(pins))
    })?;
    if pinned.installation.is_none() {
        tracing::info!(installation = %identity.installation_id, "pinned ledger installation");
    }
    if pinned.device.as_deref() != Some(identity.device_id.as_str()) {
        tracing::info!(device = %identity.device_id, "pinned ledger device");
    }
    Ok(identity)
}

/// The next batch to send, read in the same transaction that confirms the queue is still
/// bound to this destination under the identity this sync verified. Once `switch` has
/// rebound the queue, events queued afterwards are never claimed for the old destination.
fn claim_batch(
    queue: &SharedQueue,
    server: &ServerConfig,
    identity: &Identity,
) -> Result<Vec<PendingEvent>, SyncError> {
    decide_in_queue(queue, |tx| {
        let bound = tx.meta(DESTINATION_META_KEY)?;
        let still_bound = bound.as_deref() == Some(server.url.as_str())
            && tx.meta(INSTALLATION_META_KEY)?.as_deref() == Some(identity.installation_id.as_str())
            && tx.meta(DEVICE_META_KEY)?.as_deref() == Some(identity.device_id.as_str());
        match still_bound {
            true => Ok(Ok(tx.pending(BATCH_SIZE)?)),
            false => Ok(Err(moved_while_syncing(&server.url, bound.as_deref()))),
        }
    })
}

enum Posted {
    Accepted(IngestResult),
    Invalid(String),
}

async fn post_batch(
    client: &reqwest::Client,
    server: &ServerConfig,
    token: &str,
    events: &[&serde_json::Value],
) -> Result<Posted, SyncError> {
    let response = client
        .post(format!("{}/api/v1/ingest", server.url))
        .bearer_auth(token)
        .json(&serde_json::json!({ "events": events }))
        .send()
        .await
        .map_err(transient)?;
    match response.status() {
        status if status.is_success() => Ok(Posted::Accepted(response.json().await.map_err(transient)?)),
        StatusCode::BAD_REQUEST => {
            let body = response.text().await.unwrap_or_default();
            Ok(Posted::Invalid(body.chars().take(500).collect()))
        }
        status => Err(status_error(status, "ingest")),
    }
}

fn accept(
    queue: &SharedQueue,
    result: IngestResult,
    sent: &[String],
    installation_id: &str,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    if result.installation_id != installation_id {
        return Err(SyncError::Fatal(format!(
            "ingest answered for installation {} instead of {installation_id}",
            result.installation_id
        )));
    }
    let sent: HashSet<&str> = sent.iter().map(String::as_str).collect();
    let acknowledged: Vec<String> = result.acknowledged.into_iter().filter(|id| sent.contains(id.as_str())).collect();
    if acknowledged.is_empty() {
        return Err(SyncError::Transient("server acknowledged none of the sent events".into()));
    }
    let now = chrono::Utc::now().to_rfc3339();
    report.synced += with_queue(queue, |q| q.mark_synced(&acknowledged, &now))?;
    report.duplicates += result.duplicates;
    Ok(())
}

/// Uploads everything pending, isolating events the server rejects as invalid.
pub async fn sync_once(
    client: &reqwest::Client,
    server: &ServerConfig,
    queue: &SharedQueue,
) -> Result<SyncReport, SyncError> {
    let bound = with_queue(queue, |q| q.meta(DESTINATION_META_KEY))?;
    check_destination(bound.as_deref(), &server.url).map_err(SyncError::Fatal)?;
    let token = read_token(&server.token_file)?;
    let identity = verify_installation(client, server, &token, queue).await?;
    let installation_id = identity.installation_id.as_str();
    let mut report = SyncReport::default();
    loop {
        let pending = claim_batch(queue, server, &identity)?;
        if pending.is_empty() {
            return Ok(report);
        }
        let ids: Vec<String> = pending.iter().map(|p| p.event_id.clone()).collect();
        let payloads: Vec<&serde_json::Value> = pending.iter().map(|p| &p.payload).collect();
        match post_batch(client, server, &token, &payloads).await {
            Ok(Posted::Accepted(result)) => accept(queue, result, &ids, installation_id, &mut report)?,
            Ok(Posted::Invalid(_)) => {
                for event in &pending {
                    let id = std::slice::from_ref(&event.event_id);
                    match post_batch(client, server, &token, &[&event.payload]).await? {
                        Posted::Accepted(result) => accept(queue, result, id, installation_id, &mut report)?,
                        Posted::Invalid(reason) => {
                            let now = chrono::Utc::now().to_rfc3339();
                            tracing::error!(event = %event.event_id, %reason, "server rejected usage event; kept locally");
                            with_queue(queue, |q| q.mark_rejected(&event.event_id, &now, &reason))?;
                            report.rejected += 1;
                        }
                    }
                }
            }
            Err(error) => {
                let reason = error.to_string();
                // Recording the attempt is bookkeeping. If the queue is busy too, the post's own
                // error still decides what happens next, so a rejected token stays fatal.
                if let Err(recording) = with_queue(queue, |q| q.record_failure(&ids, &reason)) {
                    tracing::warn!(error = %recording, "could not record the failed sync attempt");
                }
                return Err(error);
            }
        }
    }
}

pub fn client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("tokenmetry/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")
}

pub fn ensure_configured(server: Option<&ServerConfig>) -> anyhow::Result<&ServerConfig> {
    server.ok_or_else(|| anyhow!("no [server] section configured; events are only queued locally"))
}

#[cfg(test)]
mod tests {
    use super::{SyncError, queue_error};
    use rusqlite::ffi;

    fn sqlite(code: std::os::raw::c_int) -> anyhow::Error {
        anyhow::Error::new(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)).context("claiming a batch")
    }

    #[test]
    fn a_busy_locked_or_full_queue_is_retried() {
        for code in [ffi::SQLITE_BUSY, ffi::SQLITE_LOCKED, ffi::SQLITE_FULL, ffi::SQLITE_IOERR] {
            assert!(matches!(queue_error(sqlite(code)), SyncError::Transient(_)), "code {code}");
        }
    }

    #[test]
    fn other_queue_errors_stop_sync() {
        assert!(matches!(queue_error(sqlite(ffi::SQLITE_CORRUPT)), SyncError::Fatal(_)));
        assert!(matches!(queue_error(anyhow::anyhow!("unreadable payload")), SyncError::Fatal(_)));
    }
}
