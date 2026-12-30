//! The HTTP contract, driven through the router without a socket.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use ledger_core::ids::{DeviceName, TenantId};
use ledger_core::time::Timestamp;
use ledger_store::sqlite::SqliteStore;
use ledger_store::{DeviceStore, Installation, NewDevice, ReadTokenStore};
use serde_json::{Value, json};
use tokenmetry_server::tokens::{self, TokenKind};
use tokenmetry_server::{AppState, ReadAccess, roll_up_once, router};
use tower::ServiceExt;

const TENANT: &str = "6f1c1a52-0c6b-4a8e-9a43-3c1f0f9e2d11";
/// The default bind, 127.0.0.1:8788.
const LOOPBACK: ReadAccess = ReadAccess::LoopbackOpen { port: 8788 };

fn now() -> Timestamp {
    Timestamp::parse_rfc3339("2026-11-05T12:00:00Z").unwrap()
}

struct Server {
    app: Router,
    store: SqliteStore,
}

async fn server(access: ReadAccess) -> Server {
    let installation = Installation { id: TenantId::parse(TENANT).unwrap(), organization_name: "Acme".to_owned() };
    let store = SqliteStore::open_in_memory(&installation, now()).unwrap();
    let state = AppState::new(store.clone(), access, Arc::new(|| Some(now()))).await.unwrap();
    Server { app: router(state), store }
}

impl Server {
    async fn device(&self, name: &str) -> String {
        let token = tokens::issue(TokenKind::Device).unwrap();
        let device = NewDevice {
            id: tokens::new_device_id().unwrap(),
            name: DeviceName::parse(name).unwrap(),
            token: token.digest,
        };
        self.store.enroll_device(&tenant(), device, now()).await.unwrap().unwrap();
        token.secret
    }

    async fn read_token(&self, name: &str) -> String {
        let token = tokens::issue(TokenKind::Read).unwrap();
        let name = DeviceName::parse(name).unwrap();
        self.store.create_read_token(&tenant(), &name, token.digest, now()).await.unwrap().unwrap();
        token.secret
    }

    async fn call(&self, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let (status, _, body) = self.raw(method, uri, token, body.map(|body| body.to_string())).await;
        (status, if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() })
    }

    async fn raw(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<String>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        self.send(method, uri, token, body, &[]).await
    }

    /// A request as a local client sends it: `Host` names the bound loopback port, and a
    /// change has a JSON body type. `headers` replace those defaults; `None` drops one.
    async fn send(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<String>,
        headers: &[(&str, Option<&str>)],
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let changes = method != Method::GET;
        let mut request = Request::builder().method(method).uri(uri);
        let mut defaults = vec![("host", Some("127.0.0.1:8788"))];
        if changes || body.is_some() {
            defaults.push(("content-type", Some("application/json")));
        }
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let chosen = defaults.into_iter().filter(|(name, _)| headers.iter().all(|(other, _)| other != name));
        for (name, value) in chosen.chain(headers.iter().copied()) {
            if let Some(value) = value {
                request = request.header(name, value);
            }
        }
        let request = request.body(body.map_or_else(Body::empty, Body::from));
        let response = self.app.clone().oneshot(request.unwrap()).await.unwrap();
        let (parts, body) = response.into_parts();
        (parts.status, parts.headers, body.collect().await.unwrap().to_bytes().to_vec())
    }

    async fn status(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, Option<&str>)],
    ) -> StatusCode {
        self.send(method, uri, None, body.map(|body| body.to_string()), headers).await.0
    }
}

fn tenant() -> TenantId {
    TenantId::parse(TENANT).unwrap()
}

