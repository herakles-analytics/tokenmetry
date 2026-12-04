//! Client-reported labels: effort, skill, agent and query source.
//!
//! A label is kept only when it looks like an identifier, by the same rule the agent
//! applies (`crates/tokenmetry/src/otlp.rs`). Anything else could be a path, an address
//! or prompt text, so it is dropped whole, never truncated or cleaned, and the usage it
//! came with is still recorded.

use serde::Serialize;

pub const MAX_LABEL_LEN: usize = 100;
pub const MAX_EFFORT_LEN: usize = 16;

/// ASCII letters and digits joined by `.`, `_`, `:` or `-`, starting with a letter or
/// digit, without `..`, at most 100 characters.
pub fn is_identifier(value: &str) -> bool {
    (1..=MAX_LABEL_LEN).contains(&value.len())
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        && !value.contains("..")
}

/// One lowercase word, such as `high`.
pub fn is_effort(value: &str) -> bool {
    (1..=MAX_EFFORT_LEN).contains(&value.len()) && value.chars().all(|c| c.is_ascii_lowercase())
}

/// A label that passed its rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Label(String);

impl Label {
    pub fn identifier(value: &str) -> Option<Self> {
        is_identifier(value).then(|| Self(value.to_owned()))
    }

    pub fn effort(value: &str) -> Option<Self> {
        is_effort(value).then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The labels kept for one request. Each is `null` in reports when absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Labels {
    pub effort: Option<Label>,
    pub skill: Option<Label>,
    pub agent: Option<Label>,
    pub query_source: Option<Label>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_identifier_like_labels() {
        for ok in ["code-review", "reviewer", "sdk", "plugin:skill_name.v2", "A1", &"a".repeat(100)] {
            assert!(is_identifier(ok), "{ok:?}");
        }
    }

    #[test]
    fn drops_anything_that_could_carry_paths_addresses_or_prompt_text() {
        for bad in
            ["", " lead", "has space", "a/b", "/abs", "me@example.com", "a..b", ".hidden", "-x", "tab\tx", "ümlaut"]
        {
            assert!(!is_identifier(bad), "{bad:?}");
        }
        assert!(!is_identifier(&"a".repeat(101)));
    }

    #[test]
    fn effort_is_one_lowercase_word() {
        assert!(is_effort("high") && is_effort("xhigh"));
        for bad in ["", "High", "very high", "high-ish", "h1", &"a".repeat(17)] {
            assert!(!is_effort(bad), "{bad:?}");
        }
    }
}
