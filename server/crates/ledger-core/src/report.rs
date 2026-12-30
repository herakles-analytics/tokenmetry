//! Report arithmetic: slices of usage regrouped into the API's report rows.
//!
//! A store supplies slices: one per raw event in the range, priced with the price in
//! force when it occurred, and one per rolled-up day that overlaps the range. Raw and
//! rolled-up slices have the same shape, so every report is a regrouping of them, and a
//! rollup cannot change a report's figures.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;

use crate::event::{Source, UsageEvent};
use crate::ids::{DeviceId, DeviceName, ModelName, ProjectId, SessionId};
use crate::labels::{Label, Labels};
use crate::pricing::PriceBook;
use crate::time::Day;
use crate::totals::Totals;

/// Usage for one day, device, project, model and set of labels.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageSlice {
    pub day: Day,
    pub device_id: DeviceId,
    pub project_id: Option<ProjectId>,
    pub source: Source,
    pub model: ModelName,
    pub labels: Labels,
    pub totals: Totals,
}

impl UsageSlice {
    /// A raw event, priced now so a corrected price applies to it.
    pub fn of_event(device_id: &DeviceId, event: &UsageEvent, prices: &PriceBook) -> Self {
        let price = prices.price_at(&event.model, event.occurred_at);
        Self {
            day: event.occurred_at.day(),
            device_id: device_id.clone(),
            project_id: event.allocation.project_id().cloned(),
            source: event.source,
            model: event.model.clone(),
            labels: event.labels.clone(),
            totals: Totals::of_event(&event.tokens, event.reported_cost_usd_micros, price),
        }
    }
}

/// `None` sorts after every value, as `order by … nulls last` does.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NullsLast<T>(Option<T>);

impl<T: Ord> Ord for NullsLast<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => a.cmp(b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
}

impl<T: Ord> PartialOrd for NullsLast<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Sums slices per key, in key order.
fn group<K: Ord>(slices: impl IntoIterator<Item = (K, Totals)>) -> BTreeMap<K, Totals> {
    slices.into_iter().fold(BTreeMap::new(), |mut groups, (key, totals)| {
        let entry = groups.entry(key).or_default();
        *entry = *entry + totals;
        groups
    })
}

/// Totals as every report row shows them; the estimate rounded once, at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportTotals {
    pub events: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reported_cost_usd_micros: Option<i64>,
    pub events_without_cost: i64,
    pub estimated_cost_usd_micros: Option<i64>,
    pub events_without_price: i64,
}

