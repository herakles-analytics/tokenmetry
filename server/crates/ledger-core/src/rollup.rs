//! Rollup rules: which raw events leave the raw table, and what they become.
//!
//! Raw events older than the retention window are folded into per-day rows (which
//! reports read) and 15-minute buckets (which the time distribution reads), both priced
//! with the price in force when each event occurred. Every folded id is kept, so a late
//! redelivery of it is still a duplicate. A store applies a plan in one transaction:
//! merge the rows, keep the ids, delete the raw events.

use std::collections::BTreeMap;

use crate::event::{Allocation, Source, UsageEvent};
use crate::ids::{DeviceId, EventId, ModelName, ProjectId};
use crate::labels::Labels;
use crate::pricing::PriceBook;
use crate::time::{Day, Timestamp};
use crate::totals::Totals;

pub const BUCKET_MILLIS: i64 = 15 * 60 * 1000;
/// 2000-01-01T00:00:00Z, the anchor the TypeScript server bins from.
pub const BUCKET_ANCHOR_MILLIS: i64 = 946_684_800_000;

/// A raw event as stored: with the device that sent it and when it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    pub device_id: DeviceId,
    pub event: UsageEvent,
    pub ingested_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DailyKey {
    pub day: Day,
    pub device_id: DeviceId,
    pub source: Source,
    pub model: ModelName,
    pub allocation: Allocation,
    pub labels: Labels,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimeBasis {
    Occurred,
    Ingested,
}

impl TimeBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Occurred => "occurred",
            Self::Ingested => "ingested",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BucketKey {
    pub device_id: DeviceId,
    pub basis: TimeBasis,
    pub bucket_start: Timestamp,
    pub source: Source,
    pub model: ModelName,
    pub allocation: Allocation,
}

/// An id that left the raw table, kept with what it was counted under.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FoldedEvent {
    pub device_id: DeviceId,
    pub event_id: EventId,
    pub project_id: Option<ProjectId>,
}

/// What a rollup adds. The store merges `daily` and `buckets` into rows that may
/// already exist, adding totals with `Totals + Totals`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RollupPlan {
    pub daily: BTreeMap<DailyKey, Totals>,
    pub buckets: BTreeMap<BucketKey, Totals>,
    pub folded: Vec<FoldedEvent>,
}

/// The start of the 15-minute bin `at` falls in.
pub fn bucket_start(at: Timestamp) -> Timestamp {
    let offset = (at.millis() - BUCKET_ANCHOR_MILLIS).rem_euclid(BUCKET_MILLIS);
    Timestamp::from_millis(at.millis() - offset).expect("a bin start is a valid instant")
}

/// The first instant kept raw: the start of the UTC day `days` before `now`.
/// `None` when retention is 0, which keeps every event raw.
pub fn rollup_cutoff(now: Timestamp, days: u32) -> Option<Timestamp> {
    (days > 0)
        .then(|| now.checked_add_millis(-i64::from(days) * crate::time::MILLIS_PER_DAY))
        .flatten()
        .map(|instant| instant.day().start())
}

fn merge<K: Ord>(map: &mut BTreeMap<K, Totals>, key: K, totals: Totals) {
    let entry = map.entry(key).or_default();
    *entry = *entry + totals;
}

