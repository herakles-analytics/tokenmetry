//! What every store must do, as async checks generic over [`Store`].
//!
//! A store's tests call [`contract_tests!`](crate::contract_tests) with an expression that
//! builds a fresh [`Fixture`]; each check becomes its own `#[tokio::test]`. The SQLite store
//! runs them in its unit tests, and a later Postgres store enables the `contract` feature
//! and runs the same suite against a disposable database.

use ledger_core::event::{UsageEvent, parse_batch};
use ledger_core::ids::{DeviceId, DeviceName, EventId, ModelName, ProjectId, TenantId, uuid_v4};
use ledger_core::pricing::ModelPrice;
use ledger_core::report::{CompanySessions, ReportTotals};
use ledger_core::time::{Day, TimeRange, Timestamp};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{AuthenticatedDevice, NewDevice, Project, RolledUpEvent, Store, StoreError, StoreResult, TokenDigest};

/// A fresh, empty store and the tenant its credentials belong to.
pub struct Fixture<S> {
    pub store: S,
    pub tenant: TenantId,
    /// A second tenant the store holds, for stores that hold more than one. Without it
    /// the checks use a tenant the store does not hold.
    pub other_tenant: Option<TenantId>,
}

/// Generates one `#[tokio::test]` per contract check. `$make` is an expression of type
/// `impl Future<Output = Fixture<S>>`, evaluated afresh for each test.
#[macro_export]
macro_rules! contract_tests {
    ($make:expr) => {
        $crate::contract_tests!(@checks $make;
            ingest_is_idempotent_per_device_and_event,
            a_revoked_device_cannot_ingest_until_its_token_is_rotated,
            enrollment_refuses_a_taken_name_and_issuing_keeps_the_id,
            the_usage_report_groups_by_project_source_and_model,
            the_breakdown_keeps_labels_and_device_names,
            daily_usage_groups_by_day_and_project,
            sessions_are_counted_once_per_scope,
            rollup_preserves_every_report_and_keeps_the_ids,
            estimates_use_the_price_in_force_when_the_event_occurred,
            reported_and_estimated_costs_never_overlap,
            estimates_stay_exact_across_rollup,
            current_prices_are_the_latest_per_model,
            projects_keep_their_repository_order,
            read_tokens_authenticate_until_revoked,
            devices_list_their_last_usage_day,
            another_tenant_sees_none_of_the_data,
        );
    };
    (@checks $make:expr; $($check:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $check() {
                $crate::contract::$check($make.await).await
            }
        )*
    };
}

/// An hour after 2026-11-03T00:00Z.
pub fn at(hours: i64) -> Timestamp {
    Timestamp::from_millis(1_793_664_000_000 + hours * 3_600_000).expect("a valid instant")
}

fn range(from_hours: i64, to_hours: i64) -> TimeRange {
    TimeRange::new(at(from_hours), at(to_hours)).expect("a forward range")
}

/// The TypeScript tests' usage event, occurring at `hours`, with fields replaced by `patch`.
pub fn event(event_id: &str, hours: i64, patch: Value) -> UsageEvent {
    let occurred = at(hours);
    let mut body = json!({
        "eventId": event_id,
        "source": "claude_code",
        "occurredAt": occurred.to_iso(),
        "receivedAt": occurred.checked_add_millis(1_000).expect("a valid instant").to_iso(),
        "sessionId": "sess-1",
        "model": "claude-opus-5-5",
        "projectId": "acme-web",
        "attribution": "resource_attribute",
        "tokens": { "input": 10, "output": 20, "cacheRead": 300, "cacheWrite": 40, "reasoning": null },
        "reportedCostUsdMicros": 1234
    });
    for (key, value) in patch.as_object().expect("a patch object") {
        body[key] = value.clone();
    }
    let mut batch = parse_batch(&json!({ "events": [body] })).expect("a valid event");
    batch.events.remove(0)
}

fn unallocated() -> Value {
    json!({ "projectId": null, "attribution": "unallocated" })
}

fn name(text: &str) -> DeviceName {
    DeviceName::parse(text).expect("a valid name")
}

