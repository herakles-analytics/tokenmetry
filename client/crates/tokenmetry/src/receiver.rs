//! Loopback OTLP/HTTP receiver. A log or trace export is answered with success only
//! after its usage events are committed to the local queue.

use crate::codex_sessions::CodexSessions;
use crate::config::Project;
use crate::otlp::{self, ExportLogsRequest, ExportTraceRequest, Extraction, Rejection};
use crate::queue::Queue;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};

pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const HEALTH_INSTANCE_HEADER: &str = "x-tokenmetry-instance";
pub const HEALTH_DATABASE_HEADER: &str = "x-tokenmetry-database";
pub const HEALTH_CONFIG_HEADER: &str = "x-tokenmetry-config";
pub const HEALTH_EXECUTABLE_HEADER: &str = "x-tokenmetry-executable";

pub fn health_instance(pid: u32) -> String {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    let instance = INSTANCE.get_or_init(|| {
        let mut bytes = [0u8; 16];
        if std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes)).is_err() {
            return String::new();
        }
        format!("{:032x}", u128::from_ne_bytes(bytes))
    });
    format!("tokenmetry/{pid}/{}/{instance}", env!("CARGO_PKG_VERSION"))
}

pub struct Health<'a> {
    pub pid: i32,
    pub nonce: &'a str,
    pub database: &'a str,
    pub config: &'a str,
    pub executable: &'a str,
}

fn health_path<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    let path = headers.get(name)?.to_str().ok()?;
    (path.starts_with("2f") && path.len().is_multiple_of(2) && path.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(path)
}

pub fn parse_health(response: &reqwest::Response) -> Option<Health<'_>> {
    if response.status() != StatusCode::NO_CONTENT {
        return None;
    }
    let instance = response.headers().get(HEALTH_INSTANCE_HEADER)?.to_str().ok()?;
    let database = health_path(response.headers(), HEALTH_DATABASE_HEADER)?;
    let config = health_path(response.headers(), HEALTH_CONFIG_HEADER)?;
    let executable = health_path(response.headers(), HEALTH_EXECUTABLE_HEADER)?;
    let [product, pid, version, nonce]: [&str; 4] = instance.split('/').collect::<Vec<_>>().try_into().ok()?;
    let pid = pid.parse::<i32>().ok()?;
    (product == "tokenmetry"
        && pid > 0
        && version == env!("CARGO_PKG_VERSION")
        && nonce.len() == 32
        && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(Health { pid, nonce, database, config, executable })
}

pub fn path_header(path: &std::path::Path) -> Option<String> {
    use std::fmt::Write;
    use std::os::unix::ffi::OsStrExt;
    let path = std::fs::canonicalize(path).ok()?;
    let mut encoded = String::new();
    for byte in path.as_os_str().as_bytes() {
        write!(&mut encoded, "{byte:02x}").ok()?;
    }
    Some(encoded)
}

/// Set by `tokenmetry otel-headers`: the configured project of the client's launch directory.
pub const LAUNCH_PROJECT_HEADER: &str = "x-usage-project";

fn launch_project(headers: &HeaderMap) -> Option<&str> {
    headers.get(LAUNCH_PROJECT_HEADER).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty())
}

pub type SharedQueue = Arc<Mutex<Queue>>;

#[derive(Clone)]
pub struct ReceiverState {
    pub queue: SharedQueue,
    pub projects: Arc<Vec<Project>>,
    pub received: Arc<tokio::sync::Notify>,
    /// Start directories of Codex sessions; `None` disables the lookup.
    pub codex_sessions: Option<Arc<CodexSessions>>,
}

