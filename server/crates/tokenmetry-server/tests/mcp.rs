use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use ledger_core::event::parse_batch;
use ledger_core::ids::{DeviceName, TenantId};
use ledger_core::time::Timestamp;
use ledger_store::sqlite::SqliteStore;
use ledger_store::{DeviceStore, Installation, NewDevice, UsageStore};
use serde_json::{Value, json};
use tokenmetry_server::tokens::{self, TokenKind};

fn server(db: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tokenmetry-server"));
    command.arg("--db").arg(db).arg("mcp");
    command
}

#[tokio::test]
async fn stdio_serves_reports_from_the_existing_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.sqlite3");
    let tenant = TenantId::parse("6f1c1a52-0c6b-4a8e-9a43-3c1f0f9e2d11").unwrap();
    let at = Timestamp::parse_rfc3339("2026-11-03T12:00:00Z").unwrap();
    let store =
        SqliteStore::open(&db, &Installation { id: tenant.clone(), organization_name: "Test".into() }, at).unwrap();
    let token = tokens::issue(TokenKind::Device).unwrap();
    let device = NewDevice {
        id: tokens::new_device_id().unwrap(),
        name: DeviceName::parse("test-device").unwrap(),
        token: token.digest,
    };
    store.enroll_device(&tenant, device, at).await.unwrap().unwrap();
    let device = store.device_for_token(token.digest).await.unwrap().unwrap();
    let batch = parse_batch(&json!({ "events": [{
        "eventId": "test:mcp",
        "source": "codex",
        "occurredAt": at,
        "receivedAt": at,
        "model": "gpt-6.1-sol",
        "sessionId": null,
        "projectId": "ledger",
        "attribution": "resource_attribute",
        "tokens": { "input": 11, "output": 22, "cacheRead": 0, "cacheWrite": 0, "reasoning": null },
        "reportedCostUsdMicros": 1234
    }] }))
    .unwrap();
    store.ingest(&device, &batch.events, at).await.unwrap();

    let mut child = server(&db).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let messages = [
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"usage_summary","arguments":{"from":"2026-11-03","to":"2026-11-04"}
        }}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"usage_daily","arguments":{"from":"2026-11-03","to":"2026-11-04"}
        }}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
            "name":"usage_daily","arguments":{"from":"2026-02-30","to":"2026-11-04"}
        }}),
    ];
    for message in messages {
        writeln!(stdin, "{message}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let replies: Vec<Value> =
        std::str::from_utf8(&output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["id"], "init");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "tokenmetry");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(replies[1]["result"]["tools"][0]["name"], "usage_summary");
    assert_eq!(replies[1]["result"]["tools"][1]["name"], "usage_daily");
    for reply in &replies[2..4] {
        let report = &reply["result"]["structuredContent"];
        assert_eq!(report["installationId"], tenant.as_str());
        assert_eq!(report["rows"][0]["projectId"], "ledger");
        assert_eq!(report["rows"][0]["inputTokens"], 11);
        assert_eq!(report["rows"][0]["reportedCostUsdMicros"], 1234);
    }
    assert_eq!(replies[4]["result"]["isError"], true);
}

#[test]
fn stdio_does_not_create_a_missing_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("missing.sqlite3");
    let output = server(&db).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!db.exists());
}
