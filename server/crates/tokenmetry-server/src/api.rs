//! The `/api/v1` handlers, answering with the TypeScript server's shapes so the agent
//! and the dashboard need no changes.

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use ledger_core::event::parse_batch;
use ledger_core::ids::{DeviceId, DeviceName, EventId, ProjectId, TenantId};
use ledger_core::pricing::ModelPrice;
use ledger_core::report::{DailyUsageRow, SessionCounts, UsageBreakdownRow, UsageReportRow};
use ledger_core::time::{TimeRange, Timestamp};
use ledger_store::{DeviceSummary, NewDevice, Project, Store};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth;
use crate::error::ApiError;
use crate::tokens::{self, TokenKind};

type ApiResult<T> = Result<Json<T>, ApiError>;

pub async fn health() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationAnswer {
    installation_id: TenantId,
    organization_name: String,
    device_id: DeviceId,
}

/// The backend identity an agent pins. A device sees its tenant as the installation.
pub async fn installation<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
) -> ApiResult<InstallationAnswer> {
    let device = auth::device(&state, &headers).await?;
    Ok(Json(InstallationAnswer {
        installation_id: device.tenant,
        organization_name: state.installation.organization_name.clone(),
        device_id: device.device_id,
    }))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestAnswer {
    installation_id: TenantId,
    acknowledged: Vec<EventId>,
    duplicates: usize,
}

/// Stores a batch and answers only after it is committed. A batch with any unusable
/// event is refused whole, naming the event and field, so the agent can isolate it.
pub async fn ingest<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<IngestAnswer> {
    let device = auth::device(&state, &headers).await?;
    let body: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("invalid_json", "the body is not valid JSON"))?;
    let batch = parse_batch(&body).map_err(|error| ApiError::bad_request("invalid_batch", error.to_string()))?;
    let outcome = state.store.ingest(&device, &batch.events, state.now()?).await?;
    tracing::info!(
        events = batch.events.len(),
        duplicates = outcome.duplicates,
        dropped_labels = batch.dropped_labels,
        "ingested usage batch"
    );
    Ok(Json(IngestAnswer {
        installation_id: device.tenant,
        acknowledged: outcome.acknowledged,
        duplicates: outcome.duplicates,
    }))
}

#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    from: Option<String>,
    to: Option<String>,
}

fn range(query: Result<Query<RangeQuery>, QueryRejection>) -> Result<TimeRange, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::bad_request("invalid_query", "the query string is malformed"))?;
    let instant = |value: Option<String>, name: &'static str| {
        value
            .as_deref()
            .and_then(Timestamp::parse_rfc3339)
            .ok_or_else(|| ApiError::bad_request("invalid_query", format!("{name} must be an RFC 3339 instant")))
    };
    let (from, to) = (instant(query.from, "from")?, instant(query.to, "to")?);
    TimeRange::new(from, to).ok_or_else(|| ApiError::bad_request("invalid_query", "from must be before to"))
}

/// A report over `[from, to)` for the caller's tenant, as the TypeScript server wraps it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report<T> {
    installation_id: TenantId,
    from: Timestamp,
    to: Timestamp,
    #[serde(flatten)]
    body: T,
}

impl<T> Report<T> {
    fn new(tenant: TenantId, range: TimeRange, body: T) -> Json<Self> {
        Json(Self { installation_id: tenant, from: range.from(), to: range.to(), body })
    }
}

#[derive(Debug, Serialize)]
pub struct Rows<T> {
    rows: Vec<T>,
}

#[derive(Debug, Serialize)]
pub struct RowsWithProjects<T> {
    rows: Vec<T>,
    projects: Vec<Project>,
}

pub async fn usage_report<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    query: Result<Query<RangeQuery>, QueryRejection>,
) -> ApiResult<Report<Rows<UsageReportRow>>> {
    let tenant = auth::reader(&state, &headers).await?.tenant;
    let range = range(query)?;
    let rows = state.store.usage_report(&tenant, range).await?;
    Ok(Report::new(tenant, range, Rows { rows }))
}

pub async fn breakdown<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    query: Result<Query<RangeQuery>, QueryRejection>,
) -> ApiResult<Report<RowsWithProjects<UsageBreakdownRow>>> {
    let tenant = auth::reader(&state, &headers).await?.tenant;
    let range = range(query)?;
    let rows = state.store.breakdown(&tenant, range).await?;
    let projects = state.store.projects(&tenant).await?;
    Ok(Report::new(tenant, range, RowsWithProjects { rows, projects }))
}

