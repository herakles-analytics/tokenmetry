//! The usage event as it arrives at `/api/v1/ingest`, and the validation that turns a
//! JSON batch into events.
//!
//! The rules mirror the TypeScript server's `UsageEvent` schema. A batch is accepted
//! whole or refused whole; a refusal names the event's index and the field's path, never
//! the value or a parser message, because the agent stores the response as the reason it
//! rejected the event. Labels are the exception: an invalid label is dropped and counted,
//! and its event is kept.

use std::fmt;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::ids::{EventId, ModelName, ProjectId, SessionId};
use crate::labels::{Label, Labels};
use crate::time::Timestamp;

pub const MAX_BATCH_SIZE: usize = 500;
pub const MAX_TOKEN_COUNT: i64 = 1_000_000_000;
/// One billion US dollars; a larger figure for one request is not a usage report.
pub const MAX_REPORTED_COST_USD_MICROS: i64 = 1_000_000_000_000_000;

/// The client that reported the usage. The stores check only the shape of the name, so a
/// new client needs no schema change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    ClaudeCode,
    Codex,
    GeminiCli,
    Copilot,
    OpenCode,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::GeminiCli => "gemini_cli",
            Self::Copilot => "copilot",
            Self::OpenCode => "opencode",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "gemini_cli" => Some(Self::GeminiCli),
            "copilot" => Some(Self::Copilot),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }
}

/// How the agent placed an event in a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectAttribution {
    ResourceAttribute,
    WorkspacePath,
}

/// Which project an event belongs to. The type makes "the project is absent exactly
/// when the event is unallocated" impossible to break.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Allocation {
    Project(ProjectId, ProjectAttribution),
    Unallocated,
}

impl Allocation {
    /// `None` when the attribution is unknown or disagrees with the project's presence.
    pub fn from_parts(project_id: Option<ProjectId>, attribution: &str) -> Option<Self> {
        match (project_id, attribution) {
            (None, "unallocated") => Some(Self::Unallocated),
            (Some(id), "resource_attribute") => Some(Self::Project(id, ProjectAttribution::ResourceAttribute)),
            (Some(id), "workspace_path") => Some(Self::Project(id, ProjectAttribution::WorkspacePath)),
            _ => None,
        }
    }

    pub fn project_id(&self) -> Option<&ProjectId> {
        match self {
            Self::Project(id, _) => Some(id),
            Self::Unallocated => None,
        }
    }

    pub fn attribution(&self) -> &'static str {
        match self {
            Self::Project(_, ProjectAttribution::ResourceAttribute) => "resource_attribute",
            Self::Project(_, ProjectAttribution::WorkspacePath) => "workspace_path",
            Self::Unallocated => "unallocated",
        }
    }
}

/// Token counts. `input` excludes cache reads and writes, so the four can be summed;
/// `reasoning` is part of `output`, reported for information only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: Option<i64>,
}

impl Tokens {
    /// The prompt a long-context threshold is compared against.
    pub fn prompt(&self) -> i64 {
        self.input + self.cache_read + self.cache_write
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageEvent {
    pub event_id: EventId,
    pub source: Source,
    pub occurred_at: Timestamp,
    pub received_at: Timestamp,
    pub session_id: Option<SessionId>,
    pub model: ModelName,
    pub allocation: Allocation,
    pub tokens: Tokens,
    /// The client's own API-equivalent estimate, not the subscription charge.
    pub reported_cost_usd_micros: Option<i64>,
    pub labels: Labels,
}

/// A batch that passed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBatch {
    pub events: Vec<UsageEvent>,
    /// Labels present but not identifier-like, dropped while their usage was kept.
    pub dropped_labels: usize,
}

/// Why a batch was refused. The text names positions and field paths only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchError {
    NotABatch,
    Empty,
    TooLarge,
    InvalidEvent { index: usize, field: &'static str },
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotABatch => f.write_str("body must be an object with an events array"),
            Self::Empty => f.write_str("events must not be empty"),
            Self::TooLarge => write!(f, "events must hold at most {MAX_BATCH_SIZE} items"),
            Self::InvalidEvent { index, field } => write!(f, "events[{index}].{field} is invalid"),
        }
    }
}

impl std::error::Error for BatchError {}

