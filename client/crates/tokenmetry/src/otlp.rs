//! Extracts usage from OTLP/HTTP JSON log and trace exports. Only accounting fields are
//! read; prompts, tool results and other record contents are never stored.

use crate::attribution::{self, ReportedPaths};
use crate::config::Project;
use crate::event::{Attribution, Labels, Source, TokenUsage, UsageEvent};
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;

pub const PROJECT_ATTRIBUTE: &str = "project.id";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportLogsRequest {
    #[serde(default, alias = "resource_logs")]
    resource_logs: Vec<ResourceLogs>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceLogs {
    #[serde(default)]
    resource: Option<Resource>,
    #[serde(default, alias = "scope_logs")]
    scope_logs: Vec<ScopeLogs>,
}

#[derive(Debug, Deserialize)]
struct Resource {
    #[serde(default)]
    attributes: Vec<KeyValue>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopeLogs {
    #[serde(default, alias = "log_records")]
    log_records: Vec<LogRecord>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogRecord {
    #[serde(default, alias = "time_unix_nano")]
    time_unix_nano: Option<Scalar>,
    #[serde(default)]
    body: Option<AnyValue>,
    #[serde(default)]
    attributes: Vec<KeyValue>,
}

#[derive(Debug, Deserialize)]
struct KeyValue {
    key: String,
    #[serde(default)]
    value: Option<AnyValue>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnyValue {
    #[serde(default, alias = "string_value")]
    string_value: Option<String>,
    #[serde(default, alias = "int_value")]
    int_value: Option<Scalar>,
    #[serde(default, alias = "double_value")]
    double_value: Option<f64>,
    #[serde(default, alias = "array_value")]
    array_value: Option<ArrayValue>,
}

#[derive(Debug, Deserialize)]
struct ArrayValue {
    #[serde(default)]
    values: Vec<AnyValue>,
}

/// OTLP JSON encodes 64-bit integers as strings, but some exporters emit numbers.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Number(serde_json::Number),
}

impl Scalar {
    fn as_u64(&self) -> Option<u64> {
        match self {
            Scalar::Text(text) => text.trim().parse().ok(),
            Scalar::Number(number) => number.as_u64(),
        }
    }
}

impl AnyValue {
    fn as_text(&self) -> Option<String> {
        self.string_value.clone().or_else(|| self.int_value.as_ref().and_then(Scalar::as_u64).map(|v| v.to_string()))
    }

    fn as_u64(&self) -> Option<u64> {
        self.int_value
            .as_ref()
            .and_then(Scalar::as_u64)
            .or_else(|| self.string_value.as_deref().and_then(|s| s.trim().parse().ok()))
            .or_else(|| self.double_value.filter(|d| d.fract() == 0.0 && *d >= 0.0).map(|d| d as u64))
    }

    fn as_f64(&self) -> Option<f64> {
        self.double_value
            .or_else(|| self.int_value.as_ref().and_then(Scalar::as_u64).map(|v| v as f64))
            .or_else(|| self.string_value.as_deref().and_then(|s| s.trim().parse().ok()))
    }

    /// A path list as an array, a JSON array string or one path. Any element that is not
    /// text, or text that is not the shape it claims to be, makes the whole list malformed.
    /// An OTLP number: a double or an integer, never a numeric string.
    fn as_number(&self) -> Option<f64> {
        self.double_value.or_else(|| self.int_value.as_ref().and_then(Scalar::as_u64).map(|v| v as f64))
    }

    fn as_paths(&self) -> ReportedPaths {
        let paths = if let Some(array) = &self.array_value {
            array.values.iter().map(AnyValue::as_text).collect::<Option<Vec<_>>>()
        } else {
            match self.string_value.as_deref().map(str::trim) {
                Some(text) if text.starts_with('[') => serde_json::from_str::<Vec<String>>(text).ok(),
                Some("") => Some(Vec::new()),
                Some(text) => Some(vec![text.to_string()]),
                None => None,
            }
        };
        match paths {
            Some(paths) if paths.is_empty() => ReportedPaths::Absent,
            Some(paths) => ReportedPaths::Paths(paths),
            None => ReportedPaths::Malformed,
        }
    }
}

/// Record attributes layered over resource attributes. A key whose value is null or
/// omitted is kept as `None`, so it still overrides the resource and still counts as present.
struct Attributes<'a>(HashMap<&'a str, Option<&'a AnyValue>>);

impl<'a> Attributes<'a> {
    fn merged(resource: Option<&'a Resource>, own: &'a [KeyValue]) -> Self {
        let pairs = resource.map(|r| r.attributes.as_slice()).unwrap_or_default().iter().chain(own);
        Attributes(pairs.map(|kv| (kv.key.as_str(), kv.value.as_ref())).collect())
    }
    fn value(&self, key: &str) -> Option<&'a AnyValue> {
        self.0.get(key).copied().flatten()
    }
    /// Whether the key was sent at all, with a null or omitted value included.
    fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }
    fn text(&self, key: &str) -> Option<String> {
        self.value(key).and_then(AnyValue::as_text).filter(|s| !s.is_empty())
    }
    /// Required text, with the same missing/invalid split as [`Self::count`]: an empty
    /// string or a value that is not text is `Invalid`.
    fn required_text(&self, key: &'static str) -> Result<String, FieldProblem> {
        match self.value(key) {
            None => Err(FieldProblem::missing(key)),
            Some(value) => value.as_text().filter(|s| !s.is_empty()).ok_or(FieldProblem::invalid(key)),
        }
    }
    /// A required counter. A missing key or a null value is `Missing`; any other value
    /// that is not a non-negative integer is `Invalid`.
    fn count(&self, key: &'static str) -> Result<u64, FieldProblem> {
        match self.value(key) {
            None => Err(FieldProblem::missing(key)),
            Some(value) => value.as_u64().ok_or(FieldProblem::invalid(key)),
        }
    }
    /// An optional counter: `Ok(None)` when absent, `Invalid` when present but not a
    /// non-negative integer (null and omitted values included), so a corrupt value rejects
    /// the record instead of reading as zero.
    fn optional_count(&self, key: &'static str) -> Result<Option<u64>, FieldProblem> {
        match self.0.get(key) {
            None => Ok(None),
            Some(value) => value.and_then(AnyValue::as_u64).map(Some).ok_or(FieldProblem::invalid(key)),
        }
    }
    /// Reported cost in micro-dollars, with the same absent/invalid distinction.
    fn optional_cost_micros(&self) -> Result<Option<u64>, FieldProblem> {
        match (self.optional_count("cost_usd_micros")?, self.0.get("cost_usd")) {
            (Some(micros), _) => Ok(Some(micros)),
            (None, None) => Ok(None),
            (None, Some(usd)) => usd
                .and_then(AnyValue::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0)
                .map(|c| Some((c * 1e6).round() as u64))
                .ok_or(FieldProblem::invalid("cost_usd")),
        }
    }
    /// Only a missing key is `Absent`; a null or omitted value is present and says nothing usable.
    fn paths(&self, key: &str) -> ReportedPaths {
        match self.0.get(key) {
            None => ReportedPaths::Absent,
            Some(None) => ReportedPaths::Malformed,
            Some(Some(value)) => value.as_paths(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Extraction {
    pub events: Vec<UsageEvent>,
    /// Usage records that were recognized but lacked required fields, one entry per record.
    pub rejected: Vec<Rejection>,
}

impl Extraction {
    pub fn malformed(&self) -> usize {
        self.rejected.len()
    }
}

/// Why a recognized usage record was not recorded. It names the first unusable attribute
/// by its fixed key and never carries the attribute's value, so it is safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejection {
    pub source: Source,
    pub field: &'static str,
    pub problem: Problem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The attribute is absent or null.
    Missing,
    /// The attribute is present but not of the required shape or range.
    Invalid,
}

impl Problem {
    pub fn as_str(self) -> &'static str {
        match self {
            Problem::Missing => "missing",
            Problem::Invalid => "invalid",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FieldProblem {
    field: &'static str,
    problem: Problem,
}

impl FieldProblem {
    fn missing(field: &'static str) -> Self {
        FieldProblem { field, problem: Problem::Missing }
    }
    fn invalid(field: &'static str) -> Self {
        FieldProblem { field, problem: Problem::Invalid }
    }
}

/// `launch_project` is the project of the client's launch directory, when its exporter sent one.
/// The header describes the exporting process, so it is ignored unless every usage record in
/// the export belongs to one session.
pub fn extract(
    request: &ExportLogsRequest,
    received_at: DateTime<Utc>,
    projects: &[Project],
    launch_project: Option<&str>,
) -> Extraction {
    extract_with(request, received_at, projects, launch_project, |_| None)
}

/// [`extract`], plus a last fallback for Codex: `session_start_dir` names the directory a
/// conversation started in (see [`crate::codex_sessions`]). It is consulted only for a Codex
/// event that reported no workspace paths and that no earlier rule placed, so it never
/// overrides deliberately unresolved paths.
pub fn extract_with(
    request: &ExportLogsRequest,
    received_at: DateTime<Utc>,
    projects: &[Project],
    launch_project: Option<&str>,
    session_start_dir: impl Fn(&str) -> Option<PathBuf>,
) -> Extraction {
    let launch_project = launch_project.filter(|_| match header_scope(request) {
        HeaderScope::OneSession => true,
        HeaderScope::NoUsage => false,
        HeaderScope::Ambiguous => {
            tracing::warn!("export mixes sessions or lacks a session id; ignoring its launch-project header");
            false
        }
    });
    let mut extraction = Extraction::default();
    for resource_logs in &request.resource_logs {
        for record in resource_logs.scope_logs.iter().flat_map(|scope| &scope.log_records) {
            let attributes = Attributes::merged(resource_logs.resource.as_ref(), &record.attributes);
            let body = record.body.as_ref().and_then(AnyValue::as_text);
            let Some(source) = classify(&attributes, body.as_deref()) else { continue };
            let parsed = match source {
                Source::ClaudeCode => claude_usage(&attributes, record),
                Source::Codex => codex_usage(&attributes, record),
                Source::GeminiCli => gemini_usage(&attributes, record),
                // Copilot and OpenCode report usage on trace spans, never in a log record; classify
                // never names them here.
                Source::Copilot | Source::OpenCode => continue,
            };
            match parsed {
                Ok(usage) => extraction.events.push(usage.into_event(
                    &attributes,
                    received_at,
                    projects,
                    launch_project,
                    &session_start_dir,
                )),
                Err(FieldProblem { field, problem }) => extraction.rejected.push(Rejection { source, field, problem }),
            }
        }
    }
    extraction
}

/// Whether an export's launch-project header can describe its usage records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderScope {
    /// No usage records, such as Claude Code's prompt and tool events: nothing to attribute.
    NoUsage,
    /// Every usage record carries the same session id.
    OneSession,
    /// Usage records from several sessions, or one without a session id.
    Ambiguous,
}

pub fn header_scope(request: &ExportLogsRequest) -> HeaderScope {
    let mut sessions = request.resource_logs.iter().flat_map(|resource_logs| {
        resource_logs.scope_logs.iter().flat_map(|scope| &scope.log_records).filter_map(|record| {
            let attributes = Attributes::merged(resource_logs.resource.as_ref(), &record.attributes);
            let body = record.body.as_ref().and_then(AnyValue::as_text);
            classify(&attributes, body.as_deref()).map(|_| attributes.text("session.id"))
        })
    });
    match sessions.next() {
        None => HeaderScope::NoUsage,
        Some(Some(first)) if sessions.all(|session| session.as_deref() == Some(first.as_str())) => {
            HeaderScope::OneSession
        }
        Some(_) => HeaderScope::Ambiguous,
    }
}

fn classify(attributes: &Attributes, body: Option<&str>) -> Option<Source> {
    let name = attributes.text("event.name");
    match (name.as_deref(), body) {
        (Some("api_request" | "claude_code.api_request"), _) | (_, Some("claude_code.api_request")) => {
            Some(Source::ClaudeCode)
        }
        (Some("codex.sse_event"), _)
            if attributes.text("event.kind").as_deref() == Some("response.completed")
                && !is_codex_failure_report(attributes) =>
        {
            Some(Source::Codex)
        }
        (Some("gemini_cli.api_response"), _) => Some(Source::GeminiCli),
        _ => None,
    }
}

/// Every counter Codex sends with a completed response, including `tool_token_count`,
/// which the ledger does not read but which still marks a usage record.
pub const CODEX_TOKEN_COUNTS: [&str; 6] = [
    "input_token_count",
    "output_token_count",
    "cached_token_count",
    "cache_write_token_count",
    "reasoning_token_count",
    "tool_token_count",
];

/// Codex also logs `response.completed` for a response that never completed, such as a
/// stream cut off when its Responses websocket reaches its time limit, and then retries the
/// request. That record carries `error.message` and no token counts, so it reports no usage
/// and is not a usage record. Any token count, even null, keeps it one, so a damaged usage
/// record is still rejected rather than skipped.
fn is_codex_failure_report(attributes: &Attributes) -> bool {
    attributes.text("error.message").is_some() && !CODEX_TOKEN_COUNTS.iter().any(|key| attributes.has(key))
}

struct ParsedUsage {
    source: Source,
    event_id: String,
    occurred_at: DateTime<Utc>,
    session_id: Option<String>,
    model: String,
    tokens: TokenUsage,
    reported_cost_usd_micros: Option<u64>,
    labels: Labels,
}

impl ParsedUsage {
    fn into_event(
        self,
        attributes: &Attributes,
        received_at: DateTime<Utc>,
        projects: &[Project],
        launch_project: Option<&str>,
        session_start_dir: &impl Fn(&str) -> Option<PathBuf>,
    ) -> UsageEvent {
        let explicit = attributes.text(PROJECT_ATTRIBUTE);
        let workspace_paths = attributes.paths("workspace.host_paths");
        let (project_id, attribution) =
            match attribution::resolve(projects, explicit.as_deref(), launch_project, &workspace_paths) {
                (None, Attribution::Unallocated)
                    if self.source == Source::Codex && workspace_paths == ReportedPaths::Absent =>
                {
                    self.session_id
                        .as_deref()
                        .and_then(session_start_dir)
                        .and_then(|dir| attribution::project_for_dir(projects, &dir))
                        .map_or((None, Attribution::Unallocated), |id| (Some(id), Attribution::WorkspacePath))
                }
                resolved => resolved,
            };
        UsageEvent {
            event_id: self.event_id,
            source: self.source,
            occurred_at: iso(self.occurred_at),
            received_at: iso(received_at),
            session_id: self.session_id,
            model: self.model,
            project_id,
            attribution,
            tokens: self.tokens,
            reported_cost_usd_micros: self.reported_cost_usd_micros,
            labels: self.labels,
        }
    }
}

fn claude_usage(attributes: &Attributes, record: &LogRecord) -> Result<ParsedUsage, FieldProblem> {
    let tokens = TokenUsage {
        input: attributes.count("input_tokens")?,
        output: attributes.count("output_tokens")?,
        cache_read: attributes.optional_count("cache_read_tokens")?.unwrap_or(0),
        cache_write: attributes.optional_count("cache_creation_tokens")?.unwrap_or(0),
        reasoning: None,
    };
    let session_id = bounded(attributes.text("session.id"));
    let event_id = match attributes.text("request_id").filter(|id| is_id_safe(id)) {
        Some(request_id) => format!("claude:req:{request_id}"),
        None => hashed_id(
            "claude",
            &[
                session_id.as_deref(),
                attributes.text("event.sequence").as_deref(),
                attributes.text("event.timestamp").as_deref(),
            ],
            &tokens,
            record_nanos(record),
        ),
    };
    let reported_cost_usd_micros = attributes.optional_cost_micros()?;
    Ok(ParsedUsage {
        source: Source::ClaudeCode,
        event_id,
        occurred_at: occurred_at(attributes, record)?,
        session_id,
        model: model(attributes)?,
        tokens,
        reported_cost_usd_micros,
        labels: Labels {
            effort: effort(attributes.text("effort")),
            skill: label(attributes.text("skill.name")),
            agent: label(attributes.text("agent.name")),
            query_source: label(attributes.text("query_source")),
        },
    })
}

/// Codex reports `input_token_count` including cached input, as the Responses
/// API does; cached tokens are moved out so the categories do not overlap.
/// More cached than total input is contradictory and rejects the record.
fn codex_usage(attributes: &Attributes, record: &LogRecord) -> Result<ParsedUsage, FieldProblem> {
    let input_including_cache = attributes.count("input_token_count")?;
    let cache_read = attributes.optional_count("cached_token_count")?.unwrap_or(0);
    let tokens = TokenUsage {
        input: input_including_cache.checked_sub(cache_read).ok_or(FieldProblem::invalid("cached_token_count"))?,
        output: attributes.count("output_token_count")?,
        cache_read,
        cache_write: attributes.optional_count("cache_write_token_count")?.unwrap_or(0),
        reasoning: attributes.optional_count("reasoning_token_count")?,
    };
    let session_id = bounded(attributes.text("conversation.id"));
    let event_id = hashed_id(
        "codex",
        &[session_id.as_deref(), attributes.text("event.timestamp").as_deref()],
        &tokens,
        record_nanos(record),
    );
    Ok(ParsedUsage {
        source: Source::Codex,
        event_id,
        occurred_at: occurred_at(attributes, record)?,
        session_id,
        model: model(attributes)?,
        tokens,
        reported_cost_usd_micros: None,
        labels: Labels { effort: effort(attributes.text("model_reasoning_effort")), ..Labels::default() },
    })
}

/// Gemini CLI logs one `gemini_cli.api_response` per model request, with the Gemini API's
/// usage metadata. `input_token_count` (`promptTokenCount`) includes cached content, which
/// is moved out as for Codex; `tool_token_count` (`toolUsePromptTokenCount`, the prompt of
/// server-side tools such as search) is counted apart from it and billed as input, so it is
/// added. Thinking tokens are billed as output: `output` is the candidates plus thoughts,
/// with the thoughts also kept as reasoning. `role` (`main`, `subagent`, `utility_router`)
/// names the kind of request, like Claude Code's query source. The record also carries the
/// account's e-mail address and, unless disabled, the response text; neither is read.
fn gemini_usage(attributes: &Attributes, record: &LogRecord) -> Result<ParsedUsage, FieldProblem> {
    let prompt_including_cache = attributes.count("input_token_count")?;
    let cache_read = attributes.optional_count("cached_content_token_count")?.unwrap_or(0);
    let tool_prompt = attributes.optional_count("tool_token_count")?.unwrap_or(0);
    let thoughts = attributes.optional_count("thoughts_token_count")?;
    let candidates = attributes.count("output_token_count")?;
    let tokens = TokenUsage {
        input: prompt_including_cache
            .checked_sub(cache_read)
            .ok_or(FieldProblem::invalid("cached_content_token_count"))?
            .checked_add(tool_prompt)
            .ok_or(FieldProblem::invalid("tool_token_count"))?,
        output: candidates.checked_add(thoughts.unwrap_or(0)).ok_or(FieldProblem::invalid("thoughts_token_count"))?,
        cache_read,
        cache_write: 0,
        reasoning: thoughts,
    };
    let session_id = bounded(attributes.text("session.id"));
    let model = model(attributes)?;
    let role = label(attributes.text("role"));
    // Model and role separate a main request from a utility call sent in the same instant.
    let event_id = hashed_id(
        "gemini",
        &[
            session_id.as_deref(),
            attributes.text("prompt_id").as_deref(),
            attributes.text("event.timestamp").as_deref(),
            Some(model.as_str()),
            role.as_deref(),
        ],
        &tokens,
        record_nanos(record),
    );
    Ok(ParsedUsage {
        source: Source::GeminiCli,
        event_id,
        occurred_at: occurred_at(attributes, record)?,
        session_id,
        model,
        tokens,
        reported_cost_usd_micros: None,
        labels: Labels { query_source: role, ..Labels::default() },
    })
}

/// `event.timestamp` when it parses, else the record's `timeUnixNano`. Without either the
/// record is rejected under `event.timestamp`: `Invalid` when it was sent but unusable.
fn occurred_at(attributes: &Attributes, record: &LogRecord) -> Result<DateTime<Utc>, FieldProblem> {
    attributes
        .text("event.timestamp")
        .and_then(|ts| DateTime::parse_from_rfc3339(&ts).ok())
        .map(|ts| ts.with_timezone(&Utc))
        .or_else(|| {
            let nanos = record.time_unix_nano.as_ref()?.as_u64().filter(|n| *n > 0)?;
            Some(Utc.timestamp_nanos(i64::try_from(nanos).ok()?))
        })
        .ok_or(match attributes.value("event.timestamp") {
            Some(_) => FieldProblem::invalid("event.timestamp"),
            None => FieldProblem::missing("event.timestamp"),
        })
}

fn record_nanos(record: &LogRecord) -> u64 {
    record.time_unix_nano.as_ref().and_then(Scalar::as_u64).unwrap_or(0)
}

fn model(attributes: &Attributes) -> Result<String, FieldProblem> {
    bounded(Some(attributes.required_text("model")?)).ok_or(FieldProblem::invalid("model"))
}

fn bounded(value: Option<String>) -> Option<String> {
    value.filter(|v| v.chars().count() <= 200)
}

/// A client label shaped like an identifier (`code-review`, `pr-review-toolkit:review-pr`,
/// `repl_main_thread`): ASCII letters and digits joined by `.`, `_`, `:` or `-`, at most
/// 100 characters. Anything else (spaces, `/`, `@`, control characters, `..`) could be
/// a path, an address or prompt text, so it is dropped, never cut or cleaned.
fn label(value: Option<String>) -> Option<String> {
    value.filter(|v| is_identifier(v, 100))
}

/// A reasoning effort is one lowercase word (`low`, `xhigh`); anything else is dropped.
fn effort(value: Option<String>) -> Option<String> {
    value.filter(|v| (1..=16).contains(&v.len()) && v.chars().all(|c| c.is_ascii_lowercase()))
}

fn is_identifier(value: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&value.len())
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        && !value.contains("..")
}

fn is_id_safe(id: &str) -> bool {
    id.len() <= 160 && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '-'))
}

/// A deterministic id for sources without a request id, so a re-sent export deduplicates.
fn hashed_id(prefix: &str, parts: &[Option<&str>], tokens: &TokenUsage, nanos: u64) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.unwrap_or("").as_bytes());
        hasher.update([0x1f]);
    }
    hasher.update(format!(
        "{nanos}|{}|{}|{}|{}|{:?}",
        tokens.input, tokens.output, tokens.cache_read, tokens.cache_write, tokens.reasoning
    ));
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{prefix}:h:{hex}")
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportTraceRequest {
    #[serde(default, alias = "resource_spans")]
    resource_spans: Vec<ResourceSpans>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceSpans {
    #[serde(default)]
    resource: Option<Resource>,
    #[serde(default, alias = "scope_spans")]
    scope_spans: Vec<ScopeSpans>,
}

#[derive(Debug, Deserialize)]
struct ScopeSpans {
    #[serde(default)]
    spans: Vec<Span>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Span {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, alias = "trace_id")]
    trace_id: Option<String>,
    #[serde(default, alias = "span_id")]
    span_id: Option<String>,
    #[serde(default, alias = "start_time_unix_nano")]
    start_time_unix_nano: Option<Scalar>,
    #[serde(default, alias = "end_time_unix_nano")]
    end_time_unix_nano: Option<Scalar>,
    #[serde(default)]
    attributes: Vec<KeyValue>,
}