pub async fn daily<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    query: Result<Query<RangeQuery>, QueryRejection>,
) -> ApiResult<Report<RowsWithProjects<DailyUsageRow>>> {
    let tenant = auth::reader(&state, &headers).await?.tenant;
    let range = range(query)?;
    let rows = state.store.daily(&tenant, range).await?;
    let projects = state.store.projects(&tenant).await?;
    Ok(Report::new(tenant, range, RowsWithProjects { rows, projects }))
}

pub async fn sessions<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    query: Result<Query<RangeQuery>, QueryRejection>,
) -> ApiResult<Report<SessionCounts>> {
    let tenant = auth::reader(&state, &headers).await?.tenant;
    let range = range(query)?;
    let counts = state.store.sessions(&tenant, range).await?;
    Ok(Report::new(tenant, range, counts))
}

pub async fn prices<S: Store>(State(state): State<AppState<S>>, headers: HeaderMap) -> ApiResult<Vec<ModelPrice>> {
    auth::reader(&state, &headers).await?;
    Ok(Json(state.store.current_prices(state.now()?).await?))
}

pub async fn projects<S: Store>(State(state): State<AppState<S>>, headers: HeaderMap) -> ApiResult<Vec<Project>> {
    let tenant = auth::reader(&state, &headers).await?.tenant;
    Ok(Json(state.store.projects(&tenant).await?))
}

#[derive(Debug, Deserialize)]
pub struct ProjectDetails {
    name: String,
    company: Option<String>,
    repositories: Vec<String>,
}

pub async fn save_project<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    Path(project_id): Path<String>,
    body: Bytes,
) -> ApiResult<Project> {
    let tenant = auth::operator(&state, &headers).await?;
    let id = ProjectId::parse(&project_id)
        .ok_or_else(|| ApiError::bad_request("invalid_project", "projectId is invalid"))?;
    let details: ProjectDetails = serde_json::from_slice(&body).map_err(|_| {
        ApiError::bad_request("invalid_body", "the body must be an object with name, company and repositories")
    })?;
    let project = Project::new(id, &details.name, details.company.as_deref(), details.repositories)
        .map_err(|field| ApiError::bad_request("invalid_project", format!("{field} is invalid")))?;
    state.store.save_project(&tenant, project.clone()).await?;
    Ok(Json(project))
}

pub async fn devices<S: Store>(State(state): State<AppState<S>>, headers: HeaderMap) -> ApiResult<Vec<DeviceSummary>> {
    let tenant = auth::reader(&state, &headers).await?.tenant;
    Ok(Json(state.store.devices(&tenant).await?))
}

#[derive(Debug, Deserialize)]
pub struct NewDeviceBody {
    name: String,
}

/// A device with its token, which is shown this once.
#[derive(Debug, Serialize)]
pub struct IssuedDevice {
    device: DeviceSummary,
    token: String,
}

fn issued(device: DeviceSummary, token: tokens::IssuedToken) -> Json<IssuedDevice> {
    Json(IssuedDevice { device, token: token.secret })
}

fn token(kind: TokenKind) -> Result<tokens::IssuedToken, ApiError> {
    tokens::issue(kind).map_err(|_| ApiError::Internal { operation: "random" })
}

pub async fn enroll_device<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<IssuedDevice> {
    let tenant = auth::operator(&state, &headers).await?;
    let body: NewDeviceBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("invalid_body", "the body must be an object with a name"))?;
    let name =
        DeviceName::parse(&body.name).ok_or_else(|| ApiError::bad_request("invalid_device", "name is invalid"))?;
    let id = tokens::new_device_id().map_err(|_| ApiError::Internal { operation: "random" })?;
    let token = token(TokenKind::Device)?;
    let device = state.store.enroll_device(&tenant, NewDevice { id, name, token: token.digest }, state.now()?).await?;
    device.map(|device| issued(device, token)).ok_or(ApiError::Conflict)
}

fn device_id(text: &str) -> Result<DeviceId, ApiError> {
    DeviceId::parse_any_case(text).ok_or_else(|| ApiError::bad_request("invalid_device", "deviceId is invalid"))
}

/// Replaces a lost or rejected token and keeps the device id, so queued events still
/// deduplicate against what the device already delivered.
pub async fn issue_device_token<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<IssuedDevice> {
    let tenant = auth::operator(&state, &headers).await?;
    let id = device_id(&id)?;
    let token = token(TokenKind::Device)?;
    let device = state.store.issue_device_token(&tenant, &id, token.digest).await?;
    device.map(|device| issued(device, token)).ok_or(ApiError::NotFound)
}

pub async fn revoke_device<S: Store>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<DeviceSummary> {
    let tenant = auth::operator(&state, &headers).await?;
    let id = device_id(&id)?;
    let device = state.store.revoke_device(&tenant, &id, state.now()?).await?;
    device.map(Json).ok_or(ApiError::NotFound)
}