fn device_id(name: &str) -> DeviceId {
    let digest = Sha256::digest(name.as_bytes());
    let bytes: [u8; 16] = digest[..16].try_into().expect("16 bytes");
    DeviceId::parse(&uuid_v4(bytes)).expect("a uuid")
}

fn token(name: &str) -> TokenDigest {
    TokenDigest::of(&format!("token for {name}"))
}

fn project(id: &str) -> ProjectId {
    ProjectId::parse(id).expect("a valid project id")
}

async fn enroll<S: Store>(store: &S, tenant: &TenantId, device: &str) -> AuthenticatedDevice {
    let new = NewDevice { id: device_id(device), name: name(device), token: token(device) };
    store.enroll_device(tenant, new, at(0)).await.expect("enrolled").expect("a free name");
    store.device_for_token(token(device)).await.expect("looked up").expect("an active device")
}

async fn ingest<S: Store>(store: &S, device: &AuthenticatedDevice, events: &[UsageEvent]) -> usize {
    store.ingest(device, events, at(48)).await.expect("ingested").duplicates
}

fn price(model: &str, effective_from: Option<Timestamp>, input_usd_per_mtok: f64) -> ModelPrice {
    ModelPrice {
        model: ModelName::parse(model).expect("a valid model"),
        effective_from,
        input_usd_per_mtok,
        cached_input_usd_per_mtok: 0.0,
        cache_write_usd_per_mtok: 0.0,
        output_usd_per_mtok: 0.0,
        long_context: None,
        source_url: "https://example.com/pricing".into(),
        checked_on: Day::from_ymd(2026, 11, 4).expect("a valid day"),
    }
}

fn ids(events: &[&str]) -> Vec<EventId> {
    events.iter().map(|id| EventId::parse(id).expect("a valid id")).collect()
}

fn total_events<'a>(totals: impl IntoIterator<Item = &'a ReportTotals>) -> i64 {
    totals.into_iter().map(|totals| totals.events).sum()
}

/// A tenant-scoped read for a tenant the store does not hold either fails as unknown or
/// finds nothing.
fn nothing<T>(result: StoreResult<Vec<T>>) -> bool {
    matches!(result, Err(StoreError::UnknownTenant)) || result.is_ok_and(|rows| rows.is_empty())
}

pub async fn ingest_is_idempotent_per_device_and_event<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let desktop = enroll(&f.store, &f.tenant, "desktop").await;
    let first = f.store.ingest(&laptop, &[event("e1", 1, json!({})), event("e2", 2, json!({}))], at(48)).await.unwrap();
    assert_eq!((first.acknowledged, first.duplicates), (ids(&["e1", "e2"]), 0));
    let again = f.store.ingest(&laptop, &[event("e1", 1, json!({})), event("e3", 3, json!({}))], at(48)).await.unwrap();
    assert_eq!((again.acknowledged, again.duplicates), (ids(&["e1", "e3"]), 1));
    assert_eq!(ingest(&f.store, &desktop, &[event("e1", 1, json!({}))]).await, 0, "the key includes the device");
    let report = f.store.usage_report(&f.tenant, range(0, 24)).await.unwrap();
    assert_eq!(total_events(report.iter().map(|row| &row.totals)), 4);
}

pub async fn a_revoked_device_cannot_ingest_until_its_token_is_rotated<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let revoked = f.store.revoke_device(&f.tenant, &laptop.device_id, at(5)).await.unwrap().unwrap();
    assert_eq!(revoked.revoked_at, Some(at(5)));
    let again = f.store.revoke_device(&f.tenant, &laptop.device_id, at(6)).await.unwrap().unwrap();
    assert_eq!(again.revoked_at, Some(at(5)), "the first revoke time is kept");
    assert_eq!(f.store.device_for_token(token("laptop")).await.unwrap(), None);
    let refused = f.store.ingest(&laptop, &[event("e1", 1, json!({}))], at(48)).await;
    assert_eq!(refused, Err(StoreError::UnknownDevice));

    let fresh = TokenDigest::of("a fresh token");
    let rotated = f.store.rotate_device_token(&f.tenant, &name("laptop"), fresh).await.unwrap().unwrap();
    assert_eq!((rotated.id.clone(), rotated.revoked_at), (laptop.device_id.clone(), None));
    assert_eq!(f.store.device_for_token(token("laptop")).await.unwrap(), None);
    assert_eq!(f.store.device_for_token(fresh).await.unwrap(), Some(laptop.clone()));
    assert_eq!(ingest(&f.store, &laptop, &[event("e1", 1, json!({}))]).await, 0);
    let unknown = f.store.rotate_device_token(&f.tenant, &name("nobody"), TokenDigest::of("x")).await.unwrap();
    assert_eq!(unknown, None);
}

