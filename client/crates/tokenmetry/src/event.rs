//! The normalized usage event shared with the server's ingest contract.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    ClaudeCode,
    Codex,
    GeminiCli,
    Copilot,
    OpenCode,
}

impl Source {
    /// The same name the ingest contract serializes.
    pub fn as_str(self) -> &'static str {
        match self {
            Source::ClaudeCode => "claude_code",
            Source::Codex => "codex",
            Source::GeminiCli => "gemini_cli",
            Source::Copilot => "copilot",
            Source::OpenCode => "opencode",
        }
    }
}

/// How the event's project was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    ResourceAttribute,
    WorkspacePath,
    Unallocated,
}

/// `input` excludes cache reads and writes, so the four counters can be summed.
/// `reasoning` is a subset of `output`, kept for information only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: Option<u64>,
}

/// Short labels the client attached to a request: never prompt, code or tool content.
/// An absent label is omitted from the payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Labels {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageEvent {
    pub event_id: String,
    pub source: Source,
    pub occurred_at: String,
    pub received_at: String,
    pub session_id: Option<String>,
    pub model: String,
    pub project_id: Option<String>,
    pub attribution: Attribution,
    pub tokens: TokenUsage,
    /// Client-reported API-equivalent estimate, not the subscription charge.
    pub reported_cost_usd_micros: Option<u64>,
    #[serde(flatten)]
    pub labels: Labels,
}