/// The token counters of a GenAI `chat` span. Any of them, even null, marks a usage record,
/// so a damaged one is rejected rather than skipped.
const COPILOT_TOKEN_COUNTS: [&str; 6] = [
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.cache_read.input_tokens",
    "gen_ai.usage.cache_creation.input_tokens",
    "gen_ai.usage.reasoning.output_tokens",
    "gen_ai.usage.reasoning_tokens",
];

/// Usage from a trace export. Two clients report usage on spans, each with the GenAI
/// semantic-convention token counters on exactly one span per model request:
///
/// - GitHub Copilot Chat on its `chat` span. Its `invoke_agent` span repeats a whole turn's
///   totals and is ignored.
/// - OpenCode on its `SessionStep.attempt` span. The `LLM.stream` span below it names the
///   model but carries no usage.
///
/// Every other span is ignored, so a request is counted once; a cancelled or failed request
/// has no counters and is skipped. Both clients export from one process for every directory
/// (the editor, OpenCode's shared service), so there is no launch project: a span is placed
/// only by a `project.id` resource attribute, else left unallocated.
pub fn extract_traces(request: &ExportTraceRequest, received_at: DateTime<Utc>, projects: &[Project]) -> Extraction {
    let mut extraction = Extraction::default();
    for resource_spans in &request.resource_spans {
        for span in resource_spans.scope_spans.iter().flat_map(|scope| &scope.spans) {
            let attributes = Attributes::merged(resource_spans.resource.as_ref(), &span.attributes);
            let (source, parsed) = if is_opencode_step(resource_spans.resource.as_ref(), &attributes, span) {
                (Source::OpenCode, opencode_usage(&attributes, span))
            } else if is_copilot_chat(&attributes) {
                (Source::Copilot, copilot_usage(&attributes, span))
            } else {
                continue;
            };
            match parsed {
                Ok(usage) => {
                    extraction.events.push(usage.into_event(&attributes, received_at, projects, None, &|_| None))
                }
                Err(FieldProblem { field, problem }) => extraction.rejected.push(Rejection { source, field, problem }),
            }
        }
    }
    extraction
}