pub async fn enrollment_refuses_a_taken_name_and_issuing_keeps_the_id<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let twin = NewDevice { id: device_id("twin"), name: name("laptop"), token: token("twin") };
    assert_eq!(f.store.enroll_device(&f.tenant, twin, at(1)).await.unwrap(), None);
    assert_eq!(f.store.device_for_token(token("twin")).await.unwrap(), None);

    let issued = TokenDigest::of("issued");
    let summary = f.store.issue_device_token(&f.tenant, &laptop.device_id, issued).await.unwrap().unwrap();
    assert_eq!((summary.id, summary.name), (laptop.device_id.clone(), name("laptop")));
    assert_eq!(f.store.device_for_token(issued).await.unwrap(), Some(laptop));
    let unknown = f.store.issue_device_token(&f.tenant, &device_id("nobody"), TokenDigest::of("y")).await.unwrap();
    assert_eq!(unknown, None);
}

pub async fn the_usage_report_groups_by_project_source_and_model<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let events = [
        event("e1", 1, json!({})),
        event("e2", 2, json!({})),
        event("e3", 3, unallocated()),
        event("e4", 4, json!({ "source": "codex", "model": "gpt-6.1-sol", "reportedCostUsdMicros": null })),
        event("e5", 5, json!({ "projectId": "acme-api" })),
        event("late", 30, json!({})),
    ];
    ingest(&f.store, &laptop, &events).await;
    let rows = f.store.usage_report(&f.tenant, range(0, 24)).await.unwrap();
    let keys: Vec<_> = rows
        .iter()
        .map(|row| (row.project_id.as_ref().map(ProjectId::as_str), row.source.as_str(), row.totals.events))
        .collect();
    assert_eq!(
        keys,
        [
            (Some("acme-api"), "claude_code", 1),
            (Some("acme-web"), "claude_code", 2),
            (Some("acme-web"), "codex", 1),
            (None, "claude_code", 1),
        ]
    );
    let web = &rows[1].totals;
    assert_eq!((web.input_tokens, web.reported_cost_usd_micros, web.estimated_cost_usd_micros), (20, Some(2468), None));
    let codex = &rows[2].totals;
    assert_eq!((codex.reported_cost_usd_micros, codex.estimated_cost_usd_micros), (None, Some(350)));
}

pub async fn the_breakdown_keeps_labels_and_device_names<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let desktop = enroll(&f.store, &f.tenant, "desktop").await;
    let labelled = json!({ "effort": "high", "skill": "code-review", "agent": "reviewer", "querySource": "sdk" });
    ingest(&f.store, &laptop, &[event("e1", 1, labelled.clone()), event("e2", 2, labelled), event("e3", 3, json!({}))])
        .await;
    ingest(
        &f.store,
        &desktop,
        &[event(
            "e1",
            25,
            json!({ "tokens": { "input": 1, "output": 2, "cacheRead": 3, "cacheWrite": 4, "reasoning": 7 } }),
        )],
    )
    .await;
    let rows = f.store.breakdown(&f.tenant, range(0, 48)).await.unwrap();
    let keys: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.day.to_string(),
                row.device.to_string(),
                row.labels.effort.as_ref().map(|label| label.as_str().to_owned()),
                row.labels.query_source.as_ref().map(|label| label.as_str().to_owned()),
                row.totals.events,
                row.reasoning_tokens,
            )
        })
        .collect();
    assert_eq!(
        keys,
        [
            ("2026-11-03".into(), "laptop".into(), Some("high".into()), Some("sdk".into()), 2, 0),
            ("2026-11-03".into(), "laptop".into(), None, None, 1, 0),
            ("2026-11-04".into(), "desktop".into(), None, None, 1, 7),
        ]
    );
}

