//! The ledger's repositories: one trait per area, named by what the domain does with it.
//!
//! The tenant is part of every call that reads or changes tenant data, and it always comes
//! from an authenticated credential, never from a request. A store refuses a tenant it
//! does not hold. Times are passed in by the caller, so a store never reads a clock.
//!
//! [`sqlite::SqliteStore`] is the self-hosted store. [`contract`] holds the behaviour every
//! store must show, as tests generic over [`Store`].

use std::fmt;
use std::future::Future;

use ledger_core::event::UsageEvent;
use ledger_core::ids::{DeviceId, DeviceName, EventId, ProjectId, TenantId};
use ledger_core::pricing::ModelPrice;
use ledger_core::report::{DailyUsageRow, SessionCounts, UsageBreakdownRow, UsageReportRow};
use ledger_core::time::{Day, TimeRange, Timestamp};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[cfg(any(test, feature = "contract"))]
pub mod contract;
pub mod sqlite;

pub use ledger_core;

/// Why a store call failed. The text never includes stored or requested values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The tenant is not held by this store.
    UnknownTenant,
    /// The device was revoked or removed after it authenticated.
    UnknownDevice,
    Storage {
        operation: &'static str,
        detail: &'static str,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTenant => f.write_str("unknown tenant"),
            Self::UnknownDevice => f.write_str("unknown or revoked device"),
            Self::Storage { operation, detail } => write!(f, "storage failed during {operation} ({detail})"),
        }
    }
}

impl std::error::Error for StoreError {}

pub type StoreResult<T> = Result<T, StoreError>;

/// The SHA-256 of a bearer token. Stores keep only this; the token is shown once.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenDigest([u8; 32]);

impl TokenDigest {
    pub fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for TokenDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenDigest(..)")
    }
}

/// The one installation a server is. Its id is the primary tenant's id, and the id an
/// agent pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub id: TenantId,
    pub organization_name: String,
}

/// A device whose token was accepted, with the tenant it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedDevice {
    pub tenant: TenantId,
    pub device_id: DeviceId,
}

/// A device as its operator sees it. Its token is never shown again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub id: DeviceId,
    pub name: DeviceName,
    pub created_at: Timestamp,
    /// When the token stopped being accepted; `None` while the device may deliver.
    pub revoked_at: Option<Timestamp>,
    /// The UTC day of the newest request it delivered, raw or rolled up.
    pub last_usage_day: Option<Day>,
}

/// A device to enroll. The caller chooses the id so a store needs no randomness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDevice {
    pub id: DeviceId,
    pub name: DeviceName,
    pub token: TokenDigest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IngestOutcome {
    /// Every id in the batch: each is now durably stored, here or by an earlier delivery.
    pub acknowledged: Vec<EventId>,
    pub duplicates: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RollupOutcome {
    pub events: usize,
    pub buckets: usize,
}

/// An id kept after its raw event was rolled up, so a redelivery is still a duplicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolledUpEvent {
    pub event_id: EventId,
    pub project_id: Option<ProjectId>,
    /// Whether the project the event counted under is known, as it is for every
    /// event this store rolled up.
    pub scope_known: bool,
}

/// What people call a project and where its code lives. Usage is keyed by the id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub company: Option<String>,
    pub repositories: Vec<String>,
}

pub const MAX_PROJECT_TEXT: usize = 200;
pub const MAX_REPOSITORIES: usize = 20;

impl Project {
    /// The TypeScript `ProjectDetails` rules; the error names the field.
    pub fn new(
        id: ProjectId,
        name: &str,
        company: Option<&str>,
        repositories: Vec<String>,
    ) -> Result<Self, &'static str> {
        let text = |value: &str| {
            let length = value.encode_utf16().count();
            (1..=MAX_PROJECT_TEXT).contains(&length) && !value.chars().any(char::is_control)
        };
        let repository = |url: &String| {
            url.len() <= 300
                && url.strip_prefix("https://").and_then(|rest| rest.split_once('/')).is_some_and(|(host, path)| {
                    !host.is_empty() && !path.is_empty() && !url.contains(char::is_whitespace)
                })
        };
        if !text(name) {
            return Err("name");
        }
        if !company.is_none_or(text) {
            return Err("company");
        }
        if repositories.len() > MAX_REPOSITORIES || !repositories.iter().all(repository) {
            return Err("repositories");
        }
        Ok(Self { id, name: name.to_owned(), company: company.map(str::to_owned), repositories })
    }
}

/// A read token for reports, as its operator sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadTokenSummary {
    pub name: DeviceName,
    pub created_at: Timestamp,
    pub revoked_at: Option<Timestamp>,
}

pub trait InstallationStore {
    fn installation(&self) -> impl Future<Output = StoreResult<Installation>> + Send;
}

pub trait DeviceStore {
    /// The device a token belongs to, unless it was revoked.
    fn device_for_token(
        &self,
        token: TokenDigest,
    ) -> impl Future<Output = StoreResult<Option<AuthenticatedDevice>>> + Send;