/// Validates an ingest body: `{"events": [...]}` with 1–500 events. Unknown fields
/// are ignored, as the TypeScript schema ignores them.
pub fn parse_batch(body: &Value) -> Result<ParsedBatch, BatchError> {
    let events = body.get("events").and_then(Value::as_array).ok_or(BatchError::NotABatch)?;
    if events.is_empty() {
        return Err(BatchError::Empty);
    }
    if events.len() > MAX_BATCH_SIZE {
        return Err(BatchError::TooLarge);
    }
    events.iter().enumerate().try_fold(
        ParsedBatch { events: Vec::with_capacity(events.len()), dropped_labels: 0 },
        |mut batch, (index, value)| {
            let (event, dropped) = parse_event(value).map_err(|field| BatchError::InvalidEvent { index, field })?;
            batch.events.push(event);
            batch.dropped_labels += dropped;
            Ok(batch)
        },
    )
}

type Field<T> = Result<T, &'static str>;

fn parse_event(value: &Value) -> Result<(UsageEvent, usize), &'static str> {
    let object = value.as_object().ok_or("event")?;
    let tokens = object.get("tokens").and_then(Value::as_object).ok_or("tokens")?;
    let project_id = nullable(object, "projectId", |v| v.as_str().and_then(ProjectId::parse))?;
    let attribution = required(object, "attribution", Value::as_str)?;
    let (labels, dropped) = labels(object)?;
    let event = UsageEvent {
        event_id: required(object, "eventId", |v| v.as_str().and_then(EventId::parse))?,
        source: required(object, "source", |v| v.as_str().and_then(Source::parse))?,
        occurred_at: required(object, "occurredAt", timestamp)?,
        received_at: required(object, "receivedAt", timestamp)?,
        session_id: nullable(object, "sessionId", |v| v.as_str().and_then(SessionId::parse))?,
        model: required(object, "model", |v| v.as_str().and_then(ModelName::parse))?,
        allocation: Allocation::from_parts(project_id, attribution).ok_or("attribution")?,
        tokens: Tokens {
            input: required(tokens, "input", token_count).map_err(|_| "tokens.input")?,
            output: required(tokens, "output", token_count).map_err(|_| "tokens.output")?,
            cache_read: required(tokens, "cacheRead", token_count).map_err(|_| "tokens.cacheRead")?,
            cache_write: required(tokens, "cacheWrite", token_count).map_err(|_| "tokens.cacheWrite")?,
            reasoning: nullable(tokens, "reasoning", token_count).map_err(|_| "tokens.reasoning")?,
        },
        reported_cost_usd_micros: nullable(object, "reportedCostUsdMicros", |v| {
            integer(v).filter(|n| (0..=MAX_REPORTED_COST_USD_MICROS).contains(n))
        })?,
        labels,
    };
    Ok((event, dropped))
}

/// A key that must be present with a valid value.
fn required<'a, T>(
    object: &'a Map<String, Value>,
    key: &'static str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Field<T> {
    object.get(key).and_then(read).ok_or(key)
}

/// A key that must be present, as `null` or a valid value.
fn nullable<'a, T>(
    object: &'a Map<String, Value>,
    key: &'static str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Field<Option<T>> {
    match object.get(key) {
        Some(Value::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or(key),
        None => Err(key),
    }
}

/// An optional label: absent or `null` means not reported; a string that fails its rule
/// is dropped; anything else refuses the event, as the TypeScript schema does.
fn label(
    object: &Map<String, Value>,
    key: &'static str,
    keep: fn(&str) -> Option<Label>,
) -> Field<(Option<Label>, usize)> {
    match object.get(key) {
        None | Some(Value::Null) => Ok((None, 0)),
        Some(Value::String(text)) => Ok(keep(text).map_or((None, 1), |label| (Some(label), 0))),
        Some(_) => Err(key),
    }
}

fn labels(object: &Map<String, Value>) -> Field<(Labels, usize)> {
    let (effort, a) = label(object, "effort", Label::effort)?;
    let (skill, b) = label(object, "skill", Label::identifier)?;
    let (agent, c) = label(object, "agent", Label::identifier)?;
    let (query_source, d) = label(object, "querySource", Label::identifier)?;
    Ok((Labels { effort, skill, agent, query_source }, a + b + c + d))
}

fn timestamp(value: &Value) -> Option<Timestamp> {
    value.as_str().and_then(Timestamp::parse_rfc3339)
}

/// A JSON integer, also when written as `10.0`, as a JavaScript number would be read.
fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().filter(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0).map(|f| f as i64))
}