pub async fn daily_usage_groups_by_day_and_project<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let events = [
        event("e1", 1, json!({})),
        event("e2", 2, unallocated()),
        event("e3", 26, json!({})),
        event("e4", 27, json!({})),
    ];
    ingest(&f.store, &laptop, &events).await;
    let rows = f.store.daily(&f.tenant, range(0, 48)).await.unwrap();
    let keys: Vec<_> = rows
        .iter()
        .map(|row| (row.day.to_string(), row.project_id.as_ref().map(ProjectId::to_string), row.totals.events))
        .collect();
    assert_eq!(
        keys,
        [
            ("2026-11-03".into(), Some("acme-web".into()), 1),
            ("2026-11-03".into(), None, 1),
            ("2026-11-04".into(), Some("acme-web".into()), 2),
        ]
    );
}

pub async fn sessions_are_counted_once_per_scope<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    for (id, company) in [("acme-web", Some("Acme")), ("acme-api", Some("Acme")), ("internal", None)] {
        f.store.save_project(&f.tenant, Project::new(project(id), id, company, vec![]).unwrap()).await.unwrap();
    }
    let events = [
        event("e1", 1, json!({ "sessionId": "s1" })),
        event("e2", 2, json!({ "sessionId": "s1", "projectId": null, "attribution": "unallocated" })),
        event("e3", 3, json!({ "sessionId": "s2", "source": "codex", "projectId": "acme-api" })),
        event("e4", 4, json!({ "sessionId": "s3" })),
        event("e5", 5, json!({ "sessionId": "s3" })),
        event("e6", 6, json!({ "sessionId": "s4", "projectId": "hobby" })),
        event("e7", 7, json!({ "sessionId": null })),
        event("e8", 30, json!({ "sessionId": "outside" })),
    ];
    ingest(&f.store, &laptop, &events).await;
    let counts = f.store.sessions(&f.tenant, range(0, 24)).await.unwrap();
    assert_eq!(counts.sessions, 4);
    assert_eq!(counts.companies, [CompanySessions { company: "Acme".into(), sessions: 3 }]);
    assert_eq!((counts.without_company, counts.unallocated, counts.counted_from), (1, 1, None));
}

pub async fn rollup_preserves_every_report_and_keeps_the_ids<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let events = [
        event("e1", 1, json!({ "reportedCostUsdMicros": null, "model": "gpt-6.1-sol", "effort": "high" })),
        event("e2", 2, json!({ "reportedCostUsdMicros": null, "model": "gpt-6.1-sol", "effort": "high" })),
        event("e3", 3, unallocated()),
        event("e4", 30, json!({})),
    ];
    ingest(&f.store, &laptop, &events).await;
    let whole = range(0, 48);
    let before = (
        f.store.usage_report(&f.tenant, whole).await.unwrap(),
        f.store.breakdown(&f.tenant, whole).await.unwrap(),
        f.store.daily(&f.tenant, whole).await.unwrap(),
    );
    let outcome = f.store.roll_up(at(24)).await.unwrap();
    assert_eq!(outcome.events, 3);
    let after = (
        f.store.usage_report(&f.tenant, whole).await.unwrap(),
        f.store.breakdown(&f.tenant, whole).await.unwrap(),
        f.store.daily(&f.tenant, whole).await.unwrap(),
    );
    assert_eq!(after, before);
    assert_eq!(f.store.roll_up(at(24)).await.unwrap().events, 0, "nothing is rolled up twice");

    let kept = f.store.rolled_up_events(&f.tenant, &laptop.device_id).await.unwrap();
    let web = || Some(project("acme-web"));
    assert_eq!(
        kept,
        [
            RolledUpEvent { event_id: ids(&["e1"]).remove(0), project_id: web(), scope_known: true },
            RolledUpEvent { event_id: ids(&["e2"]).remove(0), project_id: web(), scope_known: true },
            RolledUpEvent { event_id: ids(&["e3"]).remove(0), project_id: None, scope_known: true },
        ]
    );
    assert_eq!(ingest(&f.store, &laptop, &[event("e1", 1, json!({}))]).await, 1, "a late redelivery is a duplicate");
    assert_eq!(f.store.daily(&f.tenant, whole).await.unwrap(), before.2);

    ingest(&f.store, &laptop, &[event("e5", 4, unallocated())]).await;
    assert_eq!(f.store.roll_up(at(24)).await.unwrap().events, 1);
    let merged = f.store.daily(&f.tenant, range(0, 24)).await.unwrap();
    let unallocated_day = merged.iter().find(|row| row.project_id.is_none()).unwrap();
    assert_eq!(unallocated_day.totals.events, 2, "a second rollup adds to the existing row");
    assert_eq!(total_events(merged.iter().map(|row| &row.totals)), 4);
    let counts = f.store.sessions(&f.tenant, whole).await.unwrap();
    assert_eq!(counts.counted_from, Day::from_ymd(2026, 11, 4));
}

