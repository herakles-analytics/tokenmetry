//! Isolate tracing callsites from the parallel extraction tests.

use chrono::{TimeZone, Utc};
use std::sync::{Arc, Mutex};
use tokenmetry::otlp::{ExportLogsRequest, extract};

fn received() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 3, 10, 5, 0).unwrap()
}

fn usage_record(session: &str, complete: bool) -> String {
    let output = if complete { r#",{"key":"output_tokens","value":{"intValue":"10"}}"# } else { "" };
    format!(
        r#"{{"timeUnixNano":"1793700011000000000","attributes":[
        {{"key":"event.name","value":{{"stringValue":"claude_code.api_request"}}}},
        {{"key":"session.id","value":{{"stringValue":"{session}"}}}},
        {{"key":"model","value":{{"stringValue":"claude-opus-5-5"}}}},
        {{"key":"input_tokens","value":{{"intValue":"100"}}}}{output}]}}"#
    )
}

fn export_of(records: &[String]) -> ExportLogsRequest {
    serde_json::from_str(&format!(r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{}]}}]}}]}}"#, records.join(",")))
        .unwrap()
}

/// What `f` logs at WARN and above, captured by this test binary’s subscriber.
fn capture_warnings() -> impl Fn(&dyn Fn()) -> String {
    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    move |f| {
        f();
        String::from_utf8(std::mem::take(&mut *buffer.0.lock().unwrap())).unwrap()
    }
}

#[test]
fn only_an_ignored_header_with_usage_is_warned_about() {
    let warnings_during = capture_warnings();
    let warn_for = |request: &ExportLogsRequest| {
        warnings_during(&|| {
            extract(request, received(), &[], Some("other"));
        })
    };
    let prompt_only = export_of(&[
        r#"{"attributes":[{"key":"event.name","value":{"stringValue":"claude_code.user_prompt"}}]}"#.to_owned(),
    ]);
    assert_eq!(warn_for(&prompt_only), "", "an export without usage is not mixed");
    assert_eq!(warn_for(&export_of(&[usage_record("a", true)])), "", "one session uses the header");
    let mixed = warn_for(&export_of(&[usage_record("a", true), usage_record("b", true)]));
    assert!(mixed.contains("ignoring its launch-project header"), "got {mixed:?}");
    let no_header = warnings_during(&|| {
        extract(&export_of(&[usage_record("a", true), usage_record("b", true)]), received(), &[], None);
    });
    assert_eq!(no_header, "", "nothing is ignored without a header");
}
