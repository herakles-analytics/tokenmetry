mod common;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokenmetry::config::ServerConfig;
use tokenmetry::queue::Queue;
use tokenmetry::receiver::{self, ReceiverState, SharedQueue};
use tokenmetry::sync::{SyncError, SyncReport, sync_once};

const TOKEN: &str = "aul_dev_test";

#[derive(Clone, Default)]
struct Mock {
    installation: String,
    device: String,
    reject_model: Option<String>,
    batches: Arc<Mutex<Vec<usize>>>,
    stored: Arc<Mutex<Vec<String>>>,
    identity_gate: Option<Arc<Gate>>,
    ingest_gate: Option<Arc<Gate>>,
    /// Answers every ingest with 403, as for a revoked device token.
    refuse_ingest: bool,
}

/// Holds the first request that reaches it until the test releases it, so a test can act
/// while a sync is waiting for the server.
#[derive(Default)]
struct Gate {
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Gate {
    fn armed() -> Arc<Self> {
        Arc::new(Gate { armed: true.into(), ..Gate::default() })
    }

    async fn pass(gate: Option<&Arc<Gate>>) {
        if let Some(gate) = gate
            && gate.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

async fn installation(State(mock): State<Mock>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Gate::pass(mock.identity_gate.as_ref()).await;
    Json(json!({ "installationId": mock.installation, "organizationName": "Test", "deviceId": mock.device }))
        .into_response()
}

async fn ingest(State(mock): State<Mock>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let events = body["events"].as_array().cloned().unwrap_or_default();
    mock.batches.lock().unwrap().push(events.len());
    Gate::pass(mock.ingest_gate.as_ref()).await;
    if mock.refuse_ingest {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(model) = &mock.reject_model
        && events.iter().any(|e| e["model"] == model.as_str())
    {
        return (StatusCode::BAD_REQUEST, "invalid model").into_response();
    }
    let ids: Vec<String> = events.iter().map(|e| e["eventId"].as_str().unwrap().to_string()).collect();
    let mut stored = mock.stored.lock().unwrap();
    let duplicates = ids.iter().filter(|id| stored.contains(id)).count();
    let fresh: Vec<String> = ids.iter().filter(|id| !stored.contains(id)).cloned().collect();
    stored.extend(fresh);
    Json(json!({ "installationId": mock.installation, "acknowledged": ids, "duplicates": duplicates })).into_response()
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

struct Harness {
    dir: tempfile::TempDir,
    queue: SharedQueue,
    server: ServerConfig,
    agent_url: String,
}

async fn harness(mock: Mock, token: &str, pinned: Option<&str>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    let ledger = Router::new()
        .route("/api/v1/installation", get(installation))
        .route("/api/v1/ingest", post(ingest))
        .with_state(mock);
    let server = ServerConfig { url: serve(ledger).await, token_file, installation_id: pinned.map(str::to_string) };
    let queue: SharedQueue = Arc::new(Mutex::new(Queue::open(&dir.path().join("queue.sqlite")).unwrap()));
    let state = ReceiverState {
        queue: queue.clone(),
        projects: Arc::new(common::projects()),
        received: Arc::new(tokio::sync::Notify::new()),
        codex_sessions: None,
    };
    let agent_url = serve(receiver::router(state, None)).await;
    Harness { dir, queue, server, agent_url }
}

async fn export(h: &Harness, fixture: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}/v1/logs", h.agent_url))
        .header("content-type", "application/json")
        .body(common::fixture(fixture))
        .send()
        .await
        .unwrap()
}

fn stats(h: &Harness) -> (u64, u64, u64) {
    let s = h.queue.lock().unwrap().stats().unwrap();
    (s.pending, s.synced, s.rejected)
}

#[tokio::test]
async fn exports_flow_through_the_queue_to_the_ledger() {
    let mock = Mock { installation: "inst-1".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    assert_eq!(export(&h, "claude-logs.json").await.status(), 200);
    assert_eq!(export(&h, "codex-logs.json").await.status(), 200);
    assert_eq!(export(&h, "codex-logs.json").await.status(), 200, "re-sent exports are deduplicated locally");
    assert_eq!(stats(&h), (3, 0, 0));

    let client = reqwest::Client::new();
    let report = sync_once(&client, &h.server, &h.queue).await.unwrap();
    assert_eq!(report, SyncReport { synced: 3, duplicates: 0, rejected: 0 });
    assert_eq!(stats(&h), (0, 3, 0));
    assert_eq!(mock.stored.lock().unwrap().len(), 3);
    assert_eq!(h.queue.lock().unwrap().meta("installation_id").unwrap().as_deref(), Some("inst-1"));
    assert_eq!(sync_once(&client, &h.server, &h.queue).await.unwrap(), SyncReport::default());
}

#[tokio::test]
async fn invalid_events_are_isolated_and_kept() {
    let mock = Mock { installation: "inst-1".into(), reject_model: Some("gpt-6.1-sol".into()), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    export(&h, "claude-logs.json").await;
    export(&h, "codex-logs.json").await;
    let report = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap();
    assert_eq!(report, SyncReport { synced: 2, duplicates: 0, rejected: 1 });
    assert_eq!(stats(&h), (0, 2, 1));
    assert_eq!(*mock.batches.lock().unwrap(), vec![3, 1, 1, 1]);
}

#[tokio::test]
async fn a_different_installation_receives_nothing() {
    let mock = Mock { installation: "someone-else".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, Some("inst-1")).await;
    export(&h, "claude-logs.json").await;
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("pinned")), "{error}");
    assert!(mock.batches.lock().unwrap().is_empty());
    assert_eq!(stats(&h), (2, 0, 0));
}

#[tokio::test]
async fn a_rejected_token_stops_sync_and_keeps_events() {
    let mock = Mock { installation: "inst-1".into(), ..Mock::default() };
    let h = harness(mock, "wrong-token", None).await;
    export(&h, "claude-logs.json").await;
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("token")), "{error}");
    assert_eq!(stats(&h), (2, 0, 0));
}

#[tokio::test]
async fn an_unreachable_server_is_transient() {
    let mock = Mock { installation: "inst-1".into(), ..Mock::default() };
    let mut h = harness(mock, TOKEN, None).await;
    h.server.url = "http://127.0.0.1:9".into();
    export(&h, "claude-logs.json").await;
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Transient(_)), "{error}");
    assert_eq!(stats(&h), (2, 0, 0));
}