pub async fn estimates_use_the_price_in_force_when_the_event_occurred<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    f.store.save_price(price("gpt-test", None, 1.0)).await.unwrap();
    f.store.save_price(price("gpt-test", Some(at(5)), 2.0)).await.unwrap();
    let million = json!({ "model": "gpt-test", "reportedCostUsdMicros": null,
        "tokens": { "input": 1_000_000, "output": 0, "cacheRead": 0, "cacheWrite": 0, "reasoning": null } });
    let unpriced = json!({ "model": "unknown-model", "reportedCostUsdMicros": null });
    ingest(&f.store, &laptop, &[event("e1", 1, million.clone()), event("e2", 6, million), event("e3", 7, unpriced)])
        .await;
    let rows = f.store.usage_report(&f.tenant, range(0, 24)).await.unwrap();
    let priced = rows.iter().find(|row| row.model.as_str() == "gpt-test").unwrap();
    assert_eq!(priced.totals.estimated_cost_usd_micros, Some(3_000_000));
    let unknown = rows.iter().find(|row| row.model.as_str() == "unknown-model").unwrap();
    assert_eq!((unknown.totals.estimated_cost_usd_micros, unknown.totals.events_without_price), (None, 1));

    f.store.roll_up(at(24)).await.unwrap();
    let rolled = f.store.usage_report(&f.tenant, range(0, 24)).await.unwrap();
    assert_eq!(rolled, rows, "the rollup prices each event as the report did");
}

pub async fn reported_and_estimated_costs_never_overlap<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let sol = json!({ "model": "gpt-6.1-sol" });
    let estimated = json!({ "model": "gpt-6.1-sol", "reportedCostUsdMicros": null });
    ingest(&f.store, &laptop, &[event("e1", 1, sol), event("e2", 2, estimated)]).await;
    let rows = f.store.usage_report(&f.tenant, range(0, 24)).await.unwrap();
    let totals = &rows[0].totals;
    assert_eq!(
        (totals.events, totals.reported_cost_usd_micros, totals.events_without_cost, totals.estimated_cost_usd_micros),
        (2, Some(1234), 1, Some(350))
    );
    assert_eq!(totals.events_without_price, 0);
}