pub fn router(state: ReceiverState, config_path: Option<&std::path::Path>) -> Router {
    let health = health_instance(std::process::id());
    let database = state.queue.lock().ok().and_then(|queue| queue.path().and_then(path_header)).unwrap_or_default();
    let config = config_path.and_then(path_header).unwrap_or_default();
    let executable = std::env::current_exe().ok().as_deref().and_then(path_header).unwrap_or_default();
    Router::new()
        .route("/v1/logs", post(logs))
        .route("/v1/metrics", post(discard))
        .route("/v1/traces", post(traces))
        .route(
            "/healthz",
            get(move || async move {
                (
                    StatusCode::NO_CONTENT,
                    [
                        (HEALTH_INSTANCE_HEADER, health),
                        (HEALTH_DATABASE_HEADER, database),
                        (HEALTH_CONFIG_HEADER, config),
                        (HEALTH_EXECUTABLE_HEADER, executable),
                    ],
                )
            }),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

fn json(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn ok() -> Response {
    json("{}".to_string())
}

/// Which OTLP signal an export carried, for its partial-success field.
#[derive(Clone, Copy)]
enum Signal {
    Logs,
    Traces,
}

/// OTLP partial success: the exporter must not retry, and the loss is visible to it.
/// `rejectedLogRecords` and `rejectedSpans` are int64, which OTLP/JSON encodes as a decimal string.
fn partial_success(signal: Signal, rejected: usize) -> Response {
    let field = match signal {
        Signal::Logs => "rejectedLogRecords",
        Signal::Traces => "rejectedSpans",
    };
    json(
        serde_json::json!({
            "partialSuccess": {
                field: rejected.to_string(),
                "errorMessage": "usage records without required token, model or timestamp fields were not recorded"
            }
        })
        .to_string(),
    )
}

/// One warning per distinct reason, naming the source, the attribute key and the kind of
/// problem. Keys are fixed names from the parser, so no record content reaches the log.
fn log_rejections(rejected: &[Rejection]) {
    let mut reasons: Vec<(Rejection, usize)> = Vec::new();
    for rejection in rejected {
        match reasons.iter_mut().find(|(reason, _)| reason == rejection) {
            Some((_, count)) => *count += 1,
            None => reasons.push((*rejection, 1)),
        }
    }
    for (Rejection { source, field, problem }, count) in reasons {
        tracing::warn!(
            count,
            source = source.as_str(),
            field,
            problem = problem.as_str(),
            "usage records without required fields were counted and not queued"
        );
    }
}

async fn discard() -> Response {
    ok()
}

fn unsupported_encoding(headers: &HeaderMap) -> Option<&'static str> {
    let mut content_types = headers.get_all(header::CONTENT_TYPE).iter();
    let content_type = content_types.next().and_then(|v| v.to_str().ok()).unwrap_or("");
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if content_types.next().is_some() || !media_type.eq_ignore_ascii_case("application/json") {
        return Some("only OTLP/HTTP JSON is supported; set the exporter protocol to http/json");
    }
    headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        .then_some("compressed OTLP payloads are not supported; disable exporter compression")
}

/// serde messages can quote the offending value; only its position and category are logged.
fn malformed(error: &serde_json::Error) -> Response {
    tracing::warn!(category = ?error.classify(), line = error.line(), column = error.column(), "malformed OTLP JSON export");
    (StatusCode::BAD_REQUEST, "malformed OTLP JSON").into_response()
}

async fn logs(State(state): State<ReceiverState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(reason) = unsupported_encoding(&headers) {
        tracing::warn!(reason, "rejected OTLP export");
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, reason).into_response();
    }
    let request: ExportLogsRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => return malformed(&error),
    };
    let launch = launch_project(&headers).map(str::to_string);
    let ReceiverState { projects, codex_sessions, .. } = state.clone();
    // Extraction may read Codex rollout files, so it runs on the blocking pool with the queue write.
    store(&state, Signal::Logs, move || {
        let start_dir = |id: &str| codex_sessions.as_ref().and_then(|sessions| sessions.start_dir(id));
        otlp::extract_with(&request, chrono::Utc::now(), &projects, launch.as_deref(), start_dir)
    })
    .await
}

/// GitHub Copilot Chat and OpenCode report usage on spans. Other clients may export traces
/// in any encoding; one that is not plain JSON cannot carry that usage and is accepted and
/// dropped, as every trace export was before, so their exporters do not fail.
async fn traces(State(state): State<ReceiverState>, headers: HeaderMap, body: Bytes) -> Response {
    if unsupported_encoding(&headers).is_some() {
        return ok();
    }
    let request: ExportTraceRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => return malformed(&error),
    };
    let projects = state.projects.clone();
    store(&state, Signal::Traces, move || otlp::extract_traces(&request, chrono::Utc::now(), &projects)).await
}

/// Extracts and commits on the blocking pool, then answers: success only after the commit,
/// partial success for counted rejections, and 503 so the exporter retries a failed write.
async fn store(
    state: &ReceiverState,
    signal: Signal,
    extract: impl FnOnce() -> Extraction + Send + 'static,
) -> Response {
    let queue = state.queue.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let Extraction { events, rejected } = extract();
        if events.is_empty() && rejected.is_empty() {
            return Ok((0, 0, rejected));
        }
        let mut queue = queue.lock().map_err(|_| anyhow::anyhow!("queue lock poisoned"))?;
        queue.enqueue(&events, rejected.len()).map(|inserted| (inserted, events.len(), rejected))
    })
    .await;
    match stored {
        Ok(Ok((inserted, total, rejected))) => {
            tracing::debug!(inserted, total, "queued usage events");
            if total > 0 {
                state.received.notify_one();
            }
            if rejected.is_empty() {
                return ok();
            }
            log_rejections(&rejected);
            partial_success(signal, rejected.len())
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "could not persist usage events; asking the exporter to retry");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "queue task failed; asking the exporter to retry");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn otlp_requires_the_json_media_type_and_no_compression() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json-seq"));
        assert!(unsupported_encoding(&headers).is_some());

        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("Application/JSON; charset=utf-8"));
        assert!(unsupported_encoding(&headers).is_none());
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("Identity"));
        assert!(unsupported_encoding(&headers).is_none());

        headers.append(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(unsupported_encoding(&headers).is_some());
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(unsupported_encoding(&headers).is_some());
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_bytes(&[0x80]).unwrap());
        assert!(unsupported_encoding(&headers).is_some());

        headers.remove(header::CONTENT_ENCODING);
        headers.append(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert!(unsupported_encoding(&headers).is_some());
    }
}