fn token_count(value: &Value) -> Option<i64> {
    integer(value).filter(|n| (0..=MAX_TOKEN_COUNT).contains(n))
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    /// The TypeScript tests' `usageEvent` fixture.
    pub fn fixture(event_id: &str) -> Value {
        json!({
            "eventId": event_id,
            "source": "claude_code",
            "occurredAt": "2026-11-03T10:00:00.000Z",
            "receivedAt": "2026-11-03T10:00:01.000Z",
            "sessionId": "sess-1",
            "model": "claude-opus-5-5",
            "projectId": "acme-web",
            "attribution": "resource_attribute",
            "tokens": { "input": 10, "output": 20, "cacheRead": 300, "cacheWrite": 40, "reasoning": null },
            "reportedCostUsdMicros": 1234
        })
    }

    fn with(event_id: &str, patch: Value) -> Value {
        let mut event = fixture(event_id);
        for (key, value) in patch.as_object().unwrap() {
            event[key] = value.clone();
        }
        event
    }

    fn refused(event: Value) -> BatchError {
        parse_batch(&json!({ "events": [fixture("ok"), event] })).unwrap_err()
    }

    #[test]
    fn accepts_the_agent_payload() {
        let batch = parse_batch(&json!({ "events": [fixture("t:1")] })).unwrap();
        let event = &batch.events[0];
        assert_eq!(event.event_id.as_str(), "t:1");
        assert_eq!(event.allocation.project_id().map(ProjectId::as_str), Some("acme-web"));
        assert_eq!(event.tokens, Tokens { input: 10, output: 20, cache_read: 300, cache_write: 40, reasoning: None });
        assert_eq!(event.reported_cost_usd_micros, Some(1234));
        assert_eq!(event.labels, Labels::default());
        assert_eq!(batch.dropped_labels, 0);
    }

    #[test]
    fn refuses_the_cases_the_typescript_server_refuses() {
        assert_eq!(parse_batch(&json!({ "events": [] })), Err(BatchError::Empty));
        assert_eq!(parse_batch(&json!({})), Err(BatchError::NotABatch));
        assert_eq!(parse_batch(&json!([])), Err(BatchError::NotABatch));
        let over: Vec<Value> = (0..=MAX_BATCH_SIZE).map(|i| fixture(&format!("t:{i}"))).collect();
        assert_eq!(parse_batch(&json!({ "events": over })), Err(BatchError::TooLarge));

        let invalid = |index, field| BatchError::InvalidEvent { index, field };
        assert_eq!(refused(with("x", json!({ "projectId": "Acme Web" }))), invalid(1, "projectId"));
        assert_eq!(
            refused(with(
                "x",
                json!({ "tokens": { "input": -1, "output": 0, "cacheRead": 0, "cacheWrite": 0, "reasoning": null } })
            )),
            invalid(1, "tokens.input")
        );
        assert_eq!(refused(with("x", json!({ "source": "gemini" }))), invalid(1, "source"));
        assert_eq!(refused(with("x", json!({ "projectId": null }))), invalid(1, "attribution"));
        assert_eq!(refused(with("x", json!({ "attribution": "unallocated" }))), invalid(1, "attribution"));
        assert_eq!(refused(with("x", json!({ "occurredAt": "not a time" }))), invalid(1, "occurredAt"));
        assert_eq!(refused(with("bad id", json!({}))), invalid(1, "eventId"));
        assert_eq!(refused(with("x", json!({ "reportedCostUsdMicros": 1.5 }))), invalid(1, "reportedCostUsdMicros"));
        assert_eq!(refused(with("x", json!({ "effort": 3 }))), invalid(1, "effort"));
        let mut missing = fixture("x");
        missing.as_object_mut().unwrap().remove("sessionId");
        assert_eq!(refused(missing), invalid(1, "sessionId"));
    }

    #[test]
    fn errors_name_fields_but_never_values() {
        let secret = "/Users/someone/private/project";
        let error = refused(with("x", json!({ "model": "", "sessionId": secret, "projectId": secret })));
        assert!(!error.to_string().contains(secret));
        assert_eq!(error.to_string(), "events[1].projectId is invalid");
    }

    #[test]
    fn drops_invalid_labels_whole_and_keeps_the_usage() {
        let event = with(
            "x",
            json!({ "effort": "High", "skill": "code-review", "agent": "/Users/me/agent", "querySource": "a b" }),
        );
        let batch = parse_batch(&json!({ "events": [event] })).unwrap();
        let labels = &batch.events[0].labels;
        assert_eq!(labels.effort, None);
        assert_eq!(labels.skill.as_ref().map(Label::as_str), Some("code-review"));
        assert_eq!((labels.agent.clone(), labels.query_source.clone()), (None, None));
        assert_eq!(batch.dropped_labels, 3);
    }

    #[test]
    fn reads_integral_floats_and_unknown_fields_like_javascript() {
        let event = with(
            "x",
            json!({ "tokens": { "input": 10.0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "reasoning": 2 }, "extra": true }),
        );
        let batch = parse_batch(&json!({ "events": [event] })).unwrap();
        assert_eq!(batch.events[0].tokens.input, 10);
        assert_eq!(batch.events[0].tokens.reasoning, Some(2));
    }
}