/// One cached token at the seeded `gpt-6.1-sol` price is 0.1 micro-USD, which no binary
/// float holds exactly. 55 of them are 5.5 micro-USD, reported as 6 however the events
/// are grouped by label, bucketed or rolled up.
pub async fn estimates_stay_exact_across_rollup<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    let events: Vec<UsageEvent> = (0..55)
        .map(|index| {
            let skill = if index < 9 { "group-a" } else { "group-b" };
            let patch = json!({ "model": "gpt-6.1-sol", "reportedCostUsdMicros": null, "skill": skill,
                "tokens": { "input": 0, "output": 0, "cacheRead": 1, "cacheWrite": 0, "reasoning": null } });
            event(&format!("e{index}"), 1 + index % 20, patch)
        })
        .collect();
    ingest(&f.store, &laptop, &events).await;
    let whole = range(0, 48);
    let reports = || async {
        (
            f.store.usage_report(&f.tenant, whole).await.unwrap(),
            f.store.breakdown(&f.tenant, whole).await.unwrap(),
            f.store.daily(&f.tenant, whole).await.unwrap(),
        )
    };
    let before = reports().await;
    let estimate = |rows: &[ledger_core::report::UsageReportRow]| {
        assert_eq!(rows.len(), 1);
        (rows[0].totals.events, rows[0].totals.estimated_cost_usd_micros)
    };
    assert_eq!(estimate(&before.0), (55, Some(6)));
    assert_eq!(f.store.roll_up(at(24)).await.unwrap().events, 55);
    let after = reports().await;
    assert_eq!(estimate(&after.0), (55, Some(6)), "the rolled-up sum is still exact");
    assert_eq!(after, before);

    let finer = ModelPrice { cached_input_usd_per_mtok: 0.000_000_5, ..price("gpt-test", None, 1.0) };
    assert!(f.store.save_price(finer).await.is_err(), "a price the estimate cannot hold exactly is refused");
}

pub async fn current_prices_are_the_latest_per_model<S: Store>(f: Fixture<S>) {
    f.store.save_price(price("gpt-test", None, 1.0)).await.unwrap();
    f.store.save_price(price("gpt-test", Some(at(5)), 2.0)).await.unwrap();
    f.store.save_price(price("gpt-test", Some(at(5)), 3.0)).await.unwrap();
    f.store.save_price(price("gpt-test", Some(at(20)), 4.0)).await.unwrap();
    f.store.save_price(price("gpt-later", Some(at(20)), 5.0)).await.unwrap();
    let prices = f.store.current_prices(at(10)).await.unwrap();
    let models: Vec<_> = prices.iter().map(|price| price.model.as_str()).collect();
    let mut sorted = models.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(models, sorted, "one price per model, by model");
    let test = prices.iter().find(|price| price.model.as_str() == "gpt-test").unwrap();
    assert_eq!(
        test.input_usd_per_mtok, 3.0,
        "saving the same start replaces the price; a later one is not yet current"
    );
    assert!(
        prices.iter().all(|price| price.model.as_str() != "gpt-later"),
        "a model priced only from later is left out"
    );
    let later = f.store.current_prices(at(20)).await.unwrap();
    let test = later.iter().find(|price| price.model.as_str() == "gpt-test").unwrap();
    assert_eq!(test.input_usd_per_mtok, 4.0, "the dated price takes over at its start");
    assert!(later.iter().any(|price| price.model.as_str() == "gpt-later"));
}

pub async fn projects_keep_their_repository_order<S: Store>(f: Fixture<S>) {
    let repositories = vec!["https://github.com/acme/web".to_owned(), "https://github.com/acme/api".to_owned()];
    let web = Project::new(project("acme-web"), "Acme web", Some("Acme"), repositories.clone()).unwrap();
    f.store.save_project(&f.tenant, web.clone()).await.unwrap();
    f.store.save_project(&f.tenant, Project::new(project("acme-api"), "API", None, vec![]).unwrap()).await.unwrap();
    assert_eq!(f.store.projects(&f.tenant).await.unwrap()[1], web);
    let renamed = Project::new(project("acme-web"), "Web", None, repositories.into_iter().rev().collect()).unwrap();
    f.store.save_project(&f.tenant, renamed.clone()).await.unwrap();
    let projects = f.store.projects(&f.tenant).await.unwrap();
    assert_eq!(projects.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["acme-api", "acme-web"]);
    assert_eq!(projects[1], renamed);
}