#[tokio::test]
async fn receiver_rejects_protobuf_and_garbage() {
    let h = harness(Mock::default(), TOKEN, None).await;
    let client = reqwest::Client::new();
    let protobuf = client
        .post(format!("{}/v1/logs", h.agent_url))
        .header("content-type", "application/x-protobuf")
        .body(vec![0u8, 1, 2])
        .send()
        .await
        .unwrap();
    assert_eq!(protobuf.status(), 415);
    let garbage = client
        .post(format!("{}/v1/logs", h.agent_url))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(garbage.status(), 400);
    let metrics = client
        .post(format!("{}/v1/metrics", h.agent_url))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(metrics.status(), 200);
    assert_eq!(stats(&h), (0, 0, 0));
}

#[tokio::test]
async fn unusable_usage_records_are_counted_and_reported_as_partial_success() {
    let h = harness(Mock::default(), TOKEN, None).await;
    let response = export(&h, "claude-logs.json").await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["partialSuccess"]["rejectedLogRecords"], "1", "OTLP JSON encodes int64 as a decimal string");
    let stats = h.queue.lock().unwrap().stats().unwrap();
    assert_eq!((stats.pending, stats.malformed_records), (2, 1));

    let clean = export(&h, "codex-logs.json").await.json::<Value>().await.unwrap();
    assert_eq!(clean, json!({}), "fully usable exports get a plain success");
}

