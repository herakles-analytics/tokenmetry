mod common;

use chrono::{Days, Local, Utc};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokenmetry::codex_sessions::{CodexSessions, find_start_dir, uuid_v7_time};
use tokenmetry::event::Attribution;
use tokenmetry::otlp::{ExportLogsRequest, extract_with};
use tokenmetry::queue::Queue;
use tokenmetry::receiver::{self, ReceiverState, SharedQueue};

const ID: &str = "019a4d6e-2000-7d40-897c-2556431537a0";

fn meta_line(id: &str, cwd: &str) -> String {
    serde_json::json!({
        "type": "session_meta",
        "payload": { "id": id, "cwd": cwd, "originator": "T3 Code", "base_instructions": "x".repeat(30_000) }
    })
    .to_string()
}

/// Writes a rollout into the folder for `days_off` days after the id's start date in `zone`.
fn write_rollout(root: &Path, local: bool, days_off: i64, id: &str, first_line: &str) -> PathBuf {
    let time = uuid_v7_time(id).unwrap();
    let date = if local { time.with_timezone(&Local).date_naive() } else { time.date_naive() };
    let date = if days_off >= 0 {
        date.checked_add_days(Days::new(days_off as u64)).unwrap()
    } else {
        date.checked_sub_days(Days::new(-days_off as u64)).unwrap()
    };
    let dir = root.join(date.format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-2026-11-03T10-00-00-{id}.jsonl"));
    std::fs::write(&path, format!("{first_line}\n{{\"type\":\"turn_context\"}}\n")).unwrap();
    path
}

#[test]
fn finds_the_start_directory_on_the_encoded_day_or_next_to_it() {
    for days_off in [0, -1, 1] {
        let root = tempfile::tempdir().unwrap();
        write_rollout(root.path(), false, days_off, ID, &meta_line(ID, "/src/acme/web"));
        assert_eq!(find_start_dir(root.path(), ID, Utc), Some(PathBuf::from("/src/acme/web")), "{days_off}");
    }
    let root = tempfile::tempdir().unwrap();
    write_rollout(root.path(), false, 2, ID, &meta_line(ID, "/src/acme/web"));
    assert_eq!(find_start_dir(root.path(), ID, Utc), None, "two days away is not searched");
}

#[test]
fn only_this_conversations_session_meta_with_an_absolute_cwd_counts() {
    let other = "019a4d6e-2000-7d40-897c-000000000000";
    let cases = [
        meta_line(other, "/src/acme"),
        meta_line(ID, "relative/dir"),
        r#"{"type":"turn_context","payload":{"id":"019a4d6e-2000-7d40-897c-2556431537a0","cwd":"/src/acme"}}"#.into(),
        "not json".to_string(),
        format!(
            r#"{{"type":"session_meta","payload":{{"id":"{ID}","cwd":"/src/acme","pad":"{}"}}}}"#,
            "x".repeat(1 << 20)
        ),
    ];
    for first_line in cases {
        let root = tempfile::tempdir().unwrap();
        write_rollout(root.path(), false, 0, ID, &first_line);
        assert_eq!(find_start_dir(root.path(), ID, Utc), None, "{}", &first_line[..first_line.len().min(80)]);
    }
}

#[test]
fn ids_without_a_v7_time_are_not_looked_up() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(find_start_dir(root.path(), "conv-9", Utc), None);
    assert_eq!(find_start_dir(root.path(), "019a4d6e-2000-4d40-897c-2556431537a0", Utc), None);
}

/// The Codex fixture with `extra` attributes added to its usage record.
fn codex_export(extra: &[(&str, &str)]) -> ExportLogsRequest {
    let mut export: serde_json::Value = serde_json::from_str(&common::fixture("codex-logs.json")).unwrap();
    let attributes =
        export["resource_logs"][0]["scope_logs"][0]["log_records"][1]["attributes"].as_array_mut().unwrap();
    for (key, value) in extra {
        attributes.push(
            serde_json::json!({ "key": key, "value": serde_json::from_str::<serde_json::Value>(value).unwrap() }),
        );
    }
    serde_json::from_value(export).unwrap()
}

