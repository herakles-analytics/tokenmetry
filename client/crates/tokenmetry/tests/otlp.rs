mod common;

use chrono::{TimeZone, Utc};
use tokenmetry::event::{Attribution, Source};
use tokenmetry::otlp::{
    CODEX_TOKEN_COUNTS, ExportLogsRequest, ExportTraceRequest, HeaderScope, Problem, Rejection, extract,
    extract_traces, header_scope,
};

fn parse(name: &str) -> ExportLogsRequest {
    serde_json::from_str(&common::fixture(name)).unwrap()
}

fn received() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 3, 10, 5, 0).unwrap()
}

#[test]
fn claude_api_requests_become_usage_events() {
    let extraction = extract(&parse("claude-logs.json"), received(), &common::projects(), None);
    assert_eq!(extraction.malformed(), 1, "the record without input_tokens is counted, not guessed");
    assert_eq!(extraction.events.len(), 2);

    let tagged = &extraction.events[0];
    assert_eq!(tagged.event_id, "claude:req:req_011CAbc");
    assert_eq!(tagged.source, Source::ClaudeCode);
    assert_eq!(tagged.occurred_at, "2026-11-03T10:00:01.000Z");
    assert_eq!(tagged.received_at, "2026-11-03T10:05:00.000Z");
    assert_eq!(tagged.session_id.as_deref(), Some("sess-1"));
    assert_eq!(tagged.model, "claude-opus-5-5");
    assert_eq!(
        (tagged.project_id.as_deref(), tagged.attribution),
        (Some("acme-web"), Attribution::ResourceAttribute),
        "the explicit resource attribute wins over the workspace path"
    );
    assert_eq!((tagged.tokens.input, tagged.tokens.output), (120, 800));
    assert_eq!((tagged.tokens.cache_read, tagged.tokens.cache_write, tagged.tokens.reasoning), (40000, 2000, None));
    assert_eq!(tagged.reported_cost_usd_micros, Some(42500));

    let by_path = &extraction.events[1];
    assert!(by_path.event_id.starts_with("claude:h:"));
    assert_eq!(by_path.occurred_at, "2026-11-03T10:00:03.000Z", "falls back to the record timestamp");
    assert_eq!(
        (by_path.project_id.as_deref(), by_path.attribution),
        (Some("acme-billing"), Attribution::WorkspacePath)
    );
    assert_eq!(by_path.reported_cost_usd_micros, Some(1500));
}

#[test]
fn codex_completed_responses_separate_cached_input() {
    let extraction = extract(&parse("codex-logs.json"), received(), &common::projects(), None);
    assert_eq!(extraction.malformed(), 0);
    let [event] = extraction.events.as_slice() else { panic!("expected one event") };
    assert_eq!(event.source, Source::Codex);
    assert!(event.event_id.starts_with("codex:h:"));
    assert_eq!(event.session_id.as_deref(), Some("conv-9"));
    assert_eq!(event.model, "gpt-6.1-sol");
    assert_eq!((event.tokens.input, event.tokens.cache_read), (904, 4096));
    assert_eq!((event.tokens.output, event.tokens.reasoning), (300, Some(120)));
    assert_eq!((event.project_id.as_deref(), event.attribution), (None, Attribution::Unallocated));
    assert_eq!(event.reported_cost_usd_micros, None);
}

#[test]
fn gemini_api_responses_separate_cached_input_and_count_thoughts_as_output() {
    let extraction = extract(&parse("gemini-logs.json"), received(), &common::projects(), None);
    assert_eq!(extraction.malformed(), 0, "requests and operation details are not usage records");
    let [main, router] = extraction.events.as_slice() else { panic!("expected two events") };

    assert_eq!(main.source, Source::GeminiCli);
    assert!(main.event_id.starts_with("gemini:h:"));
    assert_eq!(main.occurred_at, "2026-11-03T10:00:24.000Z");
    assert_eq!(main.session_id.as_deref(), Some("gsess-1"));
    assert_eq!(main.model, "gemini-3-pro");
    assert_eq!((main.tokens.input, main.tokens.cache_read, main.tokens.cache_write), (4030, 8000, 0));
    assert_eq!((main.tokens.output, main.tokens.reasoning), (650, Some(250)));
    assert_eq!(main.labels.query_source.as_deref(), Some("main"));
    assert_eq!((main.project_id.as_deref(), main.attribution), (None, Attribution::Unallocated));
    assert_eq!(main.reported_cost_usd_micros, None);

    assert_eq!(router.model, "gemini-3-flash");
    assert_eq!((router.tokens.input, router.tokens.output, router.tokens.reasoning), (900, 12, Some(0)));
    assert_eq!(router.labels.query_source.as_deref(), Some("utility_router"));
    assert_ne!(main.event_id, router.event_id, "two responses to one prompt stay two events");

    let later =
        extract(&parse("gemini-logs.json"), received() + chrono::Duration::minutes(3), &common::projects(), None);
    assert_eq!(later.events[0].event_id, main.event_id, "a re-export keeps the id");
}