async fn post_traces(h: &Harness, content_type: &str, body: impl Into<reqwest::Body>) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}/v1/traces", h.agent_url))
        .header("content-type", content_type)
        .body(body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn copilot_trace_exports_are_queued_and_other_traces_still_dropped() {
    let h = harness(Mock::default(), TOKEN, None).await;
    let response = post_traces(&h, "application/json", common::fixture("copilot-traces.json")).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap(), json!({}));
    assert_eq!(stats(&h), (3, 0, 0));

    let broken = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"endTimeUnixNano":"1793700011000000000","attributes":[
        {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.provider.name","value":{"stringValue":"github"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-5.2"}},
        {"key":"gen_ai.usage.input_tokens","value":{"stringValue":"many"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":"1"}}]}]}]}]}"#;
    let partial = post_traces(&h, "application/json", broken).await.json::<Value>().await.unwrap();
    assert_eq!(partial["partialSuccess"]["rejectedSpans"], "1");
    assert_eq!(h.queue.lock().unwrap().stats().unwrap().malformed_records, 1);

    let protobuf = post_traces(&h, "application/x-protobuf", vec![0u8, 1, 2]).await;
    assert_eq!(protobuf.status(), 200, "another client's protobuf traces are accepted and dropped");
    assert_eq!(post_traces(&h, "application/json", "{not json").await.status(), 400);
    assert_eq!(stats(&h), (3, 0, 0));
}

fn pin(h: &Harness, key: &str, value: &str) {
    h.queue.lock().unwrap().set_meta(key, value).unwrap();
}

fn pinned(h: &Harness, key: &str) -> Option<String> {
    h.queue.lock().unwrap().meta(key).unwrap()
}

#[tokio::test]
async fn configuration_cannot_redirect_a_pinned_queue() {
    let mock = Mock { installation: "inst-b".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, Some("inst-b")).await;
    pin(&h, "installation_id", "inst-a");
    export(&h, "claude-logs.json").await;
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("pinned to inst-a")), "{error}");
    assert!(mock.batches.lock().unwrap().is_empty(), "usage queued for inst-a never reaches inst-b");
}

#[tokio::test]
async fn a_configured_installation_is_persisted_as_the_pin() {
    let mock = Mock { installation: "inst-1".into(), device: "dev-1".into(), ..Mock::default() };
    let h = harness(mock, TOKEN, Some("inst-1")).await;
    sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap();
    assert_eq!(pinned(&h, "installation_id").as_deref(), Some("inst-1"), "removing the config later changes nothing");
    assert_eq!(pinned(&h, "device_id").as_deref(), Some("dev-1"));
}

#[tokio::test]
async fn a_new_device_cannot_redeliver_queued_events() {
    // A batch may have been committed as dev-1 with its acknowledgement lost; dev-2 would bill it again.
    let mock = Mock { installation: "inst-1".into(), device: "dev-2".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    pin(&h, "installation_id", "inst-1");
    pin(&h, "device_id", "dev-1");
    export(&h, "claude-logs.json").await;
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("device:rotate")), "{error}");
    assert!(mock.batches.lock().unwrap().is_empty());
    assert_eq!(stats(&h), (2, 0, 0), "events stay queued for the rotated dev-1 token");
}

#[tokio::test]
async fn a_drained_queue_may_adopt_a_new_device() {
    let mock = Mock { installation: "inst-1".into(), device: "dev-2".into(), ..Mock::default() };
    let h = harness(mock, TOKEN, None).await;
    pin(&h, "installation_id", "inst-1");
    pin(&h, "device_id", "dev-1");
    sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap();
    assert_eq!(pinned(&h, "device_id").as_deref(), Some("dev-2"));
}

#[tokio::test]
async fn a_token_file_being_replaced_is_retried_not_fatal() {
    let mock = Mock { installation: "inst-1".into(), ..Mock::default() };
    let h = harness(mock, TOKEN, None).await;
    std::fs::write(&h.server.token_file, "").unwrap();
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Transient(ref m) if m.contains("empty")), "{error}");
}

