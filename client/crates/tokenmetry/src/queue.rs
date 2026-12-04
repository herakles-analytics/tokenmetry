//! Durable local queue. An event is acknowledged to the client only after it
//! is committed here, and marked synced only after the server acknowledges it.

use crate::event::UsageEvent;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub struct Queue {
    conn: Connection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEvent {
    pub event_id: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub pending: u64,
    pub synced: u64,
    pub rejected: u64,
    /// Recognized usage records that lacked required fields and were not queued.
    pub malformed_records: u64,
    pub last_error: Option<String>,
}

impl Queue {
    pub fn path(&self) -> Option<&Path> {
        self.conn.path().map(Path::new)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening queue {}", path.display()))?;
        conn.execute_batch(
            "pragma journal_mode = wal;
             pragma synchronous = full;
             create table if not exists events (
               seq integer primary key,
               event_id text not null unique,
               payload text not null,
               received_at text not null,
               synced_at text,
               rejected_at text,
               attempts integer not null default 0,
               last_error text
             );
             create index if not exists events_pending on events (seq) where synced_at is null and rejected_at is null;
             create table if not exists meta (key text primary key, value text not null);",
        )?;
        Ok(Queue { conn })
    }

    /// Stores new events atomically; already queued ids are ignored. Returns the number inserted.
    /// `malformed` recognized-but-unusable records are counted in the same transaction, so a
    /// partial-success answer to the exporter is never given for an unrecorded loss.
    pub fn enqueue(&mut self, events: &[UsageEvent], malformed: usize) -> Result<usize> {
        let tx = self.conn.transaction()?;
        if malformed > 0 {
            tx.execute(
                "insert into meta (key, value) values ('malformed_records', ?1)
                 on conflict (key) do update set value = cast(cast(value as integer) + ?1 as text)",
                [malformed as i64],
            )?;
        }
        let mut inserted = 0;
        {
            let mut insert = tx.prepare_cached(
                "insert into events (event_id, payload, received_at) values (?1, ?2, ?3) on conflict (event_id) do nothing",
            )?;
            for event in events {
                inserted +=
                    insert.execute(params![event.event_id, serde_json::to_string(event)?, event.received_at])?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn pending(&self, limit: usize) -> Result<Vec<PendingEvent>> {
        pending_on(&self.conn, limit)
    }

    /// Runs `f` in one write transaction (`BEGIN IMMEDIATE`), so nothing it reads can change
    /// before it decides, in this process or another one using the same queue file. It
    /// commits when `f` returns `Ok`; an error rolls everything back.
    pub fn write_transaction<T>(&mut self, f: impl FnOnce(&Txn<'_>) -> Result<T>) -> Result<T> {
        let tx = Txn(self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?);
        let value = f(&tx)?;
        tx.0.commit()?;
        Ok(value)
    }

    pub fn mark_synced(&mut self, ids: &[String], at: &str) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut updated = 0;
        {
            let mut update = tx.prepare_cached(
                "update events set synced_at = ?2, last_error = null where event_id = ?1 and synced_at is null",
            )?;
            for id in ids {
                updated += update.execute(params![id, at])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Permanently rejected by the server; kept locally and reported, never dropped.
    pub fn mark_rejected(&mut self, id: &str, at: &str, reason: &str) -> Result<()> {
        self.conn.execute(
            "update events set rejected_at = ?2, last_error = ?3, attempts = attempts + 1 where event_id = ?1",
            params![id, at, reason],
        )?;
        Ok(())
    }

    pub fn record_failure(&mut self, ids: &[String], reason: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut update =
                tx.prepare_cached("update events set attempts = attempts + 1, last_error = ?2 where event_id = ?1")?;
            for id in ids {
                update.execute(params![id, reason])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn stats(&self) -> Result<Stats> {
        let (pending, synced, rejected) = self.conn.query_row(
            "select
               count(*) filter (where synced_at is null and rejected_at is null),
               count(*) filter (where synced_at is not null),
               count(*) filter (where rejected_at is not null)
             from events",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )?;
        let last_error = self
            .conn
            .query_row(
                "select last_error from events where last_error is not null and synced_at is null order by seq desc limit 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let malformed_records = self.meta("malformed_records")?.and_then(|v| v.parse().ok()).unwrap_or(0);
        Ok(Stats {
            pending: pending as u64,
            synced: synced as u64,
            rejected: rejected as u64,
            malformed_records,
            last_error,
        })
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        meta_on(&self.conn, key)
    }

    /// Removes the `clear` keys and sets `key` to `value` in one write transaction, but only
    /// while nothing is pending, so no queued event can change destination with the pins.
    /// Returns the pending count that blocked it, if any.
    pub fn rebind_when_drained(&mut self, clear: &[&str], key: &str, value: &str) -> Result<Option<u64>> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let pending: i64 =
            tx.query_row("select count(*) from events where synced_at is null and rejected_at is null", [], |row| {
                row.get(0)
            })?;
        if pending > 0 {
            return Ok(Some(pending as u64));
        }
        for cleared in clear {
            tx.execute("delete from meta where key = ?1", [cleared])?;
        }
        tx.execute(
            "insert into meta (key, value) values (?1, ?2) on conflict (key) do update set value = excluded.value",
            params![key, value],
        )?;
        tx.commit()?;
        Ok(None)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        set_meta_on(&self.conn, key, value)
    }
}

/// The queue inside one write transaction; see [`Queue::write_transaction`].
pub struct Txn<'a>(rusqlite::Transaction<'a>);

impl Txn<'_> {
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        meta_on(&self.0, key)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        set_meta_on(&self.0, key, value)
    }

    pub fn pending(&self, limit: usize) -> Result<Vec<PendingEvent>> {
        pending_on(&self.0, limit)
    }

    pub fn pending_count(&self) -> Result<u64> {
        let count: i64 = self.0.query_row(
            "select count(*) from events where synced_at is null and rejected_at is null",
            [],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }
}

fn meta_on(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn.query_row("select value from meta where key = ?1", [key], |row| row.get(0)).optional()?)
}

fn set_meta_on(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "insert into meta (key, value) values (?1, ?2) on conflict (key) do update set value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn pending_on(conn: &Connection, limit: usize) -> Result<Vec<PendingEvent>> {
    let mut select = conn.prepare_cached(
        "select event_id, payload from events where synced_at is null and rejected_at is null order by seq limit ?1",
    )?;
    let rows = select.query_map([limit as i64], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    rows.map(|row| {
        let (event_id, payload) = row?;
        Ok(PendingEvent { event_id, payload: serde_json::from_str(&payload)? })
    })
    .collect()
}