    /// `None` when the tenant already has a device of that name.
    fn enroll_device(
        &self,
        tenant: &TenantId,
        device: NewDevice,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<DeviceSummary>>> + Send;

    /// Replaces a device's token and re-enables it, keeping its id. `None` when the
    /// tenant has no device of that name.
    fn rotate_device_token(
        &self,
        tenant: &TenantId,
        name: &DeviceName,
        token: TokenDigest,
    ) -> impl Future<Output = StoreResult<Option<DeviceSummary>>> + Send;

    /// As [`DeviceStore::rotate_device_token`], by id.
    fn issue_device_token(
        &self,
        tenant: &TenantId,
        id: &DeviceId,
        token: TokenDigest,
    ) -> impl Future<Output = StoreResult<Option<DeviceSummary>>> + Send;

    /// Stops accepting the device's token, keeping the first revoke time.
    fn revoke_device(
        &self,
        tenant: &TenantId,
        id: &DeviceId,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<DeviceSummary>>> + Send;

    /// The tenant's devices by name.
    fn devices(&self, tenant: &TenantId) -> impl Future<Output = StoreResult<Vec<DeviceSummary>>> + Send;
}

pub trait UsageStore {
    /// Stores a batch idempotently per `(device_id, event_id)`. Returns only after the
    /// batch is committed; an id stored earlier, raw or rolled up, counts as a duplicate.
    fn ingest(
        &self,
        device: &AuthenticatedDevice,
        events: &[UsageEvent],
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<IngestOutcome>> + Send;

    /// Moves raw events that occurred before `before` into daily rows and time buckets
    /// in one transaction, keeping their ids.
    fn roll_up(&self, before: Timestamp) -> impl Future<Output = StoreResult<RollupOutcome>> + Send;

    fn rolled_up_events(
        &self,
        tenant: &TenantId,
        device: &DeviceId,
    ) -> impl Future<Output = StoreResult<Vec<RolledUpEvent>>> + Send;
}

/// Reports over `[from, to)`. Rolled-up days that overlap the range count whole.
pub trait ReportStore {
    fn usage_report(
        &self,
        tenant: &TenantId,
        range: TimeRange,
    ) -> impl Future<Output = StoreResult<Vec<UsageReportRow>>> + Send;

    fn breakdown(
        &self,
        tenant: &TenantId,
        range: TimeRange,
    ) -> impl Future<Output = StoreResult<Vec<UsageBreakdownRow>>> + Send;

    fn daily(
        &self,
        tenant: &TenantId,
        range: TimeRange,
    ) -> impl Future<Output = StoreResult<Vec<DailyUsageRow>>> + Send;

    fn sessions(&self, tenant: &TenantId, range: TimeRange) -> impl Future<Output = StoreResult<SessionCounts>> + Send;
}

/// List prices are global: they are the provider's, not a tenant's.
pub trait PriceStore {
    /// The price in force at `at` per model, by model; a price still to come is left out.
    fn current_prices(&self, at: Timestamp) -> impl Future<Output = StoreResult<Vec<ModelPrice>>> + Send;

    /// Saves a price, replacing one for the same model and `effective_from`.
    fn save_price(&self, price: ModelPrice) -> impl Future<Output = StoreResult<()>> + Send;
}

pub trait ProjectStore {
    /// The tenant's catalog by id.
    fn projects(&self, tenant: &TenantId) -> impl Future<Output = StoreResult<Vec<Project>>> + Send;

    fn save_project(&self, tenant: &TenantId, project: Project) -> impl Future<Output = StoreResult<()>> + Send;
}

pub trait ReadTokenStore {
    /// `None` when the tenant already has a read token of that name.
    fn create_read_token(
        &self,
        tenant: &TenantId,
        name: &DeviceName,
        token: TokenDigest,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<ReadTokenSummary>>> + Send;

    /// The tenant a read token belongs to, unless it was revoked.
    fn tenant_for_read_token(&self, token: TokenDigest) -> impl Future<Output = StoreResult<Option<TenantId>>> + Send;

    fn revoke_read_token(
        &self,
        tenant: &TenantId,
        name: &DeviceName,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<ReadTokenSummary>>> + Send;

    fn read_tokens(&self, tenant: &TenantId) -> impl Future<Output = StoreResult<Vec<ReadTokenSummary>>> + Send;
}

/// Everything a ledger server needs from its storage.
pub trait Store:
    InstallationStore
    + DeviceStore
    + UsageStore
    + ReportStore
    + PriceStore
    + ProjectStore
    + ReadTokenStore
    + Clone
    + Send
    + Sync
    + 'static
{
}

impl<T> Store for T where
    T: InstallationStore
        + DeviceStore
        + UsageStore
        + ReportStore
        + PriceStore
        + ProjectStore
        + ReadTokenStore
        + Clone
        + Send
        + Sync
        + 'static
{
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_never_print_their_bytes() {
        assert_eq!(format!("{:?}", TokenDigest::of("aul_dev_secret")), "TokenDigest(..)");
        assert_ne!(TokenDigest::of("a"), TokenDigest::of("b"));
    }

    #[test]
    fn projects_follow_the_typescript_rules() {
        let id = ProjectId::parse("acme-web").unwrap();
        let repo = |url: &str| vec![url.to_owned()];
        assert!(Project::new(id.clone(), "Acme web", Some("Acme"), repo("https://github.com/acme/web")).is_ok());
        assert_eq!(Project::new(id.clone(), "", None, vec![]), Err("name"));
        assert_eq!(Project::new(id.clone(), "x", Some(""), vec![]), Err("company"));
        assert_eq!(Project::new(id.clone(), "x", None, repo("http://github.com/a")), Err("repositories"));
        assert_eq!(Project::new(id.clone(), "x", None, repo("https://github.com/")), Err("repositories"));
        assert_eq!(Project::new(id, "x", None, vec!["https://h/x".into(); 21]), Err("repositories"));
    }
}