pub async fn read_tokens_authenticate_until_revoked<S: Store>(f: Fixture<S>) {
    let dashboard = TokenDigest::of("dashboard token");
    let created = f.store.create_read_token(&f.tenant, &name("dashboard"), dashboard, at(1)).await.unwrap().unwrap();
    assert_eq!((created.name.clone(), created.revoked_at), (name("dashboard"), None));
    let taken =
        f.store.create_read_token(&f.tenant, &name("dashboard"), TokenDigest::of("other"), at(2)).await.unwrap();
    assert_eq!(taken, None);
    assert_eq!(f.store.tenant_for_read_token(dashboard).await.unwrap(), Some(f.tenant.clone()));
    assert_eq!(f.store.device_for_token(dashboard).await.unwrap(), None, "a read token is not a device token");
    let revoked = f.store.revoke_read_token(&f.tenant, &name("dashboard"), at(3)).await.unwrap().unwrap();
    assert_eq!(revoked.revoked_at, Some(at(3)));
    assert_eq!(f.store.tenant_for_read_token(dashboard).await.unwrap(), None);
    assert_eq!(f.store.read_tokens(&f.tenant).await.unwrap(), [revoked]);
}

pub async fn devices_list_their_last_usage_day<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    enroll(&f.store, &f.tenant, "desktop").await;
    ingest(&f.store, &laptop, &[event("e1", 1, json!({}))]).await;
    f.store.roll_up(at(24)).await.unwrap();
    ingest(&f.store, &laptop, &[event("e2", 30, json!({}))]).await;
    let devices = f.store.devices(&f.tenant).await.unwrap();
    let listed: Vec<_> =
        devices.iter().map(|d| (d.name.to_string(), d.last_usage_day.map(|day| day.to_string()))).collect();
    assert_eq!(listed, [("desktop".into(), None), ("laptop".into(), Some("2026-11-04".into()))]);
}

pub async fn another_tenant_sees_none_of_the_data<S: Store>(f: Fixture<S>) {
    let laptop = enroll(&f.store, &f.tenant, "laptop").await;
    ingest(&f.store, &laptop, &[event("e1", 1, json!({}))]).await;
    f.store.save_project(&f.tenant, Project::new(project("acme-web"), "Web", None, vec![]).unwrap()).await.unwrap();
    f.store.create_read_token(&f.tenant, &name("dashboard"), TokenDigest::of("read"), at(1)).await.unwrap();
    f.store.roll_up(at(2)).await.unwrap();
    ingest(&f.store, &laptop, &[event("e2", 2, json!({}))]).await;

    let other =
        f.other_tenant.clone().unwrap_or_else(|| TenantId::parse("99999999-9999-4999-8999-999999999999").unwrap());
    assert_ne!(other, f.tenant);
    let day = range(0, 24);
    assert!(nothing(f.store.usage_report(&other, day).await));
    assert!(nothing(f.store.breakdown(&other, day).await));
    assert!(nothing(f.store.daily(&other, day).await));
    assert!(nothing(f.store.devices(&other).await));
    assert!(nothing(f.store.projects(&other).await));
    assert!(nothing(f.store.read_tokens(&other).await));
    assert!(nothing(f.store.rolled_up_events(&other, &laptop.device_id).await));
    let sessions = f.store.sessions(&other, day).await;
    assert!(matches!(sessions, Err(StoreError::UnknownTenant)) || sessions.is_ok_and(|s| s.sessions == 0));
    let foreign = AuthenticatedDevice { tenant: other.clone(), device_id: laptop.device_id.clone() };
    assert!(f.store.ingest(&foreign, &[event("e3", 3, json!({}))], at(48)).await.is_err());
    let moved = f.store.revoke_device(&other, &laptop.device_id, at(4)).await;
    assert!(matches!(moved, Err(StoreError::UnknownTenant) | Ok(None)));
    let renamed = f.store.rotate_device_token(&other, &name("laptop"), TokenDigest::of("stolen")).await;
    assert!(matches!(renamed, Err(StoreError::UnknownTenant) | Ok(None)));
    assert_eq!(f.store.device_for_token(token("laptop")).await.unwrap(), Some(laptop));
    assert_eq!(total_events(f.store.usage_report(&f.tenant, day).await.unwrap().iter().map(|row| &row.totals)), 2);
}