impl From<Totals> for ReportTotals {
    fn from(totals: Totals) -> Self {
        Self {
            events: totals.events,
            input_tokens: totals.input_tokens,
            output_tokens: totals.output_tokens,
            cache_read_tokens: totals.cache_read_tokens,
            cache_write_tokens: totals.cache_write_tokens,
            reported_cost_usd_micros: totals.reported_cost_usd_micros,
            events_without_cost: totals.events_without_cost,
            estimated_cost_usd_micros: totals.rounded_estimate(),
            events_without_price: totals.events_without_price,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReportRow {
    pub project_id: Option<ProjectId>,
    pub source: Source,
    pub model: ModelName,
    #[serde(flatten)]
    pub totals: ReportTotals,
}

/// Usage per project, source and model; unallocated usage last.
pub fn usage_report(slices: impl IntoIterator<Item = UsageSlice>) -> Vec<UsageReportRow> {
    group(slices.into_iter().map(|s| ((NullsLast(s.project_id), s.source, s.model), s.totals)))
        .into_iter()
        .map(|((NullsLast(project_id), source, model), totals)| UsageReportRow {
            project_id,
            source,
            model,
            totals: totals.into(),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownRow {
    pub day: Day,
    pub device: DeviceName,
    pub project_id: Option<ProjectId>,
    pub source: Source,
    pub model: ModelName,
    #[serde(flatten)]
    pub labels: Labels,
    #[serde(flatten)]
    pub totals: ReportTotals,
    pub reasoning_tokens: i64,
    /// Exact estimate for regrouping in the dashboard, encoded as decimal text to
    /// avoid losing precision in JavaScript. Existing micro-USD fields stay rounded.
    pub estimated_cost_usd_attos: Option<String>,
}

type LabelsKey = [NullsLast<Label>; 4];

fn labels_key(labels: Labels) -> LabelsKey {
    [NullsLast(labels.effort), NullsLast(labels.skill), NullsLast(labels.agent), NullsLast(labels.query_source)]
}

fn labels_of([effort, skill, agent, query_source]: LabelsKey) -> Labels {
    Labels { effort: effort.0, skill: skill.0, agent: agent.0, query_source: query_source.0 }
}

/// Usage per day, device, project, model and labels. Slices from devices without a
/// name are left out, as the SQL join leaves them out.
pub fn breakdown(
    slices: impl IntoIterator<Item = UsageSlice>,
    device_names: &HashMap<DeviceId, DeviceName>,
) -> Vec<UsageBreakdownRow> {
    let keyed = slices.into_iter().filter_map(|s| {
        let device = device_names.get(&s.device_id)?.clone();
        Some(((s.day, device, NullsLast(s.project_id), s.source, s.model, labels_key(s.labels)), s.totals))
    });
    group(keyed)
        .into_iter()
        .map(|((day, device, NullsLast(project_id), source, model, labels), totals)| UsageBreakdownRow {
            day,
            device,
            project_id,
            source,
            model,
            labels: labels_of(labels),
            totals: totals.into(),
            reasoning_tokens: totals.reasoning_tokens,
            estimated_cost_usd_attos: totals.estimated_cost.map(|cost| cost.atto().to_string()),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyUsageRow {
    pub day: Day,
    pub project_id: Option<ProjectId>,
    #[serde(flatten)]
    pub totals: ReportTotals,
}

/// Usage per UTC day and project.
pub fn daily(slices: impl IntoIterator<Item = UsageSlice>) -> Vec<DailyUsageRow> {
    group(slices.into_iter().map(|s| ((s.day, NullsLast(s.project_id)), s.totals)))
        .into_iter()
        .map(|((day, NullsLast(project_id)), totals)| DailyUsageRow { day, project_id, totals: totals.into() })
        .collect()
}

/// One raw event's session, for counting sessions. Rolled-up days keep no sessions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionTouch {
    pub source: Source,
    pub session_id: SessionId,
    pub project_id: Option<ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanySessions {
    pub company: String,
    pub sessions: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCounts {
    /// Distinct sessions per client.
    pub sessions: i64,
    /// A session that touched two companies counts once in each.
    pub companies: Vec<CompanySessions>,
    pub without_company: i64,
    pub unallocated: i64,
    /// The day after the newest rolled-up day: sessions before it are no longer counted.
    pub counted_from: Option<Day>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Company(String),
    WithoutCompany,
    Unallocated,
}

/// Counts distinct sessions overall and per company. `company_of` answers from the
/// tenant's project catalog; an uncatalogued project has no company.
pub fn session_counts<'a>(
    touches: impl IntoIterator<Item = SessionTouch>,
    company_of: impl Fn(&ProjectId) -> Option<&'a str>,
    counted_from: Option<Day>,
) -> SessionCounts {
    let (sessions, scopes) =
        touches.into_iter().fold((BTreeSet::new(), BTreeSet::new()), |(mut sessions, mut scopes), touch| {
            let scope = match &touch.project_id {
                None => Scope::Unallocated,
                Some(project) => company_of(project).map_or(Scope::WithoutCompany, |c| Scope::Company(c.to_owned())),
            };
            scopes.insert((touch.source, touch.session_id.clone(), scope));
            sessions.insert((touch.source, touch.session_id));
            (sessions, scopes)
        });
    let per_scope = scopes.into_iter().fold(BTreeMap::<Scope, i64>::new(), |mut counts, (_, _, scope)| {
        *counts.entry(scope).or_default() += 1;
        counts
    });
    let count = |scope: &Scope| per_scope.get(scope).copied().unwrap_or(0);
    SessionCounts {
        sessions: sessions.len() as i64,
        without_company: count(&Scope::WithoutCompany),
        unallocated: count(&Scope::Unallocated),
        companies: per_scope
            .iter()
            .filter_map(|(scope, &sessions)| match scope {
                Scope::Company(company) => Some(CompanySessions { company: company.clone(), sessions }),
                _ => None,
            })
            .collect(),
        counted_from,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::tests::sol_price;
    use crate::{event::parse_batch, event::tests::fixture};
    use serde_json::{Value, json};

    fn device() -> DeviceId {
        DeviceId::parse("00000000-0000-4000-8000-000000000001").unwrap()
    }

    fn events(values: Vec<Value>) -> Vec<UsageEvent> {
        parse_batch(&json!({ "events": values })).unwrap().events
    }

    fn patched(id: &str, patch: Value) -> Value {
        let mut event = fixture(id);
        patch.as_object().unwrap().iter().for_each(|(k, v)| event[k] = v.clone());
        event
    }

    fn slices(values: Vec<Value>) -> Vec<UsageSlice> {
        let prices = PriceBook::new([sol_price(None)]);
        events(values).iter().map(|e| UsageSlice::of_event(&device(), e, &prices)).collect()
    }

    fn codex(id: &str) -> Value {
        patched(
            id,
            json!({ "source": "codex", "model": "gpt-6.1-sol", "projectId": null, "attribution": "unallocated", "reportedCostUsdMicros": null }),
        )
    }

    #[test]
    fn report_matches_the_typescript_ingest_case() {
        let rows = usage_report(slices(vec![
            fixture("a"),
            patched("b", json!({ "reportedCostUsdMicros": null, "model": "claude-opus-5-5" })),
            codex("c"),
        ]));
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            json,
            json!([
                { "projectId": "acme-web", "source": "claude_code", "model": "claude-opus-5-5", "events": 2,
                  "inputTokens": 20, "outputTokens": 40, "cacheReadTokens": 600, "cacheWriteTokens": 80,
                  "reportedCostUsdMicros": 1234, "eventsWithoutCost": 1, "estimatedCostUsdMicros": null, "eventsWithoutPrice": 1 },
                { "projectId": null, "source": "codex", "model": "gpt-6.1-sol", "events": 1,
                  "inputTokens": 10, "outputTokens": 20, "cacheReadTokens": 300, "cacheWriteTokens": 40,
                  "reportedCostUsdMicros": null, "eventsWithoutCost": 1, "estimatedCostUsdMicros": 350, "eventsWithoutPrice": 0 }
            ])
        );
    }

    #[test]
    fn breakdown_keeps_labels_apart_and_lists_labelled_rows_first() {
        let labelled = json!({ "effort": "high", "skill": "code-review", "agent": "reviewer", "querySource": "sdk" });
        let mut second = patched("b", labelled.clone());
        second["tokens"] = json!({ "input": 1, "output": 2, "cacheRead": 3, "cacheWrite": 4, "reasoning": 2 });
        let names = HashMap::from([(device(), DeviceName::parse("laptop").unwrap())]);
        let rows = breakdown(slices(vec![fixture("c"), patched("a", labelled), second]), &names);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].labels.skill.as_ref().map(Label::as_str), Some("code-review"));
        assert_eq!(
            (rows[0].totals.events, rows[0].totals.input_tokens, rows[0].totals.cache_write_tokens),
            (2, 11, 44)
        );
        assert_eq!((rows[0].reasoning_tokens, rows[0].totals.reported_cost_usd_micros), (2, Some(2468)));
        assert_eq!(
            (rows[1].labels.clone(), rows[1].totals.events, rows[1].reasoning_tokens),
            (Labels::default(), 1, 0)
        );
        let json = serde_json::to_value(&rows[1]).unwrap();
        assert_eq!(
            (json["device"].clone(), json["effort"].clone(), json["day"].clone()),
            (json!("laptop"), Value::Null, json!("2026-11-03"))
        );
        assert!(breakdown(slices(vec![fixture("x")]), &HashMap::new()).is_empty());
    }

    #[test]
    fn daily_sums_per_day_and_project() {
        let next_day = patched("d", json!({ "occurredAt": "2026-11-04T10:00:00.000Z" }));
        let mut next_codex = codex("e");
        next_codex["occurredAt"] = json!("2026-11-04T09:00:00.000Z");
        let rows = daily(slices(vec![fixture("a"), fixture("b"), next_codex, next_day]));
        let summary: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.day.to_string(),
                    r.project_id.as_ref().map(ProjectId::to_string),
                    r.totals.events,
                    r.totals.estimated_cost_usd_micros,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("2026-11-03".into(), Some("acme-web".into()), 2, None),
                ("2026-11-04".into(), Some("acme-web".into()), 1, None),
                ("2026-11-04".into(), None, 1, Some(350)),
            ]
        );
        assert_eq!(rows[0].totals.reported_cost_usd_micros, Some(2468));
    }

    #[test]
    fn breakdown_preserves_exact_estimates_for_regrouping() {
        use crate::event::Tokens;
        use crate::pricing::tests::sol_price;
        let tokens = Tokens { input: 0, output: 0, cache_read: 4, cache_write: 0, reasoning: None };
        let mut slice = slices(vec![fixture("fraction")]).pop().unwrap();
        slice.totals = Totals::of_event(&tokens, None, Some(&sol_price(None)));
        let device_names = HashMap::from([(slice.device_id.clone(), DeviceName::parse("laptop").unwrap())]);
        let parts: Vec<_> = ["one", "two", "three"]
            .into_iter()
            .map(|name| {
                let mut part = slice.clone();
                part.labels.skill = Some(Label::identifier(name).unwrap());
                part
            })
            .collect();
        let rows = breakdown(parts.clone(), &device_names);
        assert_eq!(rows.len(), 3);
        for row in rows {
            assert_eq!(row.totals.estimated_cost_usd_micros, Some(0));
            assert_eq!(row.estimated_cost_usd_attos.as_deref(), Some("400000000000"));
            let json = serde_json::to_value(row).unwrap();
            assert_eq!(json["estimatedCostUsdAttos"], "400000000000");
        }
        assert_eq!(daily(parts)[0].totals.estimated_cost_usd_micros, Some(1));
    }

    #[test]
    fn counts_sessions_once_per_client_and_once_per_company() {
        let touch = |source: Source, session: &str, project: Option<&str>| SessionTouch {
            source,
            session_id: SessionId::parse(session).unwrap(),
            project_id: project.map(|p| ProjectId::parse(p).unwrap()),
        };
        let touches = [
            touch(Source::ClaudeCode, "a", Some("acme-web")),
            touch(Source::ClaudeCode, "a", Some("acme-web")),
            touch(Source::ClaudeCode, "b", Some("acme-web")),
            touch(Source::Codex, "a", Some("acme-web")),
            touch(Source::ClaudeCode, "a", None),
            touch(Source::ClaudeCode, "c", Some("uncatalogued")),
        ];
        let counts = session_counts(touches, |p| (p.as_str() == "acme-web").then_some("Acme"), None);
        assert_eq!(
            counts,
            SessionCounts {
                sessions: 4,
                companies: vec![CompanySessions { company: "Acme".into(), sessions: 3 }],
                without_company: 1,
                unallocated: 1,
                counted_from: None,
            }
        );
    }
}