fn is_copilot_chat(attributes: &Attributes) -> bool {
    attributes.text("gen_ai.operation.name").as_deref() == Some("chat")
        && attributes.text("gen_ai.provider.name").as_deref() == Some("github")
        && COPILOT_TOKEN_COUNTS.iter().any(|key| attributes.has(key))
}

/// Copilot reports the Chat Completions usage: `input_tokens` (`prompt_tokens`) includes
/// the cached prompt and the prompt written to the cache, which are moved out so the
/// categories do not overlap; more cache than input is contradictory and rejects the record.
/// `output_tokens` (`completion_tokens`) already includes reasoning, kept apart as well.
/// The span also carries the session's repository, branch and, when enabled, the messages;
/// none of them is read. `copilot_chat.copilot_usage_nano_aiu` is a Copilot billing unit,
/// not dollars, so no cost is reported.
fn copilot_usage(attributes: &Attributes, span: &Span) -> Result<ParsedUsage, FieldProblem> {
    let input_including_cache = attributes.count("gen_ai.usage.input_tokens")?;
    let cache_read = attributes.optional_count("gen_ai.usage.cache_read.input_tokens")?.unwrap_or(0);
    let cache_write = attributes.optional_count("gen_ai.usage.cache_creation.input_tokens")?.unwrap_or(0);
    let reasoning = match attributes.optional_count("gen_ai.usage.reasoning.output_tokens")? {
        Some(count) => Some(count),
        None => attributes.optional_count("gen_ai.usage.reasoning_tokens")?,
    };
    let tokens = TokenUsage {
        input: input_including_cache
            .checked_sub(cache_read)
            .ok_or(FieldProblem::invalid("gen_ai.usage.cache_read.input_tokens"))?
            .checked_sub(cache_write)
            .ok_or(FieldProblem::invalid("gen_ai.usage.cache_creation.input_tokens"))?,
        output: attributes.count("gen_ai.usage.output_tokens")?,
        cache_read,
        cache_write,
        reasoning,
    };
    let model = match attributes.text("gen_ai.response.model") {
        Some(model) => model,
        None => attributes.required_text("gen_ai.request.model")?,
    };
    let model = bounded(Some(model)).ok_or(FieldProblem::invalid("gen_ai.response.model"))?;
    let session_id = bounded(attributes.text("gen_ai.conversation.id")).filter(|id| is_id_safe(id));
    let event_id = match attributes.text("gen_ai.response.id").filter(|id| is_id_safe(id)) {
        Some(response_id) => format!("copilot:resp:{response_id}"),
        None => hashed_id(
            "copilot",
            &[span.trace_id.as_deref(), span.span_id.as_deref(), session_id.as_deref(), Some(model.as_str())],
            &tokens,
            span_nanos(span).unwrap_or(0),
        ),
    };
    let occurred_at = span_nanos(span)
        .and_then(|nanos| Some(Utc.timestamp_nanos(i64::try_from(nanos).ok()?)))
        .ok_or(FieldProblem::missing("endTimeUnixNano"))?;
    Ok(ParsedUsage {
        source: Source::Copilot,
        event_id,
        occurred_at,
        session_id,
        model,
        tokens,
        reported_cost_usd_micros: None,
        labels: Labels { agent: label(attributes.text("gen_ai.agent.name")), ..Labels::default() },
    })
}