fn placed(request: &ExportLogsRequest, start_dir: &str) -> (Option<String>, Attribution) {
    let dir = PathBuf::from(start_dir);
    let extraction =
        extract_with(request, Utc::now(), &common::projects(), None, |id| (id == "conv-9").then(|| dir.clone()));
    let event = extraction.events.into_iter().next().unwrap();
    (event.project_id, event.attribution)
}

#[test]
fn the_session_directory_places_only_codex_events_without_workspace_data() {
    let billing = (Some("acme-billing".to_string()), Attribution::WorkspacePath);
    let unallocated = (None, Attribution::Unallocated);
    assert_eq!(placed(&codex_export(&[]), "/src/acme/billing/api"), billing);
    assert_eq!(placed(&codex_export(&[]), "/tmp/scratch"), unallocated, "outside every root");
    let unknown = ("project.id", r#"{"stringValue":"Not A Project"}"#);
    assert_eq!(placed(&codex_export(&[unknown]), "/src/acme/billing"), billing, "a malformed name is ignored");
    let explicit = ("project.id", r#"{"stringValue":"other"}"#);
    assert_eq!(
        placed(&codex_export(&[explicit]), "/src/acme/billing"),
        (Some("other".to_string()), Attribution::ResourceAttribute)
    );
    for paths in [
        r#"{"arrayValue":{"values":[{"stringValue":"/src/acme"},{"stringValue":"/src/other"}]}}"#,
        r#"{"stringValue":"/tmp/unconfigured"}"#,
        r#"{"arrayValue":{"values":[{"intValue":"1"}]}}"#,
        "null",
    ] {
        let request = codex_export(&[("workspace.host_paths", paths)]);
        assert_eq!(placed(&request, "/src/acme/billing"), unallocated, "deliberately unresolved: {paths}");
    }
}

#[test]
fn claude_events_never_use_a_session_directory() {
    let request: ExportLogsRequest = serde_json::from_str(
        r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"timeUnixNano":"1793700011000000000","attributes":[
        {"key":"event.name","value":{"stringValue":"claude_code.api_request"}},
        {"key":"session.id","value":{"stringValue":"conv-9"}},
        {"key":"model","value":{"stringValue":"claude-opus-5-5"}},
        {"key":"input_tokens","value":{"intValue":"100"}},
        {"key":"output_tokens","value":{"intValue":"10"}}]}]}]}]}"#,
    )
    .unwrap();
    assert_eq!(placed(&request, "/src/other"), (None, Attribution::Unallocated));
}

#[test]
fn a_rollout_written_after_a_miss_is_found_and_then_remembered() {
    let root = tempfile::tempdir().unwrap();
    let sessions = CodexSessions::new(root.path().to_path_buf());
    assert_eq!(sessions.start_dir(ID), None);
    let path = write_rollout(root.path(), true, 0, ID, &meta_line(ID, "/src/acme"));
    assert_eq!(sessions.start_dir(ID), Some(PathBuf::from("/src/acme")));
    std::fs::remove_file(path).unwrap();
    assert_eq!(sessions.start_dir(ID), Some(PathBuf::from("/src/acme")), "served from memory");
}

#[tokio::test]
async fn a_host_started_codex_session_is_attributed_through_its_rollout() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    write_rollout(&sessions, true, 0, ID, &meta_line(ID, "/src/acme/billing"));
    let queue: SharedQueue = Arc::new(Mutex::new(Queue::open(&dir.path().join("queue.sqlite")).unwrap()));
    let state = ReceiverState {
        queue: queue.clone(),
        projects: Arc::new(common::projects()),
        received: Arc::new(tokio::sync::Notify::new()),
        codex_sessions: Some(Arc::new(CodexSessions::new(sessions))),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, receiver::router(state, None)).await.unwrap() });

    let body = common::fixture("codex-logs.json").replace("\"conv-9\"", &format!("\"{ID}\""));
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/logs"))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let pending = queue.lock().unwrap().pending(10).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].payload["projectId"], "acme-billing");
    assert_eq!(pending[0].payload["attribution"], "workspace_path");
    assert_eq!(pending[0].payload["sessionId"], ID);
}