/// Folds `events` (those older than the cutoff) into a plan.
pub fn plan_rollup<'a>(events: impl IntoIterator<Item = &'a StoredEvent>, prices: &PriceBook) -> RollupPlan {
    events.into_iter().fold(RollupPlan::default(), |mut plan, stored| {
        let event = &stored.event;
        let price = prices.price_at(&event.model, event.occurred_at);
        let totals = Totals::of_event(&event.tokens, event.reported_cost_usd_micros, price);
        let daily = DailyKey {
            day: event.occurred_at.day(),
            device_id: stored.device_id.clone(),
            source: event.source,
            model: event.model.clone(),
            allocation: event.allocation.clone(),
            labels: event.labels.clone(),
        };
        merge(&mut plan.daily, daily, totals);
        for (basis, instant) in [(TimeBasis::Occurred, event.occurred_at), (TimeBasis::Ingested, stored.ingested_at)] {
            let key = BucketKey {
                device_id: stored.device_id.clone(),
                basis,
                bucket_start: bucket_start(instant),
                source: event.source,
                model: event.model.clone(),
                allocation: event.allocation.clone(),
            };
            merge(&mut plan.buckets, key, totals);
        }
        plan.folded.push(FoldedEvent {
            device_id: stored.device_id.clone(),
            event_id: event.event_id.clone(),
            project_id: event.allocation.project_id().cloned(),
        });
        plan
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::event::{parse_batch, tests::fixture};
    use crate::pricing::tests::sol_price;
    use crate::report::{UsageSlice, usage_report};

    fn at(text: &str) -> Timestamp {
        Timestamp::parse_rfc3339(text).unwrap()
    }

    #[test]
    fn bins_quarter_hours_from_the_anchor() {
        assert_eq!(bucket_start(at("2026-11-03T10:14:59.999Z")), at("2026-11-03T10:00:00Z"));
        assert_eq!(bucket_start(at("2026-11-03T10:15:00Z")), at("2026-11-03T10:15:00Z"));
        assert_eq!(bucket_start(at("1999-12-31T23:59:00Z")), at("1999-12-31T23:45:00Z"));
    }

    #[test]
    fn the_cutoff_is_a_utc_midnight_and_zero_days_disables_rollup() {
        let now = at("2026-11-08T15:30:00Z");
        assert_eq!(rollup_cutoff(now, 30), Some(at("2026-10-09T00:00:00Z")));
        assert_eq!(rollup_cutoff(now, 1), Some(at("2026-11-07T00:00:00Z")));
        assert_eq!(rollup_cutoff(now, 0), None);
    }

    #[test]
    fn a_plan_keeps_every_figure_the_raw_events_report() {
        let device = DeviceId::parse("00000000-0000-4000-8000-000000000001").unwrap();
        let mut late = fixture("c");
        late["occurredAt"] = json!("2026-11-03T23:00:00.000Z");
        late["effort"] = json!("high");
        let mut unallocated = fixture("b");
        unallocated["projectId"] = json!(null);
        unallocated["attribution"] = json!("unallocated");
        unallocated["model"] = json!("gpt-6.1-sol");
        unallocated["reportedCostUsdMicros"] = json!(null);
        let events = parse_batch(&json!({ "events": [fixture("a"), unallocated, late] })).unwrap().events;
        let stored: Vec<_> = events
            .into_iter()
            .map(|event| StoredEvent { device_id: device.clone(), ingested_at: event.received_at, event })
            .collect();
        let prices = crate::pricing::PriceBook::new([sol_price(None)]);
        let plan = plan_rollup(&stored, &prices);

        assert_eq!(plan.daily.len(), 3);
        assert_eq!(plan.buckets.len(), 5);
        assert_eq!(plan.folded.len(), 3);
        assert_eq!(plan.folded[1].project_id, None);

        let raw = usage_report(stored.iter().map(|s| UsageSlice::of_event(&s.device_id, &s.event, &prices)));
        let rolled = usage_report(plan.daily.iter().map(|(key, totals)| UsageSlice {
            day: key.day,
            device_id: key.device_id.clone(),
            project_id: key.allocation.project_id().cloned(),
            source: key.source,
            model: key.model.clone(),
            labels: key.labels.clone(),
            totals: *totals,
        }));
        assert_eq!(raw, rolled);
        let occurred: Totals =
            plan.buckets.iter().filter(|(k, _)| k.basis == TimeBasis::Occurred).map(|(_, t)| *t).sum();
        assert_eq!((occurred.events, occurred.rounded_estimate()), (3, Some(350)));
    }
}