#[tokio::test]
async fn a_missing_token_file_waits_for_login() {
    let mock = Mock { installation: "inst-1".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    std::fs::remove_file(&h.server.token_file).unwrap();
    export(&h, "claude-logs.json").await;
    let error = sync_once(&reqwest::Client::new(), &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Transient(ref m) if m.contains("tokenmetry login")), "{error}");
    assert_eq!(stats(&h), (2, 0, 0));
}

#[tokio::test]
async fn switch_sends_everything_to_the_old_ledger_before_moving() {
    use tokenmetry::switch::{Moved, drain_and_rebind};
    let mock = Mock { installation: "inst-1".into(), device: "dev-1".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    export(&h, "claude-logs.json").await;
    export(&h, "codex-logs.json").await;
    let client = reqwest::Client::new();
    let moved = drain_and_rebind(&client, Some(&h.server), &h.queue, "http://new.example").await.unwrap();
    assert_eq!(moved, Moved::Rebound { sent: 3 });
    assert_eq!(mock.stored.lock().unwrap().len(), 3, "the old ledger got everything queued for it");
    assert_eq!(pinned(&h, "destination_url").as_deref(), Some("http://new.example"));
    assert_eq!((pinned(&h, "installation_id"), pinned(&h, "device_id")), (None, None));

    // An agent still running with the old config stops sending.
    export(&h, "claude-logs.json").await;
    let error = sync_once(&client, &h.server, &h.queue).await.unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("switched to http://new.example")), "{error}");
    assert_eq!(*mock.batches.lock().unwrap(), vec![3], "nothing more reached the old ledger");
    assert_eq!(
        drain_and_rebind(&client, Some(&h.server), &h.queue, "http://new.example").await.unwrap(),
        Moved::Already
    );
}

#[tokio::test]
async fn switch_refuses_while_events_wait_for_another_device() {
    use tokenmetry::switch::drain_and_rebind;
    let mock = Mock { installation: "inst-1".into(), device: "dev-2".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    pin(&h, "installation_id", "inst-1");
    pin(&h, "device_id", "dev-1");
    export(&h, "claude-logs.json").await;
    let error = drain_and_rebind(&reqwest::Client::new(), Some(&h.server), &h.queue, "http://new.example")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("nothing was switched") && error.contains("device:rotate"), "{error}");
    assert_eq!(pinned(&h, "destination_url"), None);
    assert_eq!(pinned(&h, "device_id").as_deref(), Some("dev-1"), "the pins are kept");
    assert_eq!(stats(&h), (2, 0, 0));
}

#[tokio::test]
async fn switch_without_a_destination_refuses_a_non_empty_queue() {
    use tokenmetry::switch::drain_and_rebind;
    let h = harness(Mock::default(), TOKEN, None).await;
    export(&h, "claude-logs.json").await;
    let error = drain_and_rebind(&reqwest::Client::new(), None, &h.queue, "http://new.example").await.unwrap_err();
    assert!(error.to_string().contains("nothing was switched"), "{error}");
    assert_eq!(pinned(&h, "destination_url"), None);
}

/// `tokenmetry switch` runs as its own process with its own connection to the queue file.
fn second_process(h: &Harness) -> SharedQueue {
    Arc::new(Mutex::new(Queue::open(&h.dir.path().join("queue.sqlite")).unwrap()))
}

fn spawn_sync(h: &Harness) -> tokio::task::JoinHandle<Result<SyncReport, SyncError>> {
    let (server, queue) = (h.server.clone(), h.queue.clone());
    tokio::spawn(async move { sync_once(&reqwest::Client::new(), &server, &queue).await })
}

