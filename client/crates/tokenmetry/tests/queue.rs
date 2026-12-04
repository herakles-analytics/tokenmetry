mod common;

use chrono::{TimeZone, Utc};
use tokenmetry::otlp::{ExportLogsRequest, extract};
use tokenmetry::queue::Queue;

fn events() -> Vec<tokenmetry::event::UsageEvent> {
    let request: ExportLogsRequest = serde_json::from_str(&common::fixture("claude-logs.json")).unwrap();
    extract(&request, Utc.with_ymd_and_hms(2026, 11, 3, 10, 5, 0).unwrap(), &common::projects(), None).events
}

#[test]
fn enqueue_is_idempotent_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/queue.sqlite");
    {
        let mut queue = Queue::open(&path).unwrap();
        assert_eq!(queue.enqueue(&events(), 0).unwrap(), 2);
        assert_eq!(queue.enqueue(&events(), 0).unwrap(), 0);
        queue.set_meta("installation_id", "abc").unwrap();
    }
    let mut queue = Queue::open(&path).unwrap();
    let pending = queue.pending(10).unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].payload["eventId"], "claude:req:req_011CAbc");
    assert_eq!(pending[0].payload["tokens"]["cacheRead"], 40000);
    assert_eq!(queue.meta("installation_id").unwrap().as_deref(), Some("abc"));

    queue.mark_synced(&[pending[0].event_id.clone()], "2026-11-03T10:06:00Z").unwrap();
    queue.mark_rejected(&pending[1].event_id, "2026-11-03T10:06:00Z", "bad model").unwrap();
    assert!(queue.pending(10).unwrap().is_empty());
    let stats = queue.stats().unwrap();
    assert_eq!((stats.pending, stats.synced, stats.rejected), (0, 1, 1));
    assert_eq!(stats.last_error.as_deref(), Some("bad model"));
}
