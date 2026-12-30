//! The self-hosted ledger server: the `/api/v1` ingest and report contract of the
//! TypeScript server, over a [`ledger_store::Store`]. It has no accounts and no
//! administrator token; see [`auth`] for who may do what.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::http::HeaderValue;
use axum::http::header::{CACHE_CONTROL, X_CONTENT_TYPE_OPTIONS};
use axum::response::Response;
use axum::routing::{get, post, put};
use ledger_core::rollup::rollup_cutoff;
use ledger_core::time::Timestamp;
use ledger_store::{Installation, RollupOutcome, Store, StoreResult};

pub mod api;
pub mod auth;
mod dashboard;
pub mod error;
pub mod tokens;

use error::ApiError;

/// Whether reads need a read token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadAccess {
    /// Loopback bind: requests without a token are the machine's operator, when a
    /// browser cannot have sent them for another site (see [`auth`]). `port` is the
    /// bound port, which a local `Host` and `Origin` must name.
    LoopbackOpen { port: u16 },
    /// Any other bind, or asked for: every read needs a read token and nothing
    /// may change the catalog or devices over HTTP.
    TokenRequired,
}

impl ReadAccess {
    /// A loopback address alone does not prove every caller is local (a reverse proxy
    /// on the same host forwards remote requests), so the operator can still ask for tokens.
    /// `address` is the bound address, so a requested port 0 is already resolved.
    pub fn for_bind(address: SocketAddr, require_read_token: bool) -> Self {
        if address.ip().is_loopback() && !require_read_token {
            Self::LoopbackOpen { port: address.port() }
        } else {
            Self::TokenRequired
        }
    }
}

pub type Clock = Arc<dyn Fn() -> Option<Timestamp> + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis();
        Timestamp::from_millis(i64::try_from(millis).ok()?)
    })
}

#[derive(Clone)]
pub struct AppState<S> {
    pub store: S,
    /// Read once at start: the one installation row never changes while serving.
    pub installation: Installation,
    pub access: ReadAccess,
    pub clock: Clock,
}

impl<S: Store> AppState<S> {
    pub async fn new(store: S, access: ReadAccess, clock: Clock) -> StoreResult<Self> {
        let installation = store.installation().await?;
        Ok(Self { store, installation, access, clock })
    }

    pub fn now(&self) -> Result<Timestamp, ApiError> {
        (self.clock)().ok_or(ApiError::Internal { operation: "clock" })
    }
}

pub fn router<S: Store>(state: AppState<S>) -> Router {
    Router::new()
        .merge(dashboard::routes())
        .route("/health", get(api::health))
        .route("/api/v1/installation", get(api::installation::<S>))
        .route("/api/v1/ingest", post(api::ingest::<S>))
        .route("/api/v1/reports/usage", get(api::usage_report::<S>))
        .route("/api/v1/reports/breakdown", get(api::breakdown::<S>))
        .route("/api/v1/reports/daily", get(api::daily::<S>))
        .route("/api/v1/reports/sessions", get(api::sessions::<S>))
        .route("/api/v1/prices", get(api::prices::<S>))
        .route("/api/v1/projects", get(api::projects::<S>))
        .route("/api/v1/projects/{project_id}", put(api::save_project::<S>))
        .route("/api/v1/devices", get(api::devices::<S>).post(api::enroll_device::<S>))
        .route("/api/v1/devices/{device_id}/token", post(api::issue_device_token::<S>))
        .route("/api/v1/devices/{device_id}/revoke", post(api::revoke_device::<S>))
        .layer(axum::middleware::map_response(private_headers))
        .with_state(state)
}

/// Usage and tokens are private: never cached, never sniffed into another type.
async fn private_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// Rolls raw events older than the retention window into daily rows. `None` when
/// retention is off (zero days) or the cutoff cannot be computed.
pub async fn roll_up_once<S: Store>(
    store: &S,
    now: Timestamp,
    retention_days: u32,
) -> StoreResult<Option<RollupOutcome>> {
    match rollup_cutoff(now, retention_days) {
        Some(cutoff) => store.roll_up(cutoff).await.map(Some),
        None => Ok(None),
    }
}

/// Runs [`roll_up_once`] at start and then every `interval`, until the task is dropped.
pub async fn retention_loop<S: Store>(store: S, clock: Clock, retention_days: u32, interval: Duration) {
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let Some(now) = clock() else {
            tracing::error!("system clock is out of range; rollup skipped");
            continue;
        };
        match roll_up_once(&store, now, retention_days).await {
            Ok(Some(outcome)) if outcome.events > 0 => {
                tracing::info!(events = outcome.events, buckets = outcome.buckets, "rolled up raw usage");
            }
            Ok(_) => {}
            Err(error) => tracing::error!(error = %error, "rollup failed; it is retried on the next interval"),
        }
    }
}

/// Serves until `shutdown` resolves, then finishes in-flight requests.
pub async fn serve<S: Store>(
    listener: tokio::net::TcpListener,
    state: AppState<S>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(state)).with_graceful_shutdown(shutdown).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_loopback_bind_is_open() {
        let at = |text: &str| text.parse::<SocketAddr>().unwrap();
        assert_eq!(ReadAccess::for_bind(at("127.0.0.1:8788"), false), ReadAccess::LoopbackOpen { port: 8788 });
        assert_eq!(ReadAccess::for_bind(at("[::1]:8788"), false), ReadAccess::LoopbackOpen { port: 8788 });
        assert_eq!(ReadAccess::for_bind(at("127.0.0.1:8788"), true), ReadAccess::TokenRequired);
        assert_eq!(ReadAccess::for_bind(at("0.0.0.0:8788"), false), ReadAccess::TokenRequired);
        assert_eq!(ReadAccess::for_bind(at("192.168.1.2:8788"), false), ReadAccess::TokenRequired);
        assert_eq!(ReadAccess::for_bind(at("127.0.0.1:9000"), false), ReadAccess::LoopbackOpen { port: 9000 });
    }
}