#[tokio::test]
async fn an_identity_answered_after_a_switch_is_discarded() {
    use tokenmetry::switch::{Moved, drain_and_rebind};
    let gate = Gate::armed();
    let mock = Mock { installation: "inst-1".into(), device: "dev-1".into(), ..Mock::default() };
    let h = harness(Mock { identity_gate: Some(gate.clone()), ..mock.clone() }, TOKEN, None).await;
    let running = spawn_sync(&h);
    gate.entered.notified().await;

    // While the old agent waits for the old ledger's identity, switch moves the empty queue.
    let switched = drain_and_rebind(&reqwest::Client::new(), None, &second_process(&h), "http://new.example").await;
    assert_eq!(switched.unwrap(), Moved::Rebound { sent: 0 });
    export(&h, "claude-logs.json").await;
    gate.release.notify_one();

    let error = running.await.unwrap().unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("moved to http://new.example")), "{error}");
    assert!(mock.batches.lock().unwrap().is_empty(), "usage queued after the switch never reaches the old ledger");
    assert_eq!(pinned(&h, "destination_url").as_deref(), Some("http://new.example"));
    assert_eq!((pinned(&h, "installation_id"), pinned(&h, "device_id")), (None, None), "the old pins stay cleared");
    assert_eq!(stats(&h), (2, 0, 0));
}

#[tokio::test]
async fn a_batch_in_flight_during_a_switch_claims_nothing_afterwards() {
    use tokenmetry::switch::{Moved, drain_and_rebind};
    let gate = Gate::armed();
    let mock = Mock { installation: "inst-1".into(), device: "dev-1".into(), ..Mock::default() };
    let h = harness(Mock { ingest_gate: Some(gate.clone()), ..mock.clone() }, TOKEN, None).await;
    export(&h, "codex-logs.json").await;
    let running = spawn_sync(&h);
    gate.entered.notified().await;

    // Switch drains the same event to the old ledger itself, then rebinds the queue.
    let switched =
        drain_and_rebind(&reqwest::Client::new(), Some(&h.server), &second_process(&h), "http://new.example").await;
    assert_eq!(switched.unwrap(), Moved::Rebound { sent: 1 });
    export(&h, "claude-logs.json").await;
    gate.release.notify_one();

    let error = running.await.unwrap().unwrap_err();
    assert!(matches!(error, SyncError::Fatal(ref m) if m.contains("moved to http://new.example")), "{error}");
    assert_eq!(*mock.batches.lock().unwrap(), vec![1, 1], "only the event queued before the switch was sent");
    assert_eq!(mock.stored.lock().unwrap().len(), 1);
    assert_eq!(stats(&h), (2, 1, 0), "usage queued after the switch waits for the new ledger");
}

#[tokio::test]
async fn a_queue_locked_by_another_writer_is_retried_rather_than_stopping_sync() {
    let mock = Mock { installation: "inst-1".into(), ..Mock::default() };
    let h = harness(mock.clone(), TOKEN, None).await;
    assert_eq!(export(&h, "claude-logs.json").await.status(), 200);
    let other = rusqlite::Connection::open(h.dir.path().join("queue.sqlite")).unwrap();
    other.execute_batch("begin immediate").unwrap();

    let client = reqwest::Client::new();
    let locked = sync_once(&client, &h.server, &h.queue).await;
    assert!(matches!(locked, Err(SyncError::Transient(_))), "{locked:?}");

    other.execute_batch("commit").unwrap();
    assert!(sync_once(&client, &h.server, &h.queue).await.unwrap().synced > 0);
    assert_eq!(stats(&h).0, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_token_stays_fatal_when_the_queue_is_too_busy_to_record_it() {
    let gate = Gate::armed();
    let mock =
        Mock { installation: "inst-1".into(), ingest_gate: Some(gate.clone()), refuse_ingest: true, ..Mock::default() };
    let h = harness(mock, TOKEN, None).await;
    assert_eq!(export(&h, "claude-logs.json").await.status(), 200);
    let (server, queue) = (h.server.clone(), h.queue.clone());
    let sync = tokio::spawn(async move { sync_once(&reqwest::Client::new(), &server, &queue).await });

    // The batch is claimed and posted; the queue is locked before the server answers 403.
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("sync never posted the batch");
    let other = rusqlite::Connection::open(h.dir.path().join("queue.sqlite")).unwrap();
    other.execute_batch("begin immediate").unwrap();
    gate.release.notify_one();
    let result = sync.await.unwrap();
    other.execute_batch("commit").unwrap();

    assert!(matches!(result, Err(SyncError::Fatal(_))), "{result:?}");
}