/// The counters OpenCode sets on a `SessionStep.attempt` span once the model reports usage.
const OPENCODE_TOKEN_COUNTS: [&str; 4] = [
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.cache_read.input_tokens",
    "gen_ai.usage.cache_creation.input_tokens",
];

/// The service name is read from the resource alone, so a span cannot claim or hide it.
fn is_opencode_step(resource: Option<&Resource>, attributes: &Attributes, span: &Span) -> bool {
    let service = resource
        .and_then(|resource| resource.attributes.iter().find(|kv| kv.key == "service.name"))
        .and_then(|kv| kv.value.as_ref())
        .and_then(AnyValue::as_text);
    span.name.as_deref() == Some("SessionStep.attempt")
        && service.as_deref() == Some("opencode")
        && OPENCODE_TOKEN_COUNTS.iter().any(|key| attributes.has(key))
}

/// OpenCode reports the AI SDK's usage: `input_tokens` includes the cached prompt and the
/// prompt written to the cache, moved out as for Copilot; `output_tokens` includes reasoning,
/// which OpenCode does not report apart. Each retried attempt is its own request and its own
/// span. `opencode.usage.cost_usd` is the provider's reported cost or OpenCode's estimate from
/// its model catalog; zero means a subscription, a free model or an unknown price, so it is
/// left to the ledger's own price table rather than recorded as free.
fn opencode_usage(attributes: &Attributes, span: &Span) -> Result<ParsedUsage, FieldProblem> {
    let input_including_cache = attributes.count("gen_ai.usage.input_tokens")?;
    let cache_read = attributes.optional_count("gen_ai.usage.cache_read.input_tokens")?.unwrap_or(0);
    let cache_write = attributes.optional_count("gen_ai.usage.cache_creation.input_tokens")?.unwrap_or(0);
    let tokens = TokenUsage {
        input: input_including_cache
            .checked_sub(cache_read)
            .ok_or(FieldProblem::invalid("gen_ai.usage.cache_read.input_tokens"))?
            .checked_sub(cache_write)
            .ok_or(FieldProblem::invalid("gen_ai.usage.cache_creation.input_tokens"))?,
        output: attributes.count("gen_ai.usage.output_tokens")?,
        cache_read,
        cache_write,
        reasoning: None,
    };
    let model = attributes.required_text("gen_ai.request.model")?;
    let model = bounded(Some(model)).ok_or(FieldProblem::invalid("gen_ai.request.model"))?;
    let session_id = bounded(attributes.text("session.id")).filter(|id| is_id_safe(id));
    let reported_cost_usd_micros = match attributes.0.get("opencode.usage.cost_usd") {
        None => None,
        Some(value) => match value.and_then(AnyValue::as_number).filter(|usd| usd.is_finite() && *usd >= 0.0) {
            Some(usd) if usd > 0.0 => Some((usd * 1e6).round() as u64),
            Some(_) => None,
            None => return Err(FieldProblem::invalid("opencode.usage.cost_usd")),
        },
    };
    let nanos = span_nanos(span).ok_or(FieldProblem::missing("endTimeUnixNano"))?;
    let occurred_at = i64::try_from(nanos)
        .map(|nanos| Utc.timestamp_nanos(nanos))
        .map_err(|_| FieldProblem::invalid("endTimeUnixNano"))?;
    let event_id = hashed_id(
        "opencode",
        &[span.trace_id.as_deref(), span.span_id.as_deref(), session_id.as_deref(), Some(model.as_str())],
        &tokens,
        nanos,
    );
    Ok(ParsedUsage {
        source: Source::OpenCode,
        event_id,
        occurred_at,
        session_id,
        model,
        tokens,
        reported_cost_usd_micros,
        labels: Labels { agent: label(attributes.text("gen_ai.agent.name")), ..Labels::default() },
    })
}

/// When the request finished, else when it started.
fn span_nanos(span: &Span) -> Option<u64> {
    let nanos = |value: &Option<Scalar>| value.as_ref().and_then(Scalar::as_u64).filter(|n| *n > 0);
    nanos(&span.end_time_unix_nano).or_else(|| nanos(&span.start_time_unix_nano))
}