fn gemini(overrides: &[(&str, &str)]) -> ExportLogsRequest {
    let base = [
        ("event.name", r#"{"stringValue":"gemini_cli.api_response"}"#),
        ("model", r#"{"stringValue":"gemini-3-pro"}"#),
        ("input_token_count", r#"{"intValue":"100"}"#),
        ("output_token_count", r#"{"intValue":"10"}"#),
    ];
    let attributes: Vec<(&str, &str)> = base
        .iter()
        .filter(|(key, _)| !overrides.iter().any(|(k, _)| k == key))
        .chain(overrides.iter())
        .copied()
        .collect();
    single_record(&attributes)
}

#[test]
fn gemini_records_are_validated_like_the_other_clients() {
    use Problem::{Invalid, Missing};
    assert_eq!(outcome(&gemini(&[])), (1, 0));
    assert_eq!(outcome(&gemini(&[("cached_content_token_count", r#"{"intValue":"100"}"#)])), (1, 0), "all cached");
    let cases = [
        (gemini(&[("input_token_count", "null")]), ("input_token_count", Missing)),
        (gemini(&[("output_token_count", r#"{"stringValue":"lots"}"#)]), ("output_token_count", Invalid)),
        (gemini(&[("cached_content_token_count", r#"{"intValue":"101"}"#)]), ("cached_content_token_count", Invalid)),
        (gemini(&[("cached_content_token_count", "null")]), ("cached_content_token_count", Invalid)),
        (gemini(&[("thoughts_token_count", r#"{"intValue":"-1"}"#)]), ("thoughts_token_count", Invalid)),
        (gemini(&[("tool_token_count", r#"{"doubleValue":1.5}"#)]), ("tool_token_count", Invalid)),
        (gemini(&[("model", "null")]), ("model", Missing)),
    ];
    for (request, (field, problem)) in cases {
        assert_eq!(rejection(&request), Some((Source::GeminiCli, field, problem)), "{field}");
    }
    let unusable_role = gemini(&[("role", r#"{"stringValue":"main agent; rm -rf /"}"#)]);
    let extraction = extract(&unusable_role, received(), &common::projects(), None);
    assert_eq!(extraction.events.len(), 1, "an unusable label is dropped, the usage kept");
    assert_eq!(extraction.events[0].labels.query_source, None);
}

fn gemini_id(overrides: &[(&str, &str)]) -> String {
    let extraction = extract(&gemini(overrides), received(), &common::projects(), None);
    let [event] = extraction.events.as_slice() else { panic!("expected one event") };
    event.event_id.clone()
}

#[test]
fn gemini_ids_follow_the_request_not_its_content() {
    let base = gemini_id(&[("role", r#"{"stringValue":"main"}"#)]);
    let other_content = gemini_id(&[
        ("role", r#"{"stringValue":"main"}"#),
        ("user.email", r#"{"stringValue":"someone@example.com"}"#),
        ("response_text", r#"{"stringValue":"SECRET PROMPT TEXT"}"#),
    ]);
    assert_eq!(base, other_content, "the e-mail address and response text are not part of the id");
    let router = gemini_id(&[("role", r#"{"stringValue":"utility_router"}"#)]);
    let flash = gemini_id(&[("role", r#"{"stringValue":"main"}"#), ("model", r#"{"stringValue":"gemini-3-flash"}"#)]);
    assert_ne!(base, router, "same instant and counts, another role");
    assert_ne!(base, flash, "same instant and counts, another model");
}

#[test]
fn gemini_errors_and_requests_are_not_usage() {
    for name in ["gemini_cli.api_error", "gemini_cli.api_request", "gen_ai.client.inference.operation.details"] {
        let event = format!(r#"{{"stringValue":"{name}"}}"#);
        let request = single_record(&[
            ("event.name", &event),
            ("model", r#"{"stringValue":"gemini-3-pro"}"#),
            ("error.message", r#"{"stringValue":"quota exceeded"}"#),
            ("input_token_count", r#"{"intValue":"100"}"#),
        ]);
        assert_eq!(outcome(&request), (0, 0), "{name}");
    }
}

#[test]
fn gemini_counter_overflow_is_rejected() {
    let max = format!(r#"{{"intValue":"{}"}}"#, u64::MAX);
    let one = r#"{"intValue":"1"}"#;
    assert_eq!(
        rejection(&gemini(&[("input_token_count", &max), ("tool_token_count", one)])),
        Some((Source::GeminiCli, "tool_token_count", Problem::Invalid))
    );
    assert_eq!(
        rejection(&gemini(&[("output_token_count", &max), ("thoughts_token_count", one)])),
        Some((Source::GeminiCli, "thoughts_token_count", Problem::Invalid))
    );
}

#[test]
fn re_exported_records_keep_their_ids() {
    let first = extract(&parse("codex-logs.json"), received(), &common::projects(), None);
    let later =
        extract(&parse("codex-logs.json"), received() + chrono::Duration::minutes(3), &common::projects(), None);
    assert_eq!(first.events[0].event_id, later.events[0].event_id);
}

#[test]
fn serialized_events_contain_no_record_content() {
    for name in ["claude-logs.json", "codex-logs.json", "gemini-logs.json"] {
        let extraction = extract(&parse(name), received(), &common::projects(), None);
        let json = serde_json::to_string(&extraction.events).unwrap();
        for leaked in ["SECRET PROMPT TEXT", "someone@example.com", "/src/"] {
            assert!(!json.contains(leaked), "{name} leaked {leaked}");
        }
    }
}

#[test]
fn gemini_content_sent_without_prompt_logging_is_dropped() {
    let request = gemini(&[
        ("gen_ai.system_instructions", r#"{"stringValue":"SECRET SYSTEM PROMPT"}"#),
        ("gen_ai.input.messages", r#"{"stringValue":"[{\"role\":\"user\",\"parts\":\"SECRET INPUT\"}]"}"#),
        ("gen_ai.output.messages", r#"{"stringValue":"SECRET OUTPUT"}"#),
    ]);
    let extraction = extract(&request, received(), &[], None);
    assert_eq!(extraction.events.len(), 1, "the usage is still recorded");
    let json = serde_json::to_string(&extraction.events).unwrap();
    for leaked in ["SECRET SYSTEM PROMPT", "SECRET INPUT", "SECRET OUTPUT"] {
        assert!(!json.contains(leaked), "leaked {leaked}");
    }
}

#[test]
fn unrelated_exports_yield_nothing() {
    let request: ExportLogsRequest = serde_json::from_str(r#"{"resourceLogs":[]}"#).unwrap();
    assert_eq!(extract(&request, received(), &[], None).events.len(), 0);
    let empty: ExportLogsRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(extract(&empty, received(), &[], None).events.len(), 0);
}

/// One log record with the given attributes, each `(key, OTLP AnyValue JSON)`.
fn single_record(attributes: &[(&str, &str)]) -> ExportLogsRequest {
    let attributes: Vec<String> =
        attributes.iter().map(|(key, value)| format!(r#"{{"key":"{key}","value":{value}}}"#)).collect();
    serde_json::from_str(&format!(
        r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{"timeUnixNano":"1793700011000000000","attributes":[{}]}}]}}]}}]}}"#,
        attributes.join(",")
    ))
    .unwrap()
}

fn codex(overrides: &[(&str, &str)]) -> ExportLogsRequest {
    let base = [
        ("event.name", r#"{"stringValue":"codex.sse_event"}"#),
        ("event.kind", r#"{"stringValue":"response.completed"}"#),
        ("model", r#"{"stringValue":"gpt-6.1-sol"}"#),
        ("input_token_count", r#"{"intValue":"100"}"#),
        ("output_token_count", r#"{"intValue":"10"}"#),
    ];
    let attributes: Vec<(&str, &str)> = base
        .iter()
        .filter(|(key, _)| !overrides.iter().any(|(k, _)| k == key))
        .chain(overrides.iter())
        .copied()
        .collect();
    single_record(&attributes)
}

fn claude(overrides: &[(&str, &str)]) -> ExportLogsRequest {
    let base = [
        ("event.name", r#"{"stringValue":"claude_code.api_request"}"#),
        ("model", r#"{"stringValue":"claude-opus-5-5"}"#),
        ("input_tokens", r#"{"intValue":"100"}"#),
        ("output_tokens", r#"{"intValue":"10"}"#),
    ];
    let attributes: Vec<(&str, &str)> = base
        .iter()
        .filter(|(key, _)| !overrides.iter().any(|(k, _)| k == key))
        .chain(overrides.iter())
        .copied()
        .collect();
    single_record(&attributes)
}

fn outcome(request: &ExportLogsRequest) -> (usize, usize) {
    let extraction = extract(request, received(), &common::projects(), None);
    (extraction.events.len(), extraction.malformed())
}

#[test]
fn well_formed_minimal_records_are_accepted() {
    assert_eq!(outcome(&codex(&[])), (1, 0));
    assert_eq!(outcome(&claude(&[])), (1, 0));
    assert_eq!(outcome(&codex(&[("cached_token_count", r#"{"intValue":"100"}"#)])), (1, 0), "all input cached");
}

#[test]
fn codex_cache_larger_than_input_is_rejected_not_clamped() {
    assert_eq!(outcome(&codex(&[("cached_token_count", r#"{"intValue":"200"}"#)])), (0, 1));
}

#[test]
fn present_but_invalid_counters_reject_the_record() {
    let invalid = [r#"{"intValue":"-5"}"#, r#"{"doubleValue":1.5}"#, r#"{"stringValue":"lots"}"#, r#"{}"#];
    for value in invalid {
        assert_eq!(outcome(&codex(&[("cached_token_count", value)])), (0, 1), "codex cache {value}");
        assert_eq!(outcome(&codex(&[("reasoning_token_count", value)])), (0, 1), "codex reasoning {value}");
        assert_eq!(outcome(&codex(&[("input_token_count", value)])), (0, 1), "codex input {value}");
        assert_eq!(outcome(&claude(&[("cache_read_tokens", value)])), (0, 1), "claude cache read {value}");
        assert_eq!(outcome(&claude(&[("cache_creation_tokens", value)])), (0, 1), "claude cache write {value}");
        assert_eq!(outcome(&claude(&[("output_tokens", value)])), (0, 1), "claude output {value}");
    }
    assert_eq!(outcome(&claude(&[("cost_usd", r#"{"doubleValue":-0.01}"#)])), (0, 1), "negative cost");
    assert_eq!(outcome(&claude(&[("cost_usd", r#"{"stringValue":"free"}"#)])), (0, 1), "non-numeric cost");
}

#[test]
fn null_or_omitted_counter_values_reject_the_record() {
    for value in ["null", r#"{"intValue":null}"#] {
        assert_eq!(outcome(&codex(&[("cached_token_count", value)])), (0, 1), "codex cache {value}");
        assert_eq!(outcome(&codex(&[("reasoning_token_count", value)])), (0, 1), "codex reasoning {value}");
        assert_eq!(outcome(&claude(&[("cache_read_tokens", value)])), (0, 1), "claude cache read {value}");
        assert_eq!(outcome(&claude(&[("cost_usd", value)])), (0, 1), "claude cost {value}");
    }
    let omitted: ExportLogsRequest = serde_json::from_str(
        r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"timeUnixNano":"1793700011000000000","attributes":[
            {"key":"event.name","value":{"stringValue":"codex.sse_event"}},
            {"key":"event.kind","value":{"stringValue":"response.completed"}},
            {"key":"model","value":{"stringValue":"gpt-6.1-sol"}},
            {"key":"input_token_count","value":{"intValue":"100"}},
            {"key":"output_token_count","value":{"intValue":"10"}},
            {"key":"cached_token_count"}]}]}]}]}"#,
    )
    .unwrap();
    assert_eq!(outcome(&omitted), (0, 1), "a key without a value is present, not absent");
}

/// Codex's report of a response that never completed: the websocket limit cut the stream
/// and Codex retried. It names the error and carries no token counts.
fn codex_failure(extra: &[(&str, &str)]) -> ExportLogsRequest {
    let base = [
        ("event.name", r#"{"stringValue":"codex.sse_event"}"#),
        ("event.kind", r#"{"stringValue":"response.completed"}"#),
        ("model", r#"{"stringValue":"gpt-6.1-sol"}"#),
        ("error.message", r#"{"stringValue":"stream disconnected before completion"}"#),
    ];
    single_record(&base.iter().chain(extra).copied().collect::<Vec<_>>())
}

#[test]
fn codex_reports_of_responses_that_never_completed_are_not_usage() {
    let failure = codex_failure(&[]);
    assert_eq!(outcome(&failure), (0, 0));
    assert_eq!(header_scope(&failure), HeaderScope::NoUsage);
}

#[test]
fn only_an_error_without_any_token_count_marks_a_failure_report() {
    let counted = codex_failure(&[
        ("input_token_count", r#"{"intValue":"100"}"#),
        ("output_token_count", r#"{"intValue":"10"}"#),
    ]);
    assert_eq!(outcome(&counted), (1, 0), "an error beside full counts is still usage");
    for key in CODEX_TOKEN_COUNTS {
        for value in [r#"{"intValue":"10"}"#, "null"] {
            let request = codex_failure(&[(key, value)]);
            let (field, problem) = match (key, value) {
                ("input_token_count", "null") => ("input_token_count", Problem::Missing),
                ("input_token_count", _) => ("output_token_count", Problem::Missing),
                _ => ("input_token_count", Problem::Missing),
            };
            assert_eq!(rejection(&request), Some((Source::Codex, field, problem)), "{key} = {value}");
        }
    }
    let empty_error = codex(&[("input_token_count", "null"), ("error.message", r#"{"stringValue":""}"#)]);
    assert_eq!(rejection(&empty_error), Some((Source::Codex, "input_token_count", Problem::Missing)));
}

#[test]
fn codex_sse_timing_records_do_not_count_as_usage() {
    let completed = [
        ("event.name", r#"{"stringValue":"codex.sse_event"}"#),
        ("event.kind", r#"{"stringValue":"response.completed"}"#),
        ("model", r#"{"stringValue":"gpt-6.1-sol"}"#),
        ("duration_ms", r#"{"stringValue":"123"}"#),
    ];
    let timing = single_record(&completed);
    assert_eq!(outcome(&timing), (0, 0));
    assert_eq!(header_scope(&timing), HeaderScope::NoUsage);

    for key in CODEX_TOKEN_COUNTS {
        let incomplete = single_record(&[completed.as_slice(), &[(key, "null")]].concat());
        assert_eq!(
            rejection(&incomplete),
            Some((Source::Codex, "input_token_count", Problem::Missing)),
            "{key} is present"
        );
    }
}

#[test]
fn a_codex_record_without_counts_or_error_is_still_rejected() {
    let silent = single_record(&[
        ("event.name", r#"{"stringValue":"codex.sse_event"}"#),
        ("event.kind", r#"{"stringValue":"response.completed"}"#),
        ("model", r#"{"stringValue":"gpt-6.1-sol"}"#),
    ]);
    assert_eq!(rejection(&silent), Some((Source::Codex, "input_token_count", Problem::Missing)));
}

fn rejection(request: &ExportLogsRequest) -> Option<(Source, &'static str, Problem)> {
    match extract(request, received(), &common::projects(), None).rejected.as_slice() {
        [] => None,
        [Rejection { source, field, problem }] => Some((*source, *field, *problem)),
        more => panic!("expected one rejection, got {more:?}"),
    }
}

#[test]
fn rejections_name_the_source_field_and_problem_without_values() {
    use Problem::{Invalid, Missing};
    use Source::{ClaudeCode, Codex};
    let cases = [
        (codex(&[("input_token_count", "null")]), (Codex, "input_token_count", Missing)),
        (codex(&[("output_token_count", r#"{"stringValue":"lots"}"#)]), (Codex, "output_token_count", Invalid)),
        (codex(&[("cached_token_count", r#"{"intValue":"200"}"#)]), (Codex, "cached_token_count", Invalid)),
        (codex(&[("reasoning_token_count", "null")]), (Codex, "reasoning_token_count", Invalid)),
        (codex(&[("model", r#"{"stringValue":""}"#)]), (Codex, "model", Invalid)),
        (codex(&[("model", r#"{"doubleValue":1.5}"#)]), (Codex, "model", Invalid)),
        (codex(&[("model", "null")]), (Codex, "model", Missing)),
        (claude(&[("input_tokens", r#"{"intValue":"-5"}"#)]), (ClaudeCode, "input_tokens", Invalid)),
        (
            claude(&[("cache_creation_tokens", r#"{"doubleValue":1.5}"#)]),
            (ClaudeCode, "cache_creation_tokens", Invalid),
        ),
        (claude(&[("cost_usd", r#"{"stringValue":"free"}"#)]), (ClaudeCode, "cost_usd", Invalid)),
        (claude(&[("cost_usd_micros", r#"{"intValue":"-1"}"#)]), (ClaudeCode, "cost_usd_micros", Invalid)),
    ];
    for (request, expected) in cases {
        assert_eq!(rejection(&request), Some(expected));
    }
    let long_model = format!(r#"{{"stringValue":"{}"}}"#, "x".repeat(201));
    assert_eq!(rejection(&claude(&[("model", &long_model)])), Some((ClaudeCode, "model", Invalid)));
    let without_model: ExportLogsRequest = serde_json::from_str(
        r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"timeUnixNano":"1793700011000000000","attributes":[
            {"key":"event.name","value":{"stringValue":"claude_code.api_request"}},
            {"key":"input_tokens","value":{"intValue":"100"}},
            {"key":"output_tokens","value":{"intValue":"10"}}]}]}]}]}"#,
    )
    .unwrap();
    assert_eq!(rejection(&without_model), Some((ClaudeCode, "model", Missing)));
}

#[test]
fn a_record_without_any_timestamp_is_rejected_under_event_timestamp() {
    let record = |timestamp: &str| -> ExportLogsRequest {
        serde_json::from_str(&format!(
            r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{"attributes":[
                {{"key":"event.name","value":{{"stringValue":"codex.sse_event"}}}},
                {{"key":"event.kind","value":{{"stringValue":"response.completed"}}}},
                {{"key":"model","value":{{"stringValue":"gpt-6.1-sol"}}}},
                {{"key":"input_token_count","value":{{"intValue":"100"}}}},
                {{"key":"output_token_count","value":{{"intValue":"10"}}}}{timestamp}]}}]}}]}}]}}"#
        ))
        .unwrap()
    };
    assert_eq!(rejection(&record("")), Some((Source::Codex, "event.timestamp", Problem::Missing)));
    let unparsable = r#",{"key":"event.timestamp","value":{"stringValue":"yesterday"}}"#;
    assert_eq!(rejection(&record(unparsable)), Some((Source::Codex, "event.timestamp", Problem::Invalid)));
    let not_text = r#",{"key":"event.timestamp","value":{"doubleValue":1.5}}"#;
    assert_eq!(rejection(&record(not_text)), Some((Source::Codex, "event.timestamp", Problem::Invalid)));
    let null = r#",{"key":"event.timestamp","value":null}"#;
    assert_eq!(rejection(&record(null)), Some((Source::Codex, "event.timestamp", Problem::Missing)));
    let valid = r#",{"key":"event.timestamp","value":{"stringValue":"2026-11-03T10:00:01Z"}}"#;
    assert_eq!(rejection(&record(valid)), None);
}

#[test]
fn an_invalid_record_value_overrides_a_valid_resource_value() {
    let request: ExportLogsRequest = serde_json::from_str(
        r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"cached_token_count","value":{"intValue":"40"}}]},
            "scopeLogs":[{"logRecords":[{"timeUnixNano":"1793700011000000000","attributes":[
            {"key":"event.name","value":{"stringValue":"codex.sse_event"}},
            {"key":"event.kind","value":{"stringValue":"response.completed"}},
            {"key":"model","value":{"stringValue":"gpt-6.1-sol"}},
            {"key":"input_token_count","value":{"intValue":"100"}},
            {"key":"output_token_count","value":{"intValue":"10"}},
            {"key":"cached_token_count","value":null}]}]}]}]}"#,
    )
    .unwrap();
    assert_eq!(outcome(&request), (0, 1), "the record's null is not replaced by the resource's 40");
}

fn header_attribution(request: &ExportLogsRequest) -> Vec<(Option<String>, Attribution)> {
    extract(request, received(), &common::projects(), Some("other"))
        .events
        .into_iter()
        .map(|event| (event.project_id, event.attribution))
        .collect()
}

#[test]
fn the_launch_header_applies_only_when_paths_are_absent() {
    let charged = (Some("other".to_string()), Attribution::WorkspacePath);
    let unallocated = (None, Attribution::Unallocated);
    let session = ("session.id", r#"{"stringValue":"sess-1"}"#);
    assert_eq!(header_attribution(&claude(&[session])), vec![charged.clone()]);
    let empty = ("workspace.host_paths", r#"{"arrayValue":{"values":[]}}"#);
    assert_eq!(header_attribution(&claude(&[session, empty])), vec![charged], "an empty list reports nothing");
    for malformed in [
        r#"{"stringValue":"[broken"}"#,
        r#"{"stringValue":"[1, 2]"}"#,
        r#"{"arrayValue":{"values":[{"intValue":"1"}]}}"#,
        r#"{"arrayValue":{"values":[{"stringValue":"/src/other"},{"intValue":"1"}]}}"#,
        r#"{"intValue":"7"}"#,
    ] {
        let request = claude(&[session, ("workspace.host_paths", malformed)]);
        assert_eq!(header_attribution(&request), vec![unallocated.clone()], "{malformed}");
    }
}

#[test]
fn null_or_omitted_paths_do_not_let_the_header_stand_in() {
    let unallocated = (None, Attribution::Unallocated);
    let session = ("session.id", r#"{"stringValue":"sess-1"}"#);
    let null = claude(&[session, ("workspace.host_paths", "null")]);
    assert_eq!(header_attribution(&null), vec![unallocated.clone()], "a null value is present");
    let request = |record_paths: &str| -> ExportLogsRequest {
        serde_json::from_str(&format!(
            r#"{{"resourceLogs":[{{"resource":{{"attributes":[
            {{"key":"workspace.host_paths","value":{{"stringValue":"/src/acme"}}}}]}},
            "scopeLogs":[{{"logRecords":[{{"timeUnixNano":"1793700011000000000","attributes":[
            {{"key":"event.name","value":{{"stringValue":"claude_code.api_request"}}}},
            {{"key":"session.id","value":{{"stringValue":"sess-1"}}}},
            {{"key":"model","value":{{"stringValue":"claude-opus-5-5"}}}},
            {{"key":"input_tokens","value":{{"intValue":"100"}}}},
            {{"key":"output_tokens","value":{{"intValue":"10"}}}}{record_paths}]}}]}}]}}]}}"#
        ))
        .unwrap()
    };
    assert_eq!(header_attribution(&request("")), vec![(Some("acme-web".into()), Attribution::WorkspacePath)]);
    let omitted = request(r#",{"key":"workspace.host_paths"}"#);
    assert_eq!(header_attribution(&omitted), vec![unallocated.clone()], "an omitted value is present");
    let overridden = request(r#",{"key":"workspace.host_paths","value":null}"#);
    assert_eq!(header_attribution(&overridden), vec![unallocated], "the record's null overrides the resource's path");
}

/// A Claude `api_request` record for `session`; `output_tokens` is omitted when `!complete`.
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

#[test]
fn the_launch_header_is_ignored_for_mixed_or_unidentified_sessions() {
    let record = |session: &str| usage_record(session, true);
    let export = |records: &[String]| export_of(records);
    let charged = (Some("other".to_string()), Attribution::WorkspacePath);
    let unallocated = (None, Attribution::Unallocated);
    assert_eq!(header_attribution(&export(&[record("a"), record("a")])), vec![charged.clone(), charged]);
    assert_eq!(
        header_attribution(&export(&[record("a"), record("b")])),
        vec![unallocated.clone(), unallocated.clone()]
    );
    assert_eq!(header_attribution(&claude(&[])), vec![unallocated], "no session id, no proof of one process");
    assert_eq!(header_scope(&export(&[record("a"), record("a")])), HeaderScope::OneSession);
    assert_eq!(header_scope(&export(&[record("a"), record("b")])), HeaderScope::Ambiguous);
    assert_eq!(header_scope(&claude(&[])), HeaderScope::Ambiguous);
}

#[test]
fn exports_without_usage_records_are_not_reported_as_mixed() {
    let prompt_only = single_record(&[
        ("event.name", r#"{"stringValue":"claude_code.user_prompt"}"#),
        ("session.id", r#"{"stringValue":"a"}"#),
    ]);
    assert_eq!(header_scope(&prompt_only), HeaderScope::NoUsage, "nothing to attribute, nothing to warn about");
    assert!(header_attribution(&prompt_only).is_empty());
    let empty: ExportLogsRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(header_scope(&empty), HeaderScope::NoUsage);
}

#[test]
fn a_malformed_record_from_another_session_still_blocks_the_header() {
    let request = export_of(&[usage_record("a", true), usage_record("b", false)]);
    assert_eq!(header_scope(&request), HeaderScope::Ambiguous);
    let extraction = extract(&request, received(), &common::projects(), Some("other"));
    assert_eq!(extraction.malformed(), 1);
    let attribution: Vec<_> =
        extraction.events.into_iter().map(|event| (event.project_id, event.attribution)).collect();
    assert_eq!(attribution, vec![(None, Attribution::Unallocated)]);
}

fn only_event(request: &ExportLogsRequest) -> tokenmetry::event::UsageEvent {
    let extraction = extract(request, received(), &common::projects(), None);
    let [event] = extraction.events.as_slice() else { panic!("expected one event, got {extraction:?}") };
    event.clone()
}

#[test]
fn claude_request_labels_are_carried_and_serialized_in_camel_case() {
    let event = only_event(&claude(&[
        ("effort", r#"{"stringValue":"xhigh"}"#),
        ("skill.name", r#"{"stringValue":"code-review"}"#),
        ("agent.name", r#"{"stringValue":"reviewer"}"#),
        ("query_source", r#"{"stringValue":"agent:custom"}"#),
    ]));
    assert_eq!(event.labels.effort.as_deref(), Some("xhigh"));
    assert_eq!(event.labels.skill.as_deref(), Some("code-review"));
    assert_eq!(event.labels.agent.as_deref(), Some("reviewer"));
    assert_eq!(event.labels.query_source.as_deref(), Some("agent:custom"));
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["querySource"], "agent:custom");
    assert_eq!(json["skill"], "code-review");
}

#[test]
fn codex_reports_only_its_reasoning_effort() {
    let event = only_event(&codex(&[
        ("model_reasoning_effort", r#"{"stringValue":"high"}"#),
        ("skill.name", r#"{"stringValue":"ignored"}"#),
    ]));
    assert_eq!(event.labels.effort.as_deref(), Some("high"));
    assert_eq!((event.labels.skill, event.labels.agent, event.labels.query_source), (None, None, None));
}

#[test]
fn absent_empty_or_oversized_labels_are_omitted_without_rejecting_the_record() {
    let long = format!(r#"{{"stringValue":"{}"}}"#, "x".repeat(101));
    let long: &'static str = Box::leak(long.into_boxed_str());
    let event = only_event(&claude(&[("effort", r#"{"stringValue":"  "}"#), ("skill.name", long)]));
    assert_eq!(event.labels, tokenmetry::event::Labels::default());
    let json = serde_json::to_value(&event).unwrap();
    for key in ["effort", "skill", "agent", "querySource"] {
        assert!(json.get(key).is_none(), "{key} should be omitted");
    }
}

#[test]
fn labels_that_could_carry_paths_prompts_or_addresses_are_dropped_but_the_usage_is_kept() {
    let unsafe_values = [
        r#"{"stringValue":"/private/customer/repository"}"#,
        r#"{"stringValue":"fix the login bug for acme"}"#,
        r#"{"stringValue":"someone@example.com"}"#,
        r#"{"stringValue":"skill\nname"}"#,
        r#"{"stringValue":"..\\secrets"}"#,
        r#"{"stringValue":"a..b"}"#,
        r#"{"stringValue":"-flag"}"#,
        r#"{"stringValue":" code-review"}"#,
        r#"{"stringValue":"code-review\n"}"#,
    ];
    for value in unsafe_values {
        let event = only_event(&claude(&[
            ("effort", value),
            ("skill.name", value),
            ("agent.name", value),
            ("query_source", value),
        ]));
        // only_event already requires the usage event itself to survive.
        assert_eq!(event.labels, tokenmetry::event::Labels::default(), "{value} should be dropped");
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains("customer") && !serialized.contains("login"), "{value} leaked");
    }
}

#[test]
fn effort_must_be_one_lowercase_word() {
    for (value, expected) in
        [("max", Some("max")), ("High", None), ("high effort", None), ("x-high", None), (" high", None)]
    {
        let raw = format!(r#"{{"stringValue":"{value}"}}"#);
        let event = only_event(&codex(&[("model_reasoning_effort", Box::leak(raw.into_boxed_str()))]));
        assert_eq!(event.labels.effort.as_deref(), expected, "{value}");
    }
}

fn traces(json: &str) -> ExportTraceRequest {
    serde_json::from_str(json).unwrap()
}

#[test]
fn copilot_chat_spans_become_usage_events_once_per_request() {
    let request = traces(&common::fixture("copilot-traces.json"));
    let extraction = extract_traces(&request, received(), &common::projects());
    assert_eq!(extraction.malformed(), 0, "agent, tool, cancelled and other-provider spans are not usage records");
    let [main, second, placed] = extraction.events.as_slice() else {
        panic!("expected three events, got {:?}", extraction.events)
    };

    assert_eq!(main.source, Source::Copilot);
    assert_eq!(main.event_id, "copilot:resp:chatcmpl-Cx1a2B3c");
    assert_eq!(main.occurred_at, "2026-11-03T10:00:24.000Z");
    assert_eq!(main.session_id.as_deref(), Some("conv-1"));
    assert_eq!(main.model, "gpt-5.2-2026-10-01", "the answering model wins over the requested one");
    assert_eq!((main.tokens.input, main.tokens.cache_read, main.tokens.cache_write), (3500, 8000, 500));
    assert_eq!((main.tokens.output, main.tokens.reasoning), (700, Some(300)));
    assert_eq!(main.labels.agent.as_deref(), Some("editAgent"));
    assert_eq!((main.project_id.as_deref(), main.attribution), (None, Attribution::Unallocated));
    assert_eq!(main.reported_cost_usd_micros, None, "Copilot's billing unit is not dollars");

    assert_eq!(second.model, "claude-sonnet-4.5");
    assert!(second.event_id.starts_with("copilot:h:"), "{}", second.event_id);
    assert_eq!((second.tokens.input, second.tokens.output, second.tokens.reasoning), (500, 20, Some(0)));

    assert_eq!((placed.project_id.as_deref(), placed.attribution), (Some("acme-web"), Attribution::ResourceAttribute));

    let later = extract_traces(&request, received() + chrono::Duration::minutes(3), &common::projects());
    assert_eq!(later.events[1].event_id, second.event_id, "a re-export keeps the hashed id");
}

#[test]
fn copilot_events_contain_no_span_content() {
    let extraction = extract_traces(&traces(&common::fixture("copilot-traces.json")), received(), &common::projects());
    let json = serde_json::to_string(&extraction.events).unwrap();
    for leaked in [
        "SECRET PROMPT TEXT",
        "SECRET OUTPUT",
        "someone@example.com",
        "/src/",
        "private-repo",
        "secret-branch",
        "read_file",
        "4200000",
    ] {
        assert!(!json.contains(leaked), "leaked {leaked}");
    }
}

/// One Copilot `chat` span with the given attributes, each `(key, OTLP AnyValue JSON)`.
/// One Copilot `chat` span; an override with an empty value removes that attribute.
fn copilot(overrides: &[(&str, &str)]) -> ExportTraceRequest {
    let base = [
        ("gen_ai.operation.name", r#"{"stringValue":"chat"}"#),
        ("gen_ai.provider.name", r#"{"stringValue":"github"}"#),
        ("gen_ai.request.model", r#"{"stringValue":"gpt-5.2"}"#),
        ("gen_ai.usage.input_tokens", r#"{"intValue":"100"}"#),
        ("gen_ai.usage.output_tokens", r#"{"intValue":"10"}"#),
    ];
    let attributes: Vec<String> = base
        .iter()
        .filter(|(key, _)| !overrides.iter().any(|(k, _)| k == key))
        .chain(overrides.iter().filter(|(_, value)| !value.is_empty()))
        .map(|(key, value)| format!(r#"{{"key":"{key}","value":{value}}}"#))
        .collect();
    traces(&format!(
        r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"traceId":"t1","spanId":"s1","endTimeUnixNano":"1793700011000000000","attributes":[{}]}}]}}]}}]}}"#,
        attributes.join(",")
    ))
}

fn trace_rejection(request: &ExportTraceRequest) -> Option<(Source, &'static str, Problem)> {
    match extract_traces(request, received(), &common::projects()).rejected.as_slice() {
        [] => None,
        [Rejection { source, field, problem }] => Some((*source, *field, *problem)),
        more => panic!("expected one rejection, got {more:?}"),
    }
}

#[test]
fn copilot_spans_are_validated_like_the_other_clients() {
    use Problem::{Invalid, Missing};
    let accepted = extract_traces(&copilot(&[]), received(), &common::projects());
    assert_eq!((accepted.events.len(), accepted.malformed()), (1, 0));
    let all_cached = copilot(&[("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"100"}"#)]);
    assert_eq!(trace_rejection(&all_cached), None, "a fully cached prompt is valid");
    let cases = [
        (copilot(&[("gen_ai.usage.input_tokens", "null")]), ("gen_ai.usage.input_tokens", Missing)),
        (
            copilot(&[("gen_ai.usage.output_tokens", r#"{"stringValue":"lots"}"#)]),
            ("gen_ai.usage.output_tokens", Invalid),
        ),
        (copilot(&[("gen_ai.usage.input_tokens", r#"{"intValue":"-1"}"#)]), ("gen_ai.usage.input_tokens", Invalid)),
        (
            copilot(&[("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"101"}"#)]),
            ("gen_ai.usage.cache_read.input_tokens", Invalid),
        ),
        (
            copilot(&[
                ("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"60"}"#),
                ("gen_ai.usage.cache_creation.input_tokens", r#"{"intValue":"41"}"#),
            ]),
            ("gen_ai.usage.cache_creation.input_tokens", Invalid),
        ),
        (
            copilot(&[("gen_ai.usage.reasoning.output_tokens", r#"{"doubleValue":1.5}"#)]),
            ("gen_ai.usage.reasoning.output_tokens", Invalid),
        ),
        (copilot(&[("gen_ai.request.model", "null")]), ("gen_ai.request.model", Missing)),
        (
            copilot(&[
                ("gen_ai.usage.input_tokens", ""),
                ("gen_ai.usage.output_tokens", ""),
                ("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"80"}"#),
            ]),
            ("gen_ai.usage.input_tokens", Missing),
        ),
        (
            copilot(&[
                ("gen_ai.usage.input_tokens", ""),
                ("gen_ai.usage.output_tokens", ""),
                ("gen_ai.usage.reasoning_tokens", r#"{"intValue":"5"}"#),
            ]),
            ("gen_ai.usage.input_tokens", Missing),
        ),
    ];
    for (request, (field, problem)) in cases {
        assert_eq!(trace_rejection(&request), Some((Source::Copilot, field, problem)), "{field}");
    }
    let without_time = traces(
        r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"attributes":[
            {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
            {"key":"gen_ai.provider.name","value":{"stringValue":"github"}},
            {"key":"gen_ai.request.model","value":{"stringValue":"gpt-5.2"}},
            {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1"}},
            {"key":"gen_ai.usage.output_tokens","value":{"intValue":"1"}}]}]}]}]}"#,
    );
    assert_eq!(trace_rejection(&without_time), Some((Source::Copilot, "endTimeUnixNano", Missing)));
}

#[test]
fn copilot_ids_and_labels_are_kept_only_when_safe() {
    let unsafe_ids = copilot(&[
        ("gen_ai.response.id", r#"{"stringValue":"resp id with spaces"}"#),
        ("gen_ai.conversation.id", r#"{"stringValue":"/src/acme"}"#),
        ("gen_ai.agent.name", r#"{"stringValue":"GitHub Copilot Chat"}"#),
    ]);
    let extraction = extract_traces(&unsafe_ids, received(), &common::projects());
    let [event] = extraction.events.as_slice() else { panic!("expected one event") };
    assert!(event.event_id.starts_with("copilot:h:"), "{}", event.event_id);
    assert_eq!((event.session_id.as_deref(), event.labels.agent.as_deref()), (None, None));
    let padded = format!(" {} ", "a".repeat(99));
    for (value, expected) in [
        ("reviewer", Some("reviewer")),
        ("reviewer\\n", None),
        (" reviewer", None),
        ("reviewer\\t", None),
        (padded.as_str(), None),
    ] {
        let raw = format!(r#"{{"stringValue":"{value}"}}"#);
        let request = copilot(&[("gen_ai.agent.name", raw.as_str())]);
        let extraction = extract_traces(&request, received(), &common::projects());
        let [event] = extraction.events.as_slice() else { panic!("expected one event for {value:?}") };
        assert_eq!(event.labels.agent.as_deref(), expected, "{value:?} is kept only unchanged");
    }
}

#[test]
fn trace_exports_without_copilot_usage_yield_nothing() {
    for json in [r#"{}"#, r#"{"resourceSpans":[]}"#, r#"{"resource_spans":[{"scope_spans":[{"spans":[{}]}]}]}"#] {
        let extraction = extract_traces(&traces(json), received(), &[]);
        assert_eq!((extraction.events.len(), extraction.malformed()), (0, 0), "{json}");
    }
    let untouched = copilot(&[("gen_ai.provider.name", r#"{"stringValue":"anthropic"}"#)]);
    assert_eq!(extract_traces(&untouched, received(), &[]).events.len(), 0);
}

#[test]
fn opencode_step_attempts_become_usage_events_once_per_request() {
    let request = traces(&common::fixture("opencode-traces.json"));
    let extraction = extract_traces(&request, received(), &common::projects());
    assert_eq!(extraction.malformed(), 0, "stream, shell and failed attempt spans are not usage records");
    let [first, retry, placed] = extraction.events.as_slice() else {
        panic!("expected three events, got {:?}", extraction.events)
    };

    assert_eq!(first.source, Source::OpenCode);
    assert!(first.event_id.starts_with("opencode:h:"), "{}", first.event_id);
    assert_eq!(first.occurred_at, "2026-11-03T10:00:24.000Z");
    assert_eq!(first.session_id.as_deref(), Some("ses_7a1b2c3d4e5f"));
    assert_eq!(first.model, "claude-sonnet-4-5");
    assert_eq!((first.tokens.input, first.tokens.cache_read, first.tokens.cache_write), (3500, 8000, 500));
    assert_eq!((first.tokens.output, first.tokens.reasoning), (700, None), "OpenCode counts reasoning in output");
    assert_eq!(first.reported_cost_usd_micros, Some(42_100));
    assert_eq!(first.labels.agent.as_deref(), Some("build"));
    assert_eq!((first.project_id.as_deref(), first.attribution), (None, Attribution::Unallocated));

    assert_ne!(retry.event_id, first.event_id, "a retried attempt is its own request");
    assert_eq!((retry.tokens.input, retry.tokens.cache_read, retry.tokens.output), (1000, 12000, 40));
    assert_eq!(retry.reported_cost_usd_micros, Some(4_900));

    assert_eq!(
        placed.reported_cost_usd_micros, None,
        "zero is a subscription or unknown price, left to the price table"
    );
    assert_eq!((placed.model.as_str(), placed.tokens.input), ("gpt-5.2", 300));
    assert_eq!((placed.project_id.as_deref(), placed.attribution), (Some("acme-web"), Attribution::ResourceAttribute));

    let later = extract_traces(&request, received() + chrono::Duration::minutes(3), &common::projects());
    let ids = |e: &[tokenmetry::event::UsageEvent]| e.iter().map(|e| e.event_id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&later.events), ids(&extraction.events), "a re-export keeps the hashed ids");
}

#[test]
fn opencode_events_contain_no_span_content() {
    let extraction = extract_traces(&traces(&common::fixture("opencode-traces.json")), received(), &common::projects());
    let json = serde_json::to_string(&extraction.events).unwrap();
    for leaked in ["SECRET", "/src/", "cat ", "Overloaded", "APIError", "tool-calls", "999"] {
        assert!(!json.contains(leaked), "leaked {leaked}");
    }
}

/// One OpenCode `SessionStep.attempt` span; an override with an empty value removes that attribute.
/// `service.name` is a resource attribute, every other key a span attribute.
fn opencode(overrides: &[(&str, &str)]) -> ExportTraceRequest {
    let base = [
        ("service.name", r#"{"stringValue":"opencode"}"#),
        ("gen_ai.request.model", r#"{"stringValue":"claude-sonnet-4-5"}"#),
        ("gen_ai.usage.input_tokens", r#"{"intValue":"100"}"#),
        ("gen_ai.usage.output_tokens", r#"{"intValue":"10"}"#),
    ];
    let pairs: Vec<(&str, String)> = base
        .iter()
        .filter(|(key, _)| !overrides.iter().any(|(k, _)| k == key))
        .chain(overrides.iter().filter(|(_, value)| !value.is_empty()))
        .map(|(key, value)| (*key, format!(r#"{{"key":"{key}","value":{value}}}"#)))
        .collect();
    let join = |on_resource: bool| {
        let selected = pairs.iter().filter(|(key, _)| (*key == "service.name") == on_resource);
        selected.map(|(_, pair)| pair.as_str()).collect::<Vec<_>>().join(",")
    };
    traces(&format!(
        r#"{{"resourceSpans":[{{"resource":{{"attributes":[{}]}},"scopeSpans":[{{"spans":[{{"name":"SessionStep.attempt","traceId":"t1","spanId":"s1","endTimeUnixNano":"1793700011000000000","attributes":[{}]}}]}}]}}]}}"#,
        join(true),
        join(false)
    ))
}

#[test]
fn opencode_spans_are_validated_like_the_other_clients() {
    use Problem::{Invalid, Missing};
    let accepted = extract_traces(&opencode(&[]), received(), &common::projects());
    assert_eq!((accepted.events.len(), accepted.malformed()), (1, 0));
    assert_eq!(accepted.events[0].source, Source::OpenCode);
    let cases = [
        (opencode(&[("gen_ai.usage.input_tokens", "null")]), ("gen_ai.usage.input_tokens", Missing)),
        (
            opencode(&[("gen_ai.usage.output_tokens", r#"{"stringValue":"lots"}"#)]),
            ("gen_ai.usage.output_tokens", Invalid),
        ),
        (
            opencode(&[("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"101"}"#)]),
            ("gen_ai.usage.cache_read.input_tokens", Invalid),
        ),
        (
            opencode(&[
                ("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"60"}"#),
                ("gen_ai.usage.cache_creation.input_tokens", r#"{"intValue":"41"}"#),
            ]),
            ("gen_ai.usage.cache_creation.input_tokens", Invalid),
        ),
        (opencode(&[("gen_ai.request.model", "")]), ("gen_ai.request.model", Missing)),
        (opencode(&[("opencode.usage.cost_usd", r#"{"doubleValue":-0.5}"#)]), ("opencode.usage.cost_usd", Invalid)),
        (opencode(&[("opencode.usage.cost_usd", r#"{"stringValue":"free"}"#)]), ("opencode.usage.cost_usd", Invalid)),
        (opencode(&[("opencode.usage.cost_usd", "null")]), ("opencode.usage.cost_usd", Invalid)),
        (opencode(&[("opencode.usage.cost_usd", r#"{"stringValue":"0.0421"}"#)]), ("opencode.usage.cost_usd", Invalid)),
        (opencode(&[("opencode.usage.cost_usd", r#"{"stringValue":"0"}"#)]), ("opencode.usage.cost_usd", Invalid)),
        (
            opencode(&[
                ("gen_ai.usage.input_tokens", ""),
                ("gen_ai.usage.output_tokens", ""),
                ("gen_ai.usage.cache_read.input_tokens", r#"{"intValue":"80"}"#),
            ]),
            ("gen_ai.usage.input_tokens", Missing),
        ),
    ];
    for (request, (field, problem)) in cases {
        assert_eq!(trace_rejection(&request), Some((Source::OpenCode, field, problem)), "{field}");
    }
    let free = opencode(&[("opencode.usage.cost_usd", r#"{"intValue":"0"}"#)]);
    assert_eq!(extract_traces(&free, received(), &[]).events[0].reported_cost_usd_micros, None);
}

#[test]
fn only_opencode_session_steps_are_read() {
    let ignored: [&[(&str, &str)]; 3] = [
        &[("service.name", r#"{"stringValue":"other-service"}"#)],
        &[("service.name", "")],
        &[("gen_ai.usage.input_tokens", ""), ("gen_ai.usage.output_tokens", "")],
    ];
    for overrides in ignored {
        let extraction = extract_traces(&opencode(overrides), received(), &[]);
        assert_eq!((extraction.events.len(), extraction.malformed()), (0, 0), "{overrides:?}");
    }
    let stream = traces(
        r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"opencode"}}]},
            "scopeSpans":[{"spans":[{"name":"LLM.stream","endTimeUnixNano":"1793700011000000000","attributes":[
            {"key":"gen_ai.request.model","value":{"stringValue":"claude-sonnet-4-5"}},
            {"key":"gen_ai.usage.input_tokens","value":{"intValue":"100"}},
            {"key":"gen_ai.usage.output_tokens","value":{"intValue":"10"}}]}]}]}]}"#,
    );
    assert_eq!(extract_traces(&stream, received(), &[]).events.len(), 0, "only the attempt span counts");

    let span_attributes = r#"{"key":"gen_ai.request.model","value":{"stringValue":"claude-sonnet-4-5"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"100"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":"10"}}"#;
    let attempt = |resource: &str, span_service: &str| {
        traces(&format!(
            r#"{{"resourceSpans":[{{"resource":{{"attributes":[{resource}]}},"scopeSpans":[{{"spans":[{{"name":"SessionStep.attempt",
            "endTimeUnixNano":"1793700011000000000","attributes":[{{"key":"service.name","value":{{"stringValue":"{span_service}"}}}},{span_attributes}]}}]}}]}}]}}"#
        ))
    };
    let opencode_resource = r#"{"key":"service.name","value":{"stringValue":"opencode"}}"#;
    let claimed = attempt("", "opencode");
    assert_eq!(extract_traces(&claimed, received(), &[]).events.len(), 0, "a span cannot claim the service");
    let hidden = attempt(opencode_resource, "other-service");
    assert_eq!(extract_traces(&hidden, received(), &[]).events.len(), 1, "a span cannot hide the service");
}
