//! Codex events carry no working directory, but Codex records one for every session in its
//! rollout file. This finds a conversation's rollout and reads the directory it started in,
//! so usage from sessions that a host starts directly (without `tokenmetry exec`) can still
//! be attributed.
//!
//! Layout: `<codex home>/sessions/YYYY/MM/DD/rollout-<local time>-<conversation id>.jsonl`,
//! where the date is the session's local start date and the first line is a `session_meta`
//! record with the conversation `id` and its `cwd`.

use chrono::{DateTime, Days, Local, NaiveDate, TimeZone};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The `session_meta` line embeds the base instructions (tens of KiB); anything larger is
/// not a rollout this module understands.
const MAX_META_LINE_BYTES: u64 = 1024 * 1024;
const MAX_CACHED_SESSIONS: usize = 4096;

/// Reads session start directories from a Codex sessions tree, remembering the ones it found.
pub struct CodexSessions {
    root: PathBuf,
    found: Mutex<HashMap<String, PathBuf>>,
}

impl CodexSessions {
    pub fn new(root: PathBuf) -> Self {
        Self { root, found: Mutex::new(HashMap::new()) }
    }

    /// The directory the conversation started in. `None` when its rollout cannot be found or
    /// does not name an absolute directory. A miss is not remembered: the rollout may still
    /// be on its way to disk.
    pub fn start_dir(&self, conversation_id: &str) -> Option<PathBuf> {
        if let Some(dir) = self.found.lock().ok()?.get(conversation_id) {
            return Some(dir.clone());
        }
        let dir = find_start_dir(&self.root, conversation_id, Local)?;
        let mut found = self.found.lock().ok()?;
        if found.len() >= MAX_CACHED_SESSIONS {
            found.clear();
        }
        found.insert(conversation_id.to_string(), dir.clone());
        Some(dir)
    }
}

/// Looks only in the folders for the local start date the id encodes and the days on either
/// side, so a lookup lists at most three directories instead of the whole tree.
pub fn find_start_dir<Tz: TimeZone>(root: &Path, conversation_id: &str, zone: Tz) -> Option<PathBuf> {
    let date = uuid_v7_time(conversation_id)?.with_timezone(&zone).date_naive();
    let suffix = format!("-{conversation_id}.jsonl");
    candidate_dates(date)
        .into_iter()
        .flat_map(|day| rollouts_in(&root.join(day.format("%Y/%m/%d").to_string()), &suffix))
        .find_map(|path| read_start_dir(&path, conversation_id))
}

/// The creation time in a version 7 UUID's leading 48 bits. Other ids are not placed:
/// without a date the whole tree would have to be searched.
pub fn uuid_v7_time(id: &str) -> Option<DateTime<chrono::Utc>> {
    let bytes = id.as_bytes();
    let well_formed = bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    if !well_formed || bytes[14] != b'7' {
        return None;
    }
    let millis = i64::from_str_radix(&id[..8], 16).ok()? << 16 | i64::from_str_radix(&id[9..13], 16).ok()?;
    DateTime::from_timestamp_millis(millis)
}

fn candidate_dates(date: NaiveDate) -> Vec<NaiveDate> {
    [Some(date), date.checked_sub_days(Days::new(1)), date.checked_add_days(Days::new(1))]
        .into_iter()
        .flatten()
        .collect()
}

fn rollouts_in(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| name.starts_with("rollout-") && name.ends_with(suffix))
        })
        .map(|entry| entry.path())
        .collect()
}

/// The `cwd` of the rollout's first line, if that line is the `session_meta` of this
/// conversation. Only the first line is read, and only up to a bound.
fn read_start_dir(path: &Path, conversation_id: &str) -> Option<PathBuf> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_META_LINE_BYTES)).read_until(b'\n', &mut line).ok()?;
    let meta: serde_json::Value = serde_json::from_slice(&line).ok()?;
    let payload = meta.get("payload")?;
    let is_this_session =
        meta.get("type")?.as_str()? == "session_meta" && payload.get("id")?.as_str()? == conversation_id;
    let cwd = PathBuf::from(payload.get("cwd")?.as_str()?);
    (is_this_session && cwd.is_absolute()).then_some(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_creation_time_of_a_v7_id() {
        let time = uuid_v7_time("01a1a2d1-e3db-7d40-897c-2556431537a0").unwrap();
        assert_eq!(time.timestamp_millis(), 0x01a1a2d1e3db);
        assert!(uuid_v7_time("01a1a2d1-e3db-4d40-897c-2556431537a0").is_none(), "v4 has no time");
        assert!(uuid_v7_time("01a1a2d1-e3db-7d40-897c-2556431537a").is_none());
        assert!(uuid_v7_time("../../../../etc/passwd-0000-7000-0000-000000").is_none());
    }

    #[test]
    fn checks_the_day_before_and_after() {
        let day = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let dates = candidate_dates(day);
        assert_eq!(dates, vec![day, NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(), day.succ_opt().unwrap()]);
    }
}