#[tokio::test]
async fn dashboard_is_embedded_but_reports_keep_their_read_boundary() {
    let server = server(ReadAccess::TokenRequired).await;
    for (path, mime) in [
        ("/", "text/html"),
        ("/usage", "text/html"),
        ("/llms.txt", "text/plain"),
        ("/dashboard/app.js", "text/javascript"),
        ("/dashboard/model.js", "text/javascript"),
        ("/dashboard/theme.js", "text/javascript"),
        ("/dashboard/styles.css", "text/css"),
    ] {
        let (status, headers, body) = server.raw(Method::GET, path, None, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(headers["content-type"].to_str().unwrap().starts_with(mime));
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        let policy = headers["content-security-policy"].to_str().unwrap();
        assert!(policy.contains("default-src 'none'"));
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(!policy.contains("unsafe-inline"));
        assert!(!body.is_empty());
        assert!(!String::from_utf8_lossy(&body).contains(TENANT));
    }
    for path in ["/dashboard/../Cargo.toml", "/dashboard/app.ts", "/dashboard/unknown.js"] {
        assert_eq!(server.raw(Method::GET, path, None, None).await.0, StatusCode::NOT_FOUND);
    }
    let path = format!("/api/v1/reports/breakdown?{RANGE}");
    assert_eq!(server.call(Method::GET, &path, None, None).await.0, StatusCode::UNAUTHORIZED);
    let read = server.read_token("dashboard").await;
    assert_eq!(server.call(Method::GET, &path, Some(&read), None).await.0, StatusCode::OK);
    let name = DeviceName::parse("dashboard").unwrap();
    server.store.revoke_read_token(&tenant(), &name, now()).await.unwrap().unwrap();
    assert_eq!(server.call(Method::GET, &path, Some(&read), None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dashboard_reports_refuse_another_installations_read_token() {
    let first = server(ReadAccess::TokenRequired).await;
    let second_installation = Installation {
        id: TenantId::parse("a5d50bf3-317a-472e-9fd8-50a27d933eb9").unwrap(),
        organization_name: "Other".to_owned(),
    };
    let store = SqliteStore::open_in_memory(&second_installation, now()).unwrap();
    let state = AppState::new(store.clone(), ReadAccess::TokenRequired, Arc::new(|| Some(now()))).await.unwrap();
    let second = Server { app: router(state), store };
    let token = first.read_token("first-dashboard").await;
    for report in ["breakdown", "sessions"] {
        let path = format!("/api/v1/reports/{report}?{RANGE}");
        assert_eq!(first.call(Method::GET, &path, Some(&token), None).await.0, StatusCode::OK);
        assert_eq!(second.call(Method::GET, &path, Some(&token), None).await.0, StatusCode::UNAUTHORIZED);
    }
}

fn event(id: &str, occurred_at: &str) -> Value {
    json!({
        "eventId": id,
        "source": "claude_code",
        "occurredAt": occurred_at,
        "receivedAt": occurred_at,
        "sessionId": "sess-1",
        "model": "claude-opus-5-5",
        "projectId": "acme-web",
        "attribution": "resource_attribute",
        "tokens": { "input": 10, "output": 20, "cacheRead": 300, "cacheWrite": 40, "reasoning": null },
        "reportedCostUsdMicros": 1234
    })
}

const RANGE: &str = "from=2026-11-03T00:00:00.000Z&to=2026-11-06T00:00:00.000Z";

#[tokio::test]
async fn health_answers_no_content_and_responses_are_not_cached() {
    let server = server(LOOPBACK).await;
    let (status, headers, body) = server.raw(Method::GET, "/health", None, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn a_device_sees_the_installation_it_pins() {
    let server = server(LOOPBACK).await;
    let token = server.device("laptop").await;
    assert_eq!(server.call(Method::GET, "/api/v1/installation", None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        server.call(Method::GET, "/api/v1/installation", Some("aul_dev_unknown"), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = server.call(Method::GET, "/api/v1/installation", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["installationId"], TENANT);
    assert_eq!(body["organizationName"], "Acme");
    assert!(TenantId::parse(body["deviceId"].as_str().unwrap()).is_some());
}

#[tokio::test]
async fn ingest_acknowledges_after_commit_and_is_idempotent() {
    let server = server(LOOPBACK).await;
    let token = server.device("laptop").await;
    let batch =
        json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z"), event("e:2", "2026-11-04T11:00:00.000Z")] });

    let (status, body) = server.call(Method::POST, "/api/v1/ingest", Some(&token), Some(batch.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "installationId": TENANT, "acknowledged": ["e:1", "e:2"], "duplicates": 0 }));

    let (status, body) = server.call(Method::POST, "/api/v1/ingest", Some(&token), Some(batch)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["acknowledged"], json!(["e:1", "e:2"]));
    assert_eq!(body["duplicates"], 2);

    let (_, report) = server.call(Method::GET, &format!("/api/v1/reports/usage?{RANGE}"), None, None).await;
    let events: i64 = report["rows"].as_array().unwrap().iter().map(|row| row["events"].as_i64().unwrap()).sum();
    assert_eq!(events, 2);
}

#[tokio::test]
async fn ingest_refuses_without_quoting_what_was_sent() {
    let server = server(LOOPBACK).await;
    let token = server.device("laptop").await;
    let batch = json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z")] });
    assert_eq!(
        server.call(Method::POST, "/api/v1/ingest", None, Some(batch)).await.0,
        StatusCode::UNAUTHORIZED,
        "authentication comes before parsing"
    );

    let (status, _, body) =
        server.raw(Method::POST, "/api/v1/ingest", Some(&token), Some("{\"events\": [secret-text".into())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("invalid_json") && !body.contains("secret-text"), "{body}");

    let mut bad = event("e:2", "2026-11-04T10:00:00.000Z");
    bad["occurredAt"] = json!("/Users/someone/private project");
    let (status, body) = server
        .call(
            Method::POST,
            "/api/v1/ingest",
            Some(&token),
            Some(json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z"), bad] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({ "error": "invalid_batch", "message": "events[1].occurredAt is invalid" }));

    let (_, report) = server.call(Method::GET, &format!("/api/v1/reports/usage?{RANGE}"), None, None).await;
    assert_eq!(report["rows"], json!([]), "a refused batch stores nothing");
}

#[tokio::test]
async fn a_revoked_device_can_no_longer_deliver() {
    let server = server(LOOPBACK).await;
    let token = server.device("laptop").await;
    let (_, devices) = server.call(Method::GET, "/api/v1/devices", None, None).await;
    let id = devices[0]["id"].as_str().unwrap().to_owned();
    let (status, revoked) = server.call(Method::POST, &format!("/api/v1/devices/{id}/revoke"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revoked["revokedAt"], "2026-11-05T12:00:00.000Z");
    let batch = json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z")] });
    assert_eq!(
        server.call(Method::POST, "/api/v1/ingest", Some(&token), Some(batch)).await.0,
        StatusCode::UNAUTHORIZED
    );

    let (status, issued) = server.call(Method::POST, &format!("/api/v1/devices/{id}/token"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(issued["device"]["id"], id.as_str(), "a new token keeps the device id");
    assert_eq!(issued["device"]["revokedAt"], Value::Null);
    let fresh = issued["token"].as_str().unwrap();
    assert!(fresh.starts_with("aul_dev_"));
    let batch = json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z")] });
    assert_eq!(server.call(Method::POST, "/api/v1/ingest", Some(fresh), Some(batch)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn reports_use_the_typescript_wrappers() {
    let server = server(LOOPBACK).await;
    let token = server.device("laptop").await;
    let batch = json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z")] });
    server.call(Method::POST, "/api/v1/ingest", Some(&token), Some(batch)).await;

    let (status, usage) = server.call(Method::GET, &format!("/api/v1/reports/usage?{RANGE}"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(usage["installationId"], TENANT);
    assert_eq!(usage["from"], "2026-11-03T00:00:00.000Z");
    assert_eq!(usage["to"], "2026-11-06T00:00:00.000Z");
    assert_eq!(usage["rows"][0]["projectId"], "acme-web");

    for path in ["breakdown", "daily"] {
        let (status, report) = server.call(Method::GET, &format!("/api/v1/reports/{path}?{RANGE}"), None, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(report["rows"].as_array().unwrap().len(), 1, "{path}");
        assert_eq!(report["projects"], json!([]), "{path}");
    }

    let (status, sessions) = server.call(Method::GET, &format!("/api/v1/reports/sessions?{RANGE}"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sessions["sessions"], 1);
    assert_eq!(sessions["withoutCompany"], 1);
    assert_eq!(sessions["countedFrom"], Value::Null);
    assert!(sessions.get("body").is_none(), "counts are flattened into the wrapper");

    let (status, prices) = server.call(Method::GET, "/api/v1/prices", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(prices.as_array().is_some_and(|prices| !prices.is_empty()));
}

#[tokio::test]
async fn report_ranges_are_checked() {
    let server = server(LOOPBACK).await;
    for query in [
        "",
        "from=2026-11-03T00:00:00Z",
        "from=yesterday&to=2026-11-06T00:00:00Z",
        "from=2026-11-06T00:00:00Z&to=2026-11-03T00:00:00Z",
        "from=2026-11-06T00:00:00Z&to=2026-11-06T00:00:00Z",
    ] {
        let (status, body) = server.call(Method::GET, &format!("/api/v1/reports/usage?{query}"), None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(body["error"], "invalid_query", "{query}");
        assert!(!body.to_string().contains("yesterday"));
    }
}

#[tokio::test]
async fn away_from_loopback_every_read_needs_a_read_token_and_nothing_writes() {
    let server = server(ReadAccess::TokenRequired).await;
    let device = server.device("laptop").await;
    let read = server.read_token("dashboard").await;
    let usage = format!("/api/v1/reports/usage?{RANGE}");

    assert_eq!(server.call(Method::GET, &usage, None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(server.call(Method::GET, &usage, Some(&device), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(server.call(Method::GET, &usage, Some(&read), None).await.0, StatusCode::OK);
    for path in ["/api/v1/prices", "/api/v1/projects", "/api/v1/devices"] {
        assert_eq!(server.call(Method::GET, path, None, None).await.0, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(server.call(Method::GET, path, Some(&read), None).await.0, StatusCode::OK, "{path}");
    }

    let project = json!({ "name": "Acme web", "company": null, "repositories": [] });
    assert_eq!(
        server.call(Method::PUT, "/api/v1/projects/acme-web", Some(&read), Some(project)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server.call(Method::POST, "/api/v1/devices", Some(&read), Some(json!({ "name": "other" }))).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server.call(Method::POST, "/api/v1/devices", None, Some(json!({ "name": "other" }))).await.0,
        StatusCode::UNAUTHORIZED
    );

    let name = DeviceName::parse("dashboard").unwrap();
    server.store.revoke_read_token(&tenant(), &name, now()).await.unwrap().unwrap();
    assert_eq!(server.call(Method::GET, &usage, Some(&read), None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn on_loopback_a_present_token_must_still_be_valid() {
    let server = server(LOOPBACK).await;
    let device = server.device("laptop").await;
    let read = server.read_token("dashboard").await;
    assert_eq!(server.call(Method::GET, "/api/v1/projects", Some(&device), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(server.call(Method::GET, "/api/v1/projects", Some(&read), None).await.0, StatusCode::OK);
    let project = json!({ "name": "Acme web", "company": null, "repositories": [] });
    assert_eq!(
        server.call(Method::PUT, "/api/v1/projects/acme-web", Some(&read), Some(project)).await.0,
        StatusCode::FORBIDDEN,
        "a read token never writes, even on loopback"
    );
}

#[tokio::test]
async fn the_local_operator_manages_projects_and_devices() {
    let server = server(LOOPBACK).await;
    let project = json!({ "name": "Acme web", "company": "Acme", "repositories": ["https://github.com/acme/web"] });
    let (status, saved) = server.call(Method::PUT, "/api/v1/projects/acme-web", None, Some(project)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        saved,
        json!({ "id": "acme-web", "name": "Acme web", "company": "Acme", "repositories": ["https://github.com/acme/web"] })
    );
    let (_, projects) = server.call(Method::GET, "/api/v1/projects", None, None).await;
    assert_eq!(projects, json!([saved]));

    let bad = json!({ "name": "", "company": null, "repositories": [] });
    let (status, body) = server.call(Method::PUT, "/api/v1/projects/acme-web", None, Some(bad)).await;
    assert_eq!((status, body["message"].as_str()), (StatusCode::BAD_REQUEST, Some("name is invalid")));
    let (status, _) = server.call(Method::PUT, "/api/v1/projects/acme-web", None, Some(json!({ "name": 3 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, issued) = server.call(Method::POST, "/api/v1/devices", None, Some(json!({ "name": "laptop" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(issued["device"]["name"], "laptop");
    assert_eq!(issued["device"]["lastUsageDay"], Value::Null);
    let token = issued["token"].as_str().unwrap();
    assert_eq!(server.call(Method::GET, "/api/v1/installation", Some(token), None).await.0, StatusCode::OK);
    assert_eq!(
        server.call(Method::POST, "/api/v1/devices", None, Some(json!({ "name": "laptop" }))).await.0,
        StatusCode::CONFLICT
    );

    let (_, devices) = server.call(Method::GET, "/api/v1/devices", None, None).await;
    assert_eq!(devices.as_array().unwrap().len(), 1);
    assert!(devices.to_string().find("aul_dev_").is_none(), "tokens are never listed");

    let unknown = "/api/v1/devices/0b0e8a4e-5d7c-4f3b-9a1e-2c3d4e5f6a7b/token";
    assert_eq!(server.call(Method::POST, unknown, None, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        server.call(Method::POST, "/api/v1/devices/not-a-uuid/revoke", None, None).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn retention_rolls_old_raw_events_into_daily_totals() {
    let server = server(LOOPBACK).await;
    let token = server.device("laptop").await;
    let batch =
        json!({ "events": [event("old", "2026-10-01T10:00:00.000Z"), event("new", "2026-11-04T10:00:00.000Z")] });
    server.call(Method::POST, "/api/v1/ingest", Some(&token), Some(batch.clone())).await;

    assert_eq!(roll_up_once(&server.store, now(), 0).await.unwrap(), None, "zero days keeps raw events");
    let outcome = roll_up_once(&server.store, now(), 30).await.unwrap().unwrap();
    assert_eq!(outcome.events, 1);

    let (_, body) = server.call(Method::POST, "/api/v1/ingest", Some(&token), Some(batch)).await;
    assert_eq!(body["duplicates"], 2, "a rolled-up id is still a duplicate");
    let range = "from=2026-09-01T00:00:00Z&to=2026-11-06T00:00:00Z";
    let (_, report) = server.call(Method::GET, &format!("/api/v1/reports/usage?{range}"), None, None).await;
    let events: i64 = report["rows"].as_array().unwrap().iter().map(|row| row["events"].as_i64().unwrap()).sum();
    assert_eq!(events, 2, "rollup preserves totals");
}

// ---- Loopback browser protection --------------------------------------------------------

const DEVICES: &str = "/api/v1/devices";

async fn device_count(server: &Server) -> usize {
    let (_, devices) = server.call(Method::GET, DEVICES, None, None).await;
    devices.as_array().unwrap().len()
}

fn new_device(name: &str) -> Option<Value> {
    Some(json!({ "name": name }))
}

#[tokio::test]
async fn on_loopback_a_tokenless_request_must_name_the_local_host_and_port() {
    let server = server(LOOPBACK).await;
    for host in [
        Some("rebound.example:8788"),
        Some("rebound.example"),
        Some("127.0.0.1:9999"),
        Some("localhost"),
        Some("localhost.:8788"),
        Some("localhost:8788.rebound.example"),
        Some("127.0.0.1:+8788"),
        Some("127.0.0.1:"),
        Some("[::1]"),
        Some("[::2]:8788"),
        Some("::1:8788"),
        Some("user@localhost:8788"),
        None,
    ] {
        let headers = [("host", host)];
        assert_eq!(server.status(Method::GET, DEVICES, None, &headers).await, StatusCode::FORBIDDEN, "{host:?}");
        assert_eq!(
            server.status(Method::POST, DEVICES, new_device("rebound"), &headers).await,
            StatusCode::FORBIDDEN,
            "{host:?}"
        );
    }
    assert_eq!(device_count(&server).await, 0, "no refused request enrolled a device");

    for (index, host) in ["127.0.0.1:8788", "localhost:8788", "LocalHost:8788", "[::1]:8788"].into_iter().enumerate() {
        let headers = [("host", Some(host))];
        assert_eq!(server.status(Method::GET, DEVICES, None, &headers).await, StatusCode::OK, "{host}");
        let name = format!("local-{index}");
        assert_eq!(server.status(Method::POST, DEVICES, new_device(&name), &headers).await, StatusCode::OK, "{host}");
    }
}

#[tokio::test]
async fn on_loopback_a_change_from_another_origin_is_refused() {
    let server = server(LOOPBACK).await;
    for origin in [
        "http://attacker.example",
        "null",
        "https://localhost:8788",
        "http://localhost:3000",
        "http://localhost",
        "http://localhost:8788/",
        "http://127.0.0.1:8788.attacker.example",
    ] {
        let headers = [("origin", Some(origin))];
        assert_eq!(
            server.status(Method::POST, DEVICES, new_device("cross"), &headers).await,
            StatusCode::FORBIDDEN,
            "{origin}"
        );
        let project = Some(json!({ "name": "Acme web", "company": null, "repositories": [] }));
        assert_eq!(
            server.status(Method::PUT, "/api/v1/projects/acme-web", project, &headers).await,
            StatusCode::FORBIDDEN,
            "{origin}"
        );
    }
    assert_eq!(device_count(&server).await, 0);
    let (_, projects) = server.call(Method::GET, "/api/v1/projects", None, None).await;
    assert_eq!(projects, json!([]));

    for (index, origin) in
        ["http://localhost:8788", "http://127.0.0.1:8788", "http://[::1]:8788"].into_iter().enumerate()
    {
        let name = format!("same-origin-{index}");
        let headers = [("origin", Some(origin))];
        assert_eq!(server.status(Method::POST, DEVICES, new_device(&name), &headers).await, StatusCode::OK, "{origin}");
    }
    assert_eq!(server.status(Method::POST, DEVICES, new_device("no-origin"), &[]).await, StatusCode::OK);
}

#[tokio::test]
async fn on_loopback_only_a_same_origin_or_direct_fetch_is_the_operator() {
    let server = server(LOOPBACK).await;
    for site in ["cross-site", "same-site", "Cross-Site", "unknown"] {
        let headers = [("sec-fetch-site", Some(site))];
        assert_eq!(server.status(Method::GET, DEVICES, None, &headers).await, StatusCode::FORBIDDEN, "{site}");
        assert_eq!(
            server.status(Method::POST, DEVICES, new_device("fetched"), &headers).await,
            StatusCode::FORBIDDEN,
            "{site}"
        );
    }
    assert_eq!(device_count(&server).await, 0);
    for (index, site) in ["same-origin", "none"].into_iter().enumerate() {
        let headers = [("sec-fetch-site", Some(site)), ("origin", Some("http://localhost:8788"))];
        let name = format!("fetched-{index}");
        assert_eq!(server.status(Method::POST, DEVICES, new_device(&name), &headers).await, StatusCode::OK, "{site}");
    }
}

#[tokio::test]
async fn on_loopback_a_change_needs_a_json_body_type() {
    let server = server(LOOPBACK).await;
    server.device("laptop").await;
    let (_, devices) = server.call(Method::GET, DEVICES, None, None).await;
    let id = devices[0]["id"].as_str().unwrap().to_owned();
    let revoke = format!("/api/v1/devices/{id}/revoke");
    let reissue = format!("/api/v1/devices/{id}/token");
    for content_type in
        [Some("text/plain"), Some("application/x-www-form-urlencoded"), Some("multipart/form-data"), None]
    {
        let headers = [("content-type", content_type)];
        let enroll = server.send(Method::POST, DEVICES, None, Some(r#"{"name":"simple"}"#.into()), &headers).await;
        assert_eq!(enroll.0, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{content_type:?}");
        assert_eq!(serde_json::from_slice::<Value>(&enroll.2).unwrap(), json!({ "error": "unsupported_media_type" }));
        for path in [&revoke, &reissue] {
            assert_eq!(
                server.status(Method::POST, path, None, &headers).await,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{path} {content_type:?}"
            );
        }
    }
    let (_, devices) = server.call(Method::GET, DEVICES, None, None).await;
    assert_eq!(devices.as_array().unwrap().len(), 1, "no simple request enrolled a device");
    assert_eq!(devices[0]["revokedAt"], Value::Null, "no simple request revoked one");

    let headers = [("content-type", Some("Application/JSON; charset=utf-8"))];
    assert_eq!(server.status(Method::POST, &revoke, None, &headers).await, StatusCode::OK);
}

#[tokio::test]
async fn a_token_needs_no_local_host_origin_or_fetch_site() {
    let foreign = [
        ("host", Some("ledger.example.com")),
        ("origin", Some("https://dashboard.example.com")),
        ("sec-fetch-site", Some("cross-site")),
    ];
    for access in [LOOPBACK, ReadAccess::TokenRequired] {
        let server = server(access).await;
        let read = server.read_token("dashboard").await;
        let device = server.device("laptop").await;
        let usage = format!("/api/v1/reports/usage?{RANGE}");
        assert_eq!(server.send(Method::GET, &usage, Some(&read), None, &foreign).await.0, StatusCode::OK, "{access:?}");
        let batch = json!({ "events": [event("e:1", "2026-11-04T10:00:00.000Z")] }).to_string();
        assert_eq!(
            server.send(Method::POST, "/api/v1/ingest", Some(&device), Some(batch), &foreign).await.0,
            StatusCode::OK,
            "{access:?}"
        );
        assert_eq!(
            server.send(Method::GET, &usage, None, None, &foreign).await.0,
            match access {
                ReadAccess::TokenRequired => StatusCode::UNAUTHORIZED,
                ReadAccess::LoopbackOpen { .. } => StatusCode::FORBIDDEN,
            }
        );
    }
}
