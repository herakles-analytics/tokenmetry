//! Who a request is. A device token delivers usage; a read token reads one tenant's
//! reports. There are no accounts and no administrator token: on a loopback bind the
//! machine's own users may read and manage the catalog without a token, and anywhere
//! else every read needs a read token and nothing may write over HTTP.
//!
//! A loopback port is reachable from any web page the operator opens. So a tokenless
//! request counts as the operator's only when no browser could have sent it on another
//! site's behalf:
//!
//! - its `Host` is `localhost`, `127.0.0.1` or `[::1]` with the bound port, so a page on a
//!   rebound DNS name cannot read the answers;
//! - an `Origin`, if sent, is `http://` and one of those hosts with that port;
//! - `Sec-Fetch-Site`, if sent, is `same-origin` or `none`, never `same-site` (another
//!   port on localhost) or `cross-site`;
//! - a change to the catalog or devices has `Content-Type: application/json`, which no
//!   form or other simple cross-origin request can send without a preflight. The
//!   server answers no preflight, so such a request is never sent.
//!
//! Token-authenticated requests get none of these restrictions: the token is the proof.

use axum::http::HeaderMap;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use ledger_core::ids::TenantId;
use ledger_store::{AuthenticatedDevice, Store, TokenDigest};

use crate::error::ApiError;
use crate::{AppState, ReadAccess};

const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// What a caller of a read or catalog endpoint may do, and for which tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader {
    pub tenant: TenantId,
    /// The request came without a token to a loopback-only server, so it is the
    /// machine's operator and may also change the catalog and devices.
    pub local_operator: bool,
}

/// The token of a `Bearer` header. A malformed header is refused, never ignored.
fn bearer(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    let Some(value) = headers.get(AUTHORIZATION) else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| ApiError::Unauthorized)?;
    let (scheme, token) = value.split_once(' ').ok_or(ApiError::Unauthorized)?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(ApiError::Unauthorized);
    }
    Ok(Some(token))
}

pub async fn device<S: Store>(state: &AppState<S>, headers: &HeaderMap) -> Result<AuthenticatedDevice, ApiError> {
    let token = bearer(headers)?.ok_or(ApiError::Unauthorized)?;
    state.store.device_for_token(TokenDigest::of(token)).await?.ok_or(ApiError::Unauthorized)
}

pub async fn reader<S: Store>(state: &AppState<S>, headers: &HeaderMap) -> Result<Reader, ApiError> {
    match (bearer(headers)?, state.access) {
        (Some(token), _) => {
            let tenant = state.store.tenant_for_read_token(TokenDigest::of(token)).await?;
            tenant.map(|tenant| Reader { tenant, local_operator: false }).ok_or(ApiError::Unauthorized)
        }
        (None, ReadAccess::LoopbackOpen { port }) => {
            local_browser_context(headers, port)?;
            Ok(Reader { tenant: state.installation.id.clone(), local_operator: true })
        }
        (None, ReadAccess::TokenRequired) => Err(ApiError::Unauthorized),
    }
}

/// A caller that may change the catalog or devices: only the local operator, with a
/// JSON body type that a cross-origin page cannot send without a preflight.
pub async fn operator<S: Store>(state: &AppState<S>, headers: &HeaderMap) -> Result<TenantId, ApiError> {
    let reader = reader(state, headers).await?;
    let tenant = reader.local_operator.then_some(reader.tenant).ok_or(ApiError::Forbidden)?;
    is_json(headers).then_some(tenant).ok_or(ApiError::UnsupportedMediaType)
}

/// Refuses a tokenless request that a browser may have sent for another site; see the
/// module documentation.
fn local_browser_context(headers: &HeaderMap, port: u16) -> Result<(), ApiError> {
    let text = |name| headers.get(name).map(|value| value.to_str().map_err(|_| ApiError::Forbidden)).transpose();
    let host = text(HOST.as_str())?.is_some_and(|host| is_loopback_authority(host, port));
    let origin = text(ORIGIN.as_str())?.is_none_or(|origin| {
        origin.strip_prefix("http://").is_some_and(|authority| is_loopback_authority(authority, port))
    });
    let fetch_site = text(SEC_FETCH_SITE)?
        .is_none_or(|site| site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none"));
    (host && origin && fetch_site).then_some(()).ok_or(ApiError::Forbidden)
}

/// `localhost`, `127.0.0.1` or `[::1]`, any case, with `port` written out (or left
/// out only for 80, as browsers do). Nothing else: no path, user or trailing dot.
fn is_loopback_authority(authority: &str, port: u16) -> bool {
    let (host, written_port) = match authority.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, "")) => (host, None),
            Some((host, rest)) => match rest.strip_prefix(':') {
                Some(written) => (host, Some(written)),
                None => return false,
            },
            None => return false,
        },
        None => match authority.split_once(':') {
            Some((host, written)) => (host, Some(written)),
            None => (authority, None),
        },
    };
    let loopback = ["localhost", "127.0.0.1", "::1"].iter().any(|name| host.eq_ignore_ascii_case(name));
    let port_matches = match written_port {
        Some(written) => {
            !written.is_empty() && written.bytes().all(|byte| byte.is_ascii_digit()) && written.parse() == Ok(port)
        }
        None => port == 80,
    };
    loopback && port_matches
}

/// `application/json`, any case, with or without parameters such as a charset.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn bearer_accepts_only_a_bearer_token() {
        assert_eq!(bearer(&HeaderMap::new()), Ok(None));
        assert_eq!(bearer(&headers("Bearer aul_dev_x")), Ok(Some("aul_dev_x")));
        assert_eq!(bearer(&headers("bearer aul_dev_x")), Ok(Some("aul_dev_x")));
        assert_eq!(bearer(&headers("Basic abc")), Err(ApiError::Unauthorized));
        assert_eq!(bearer(&headers("Bearer ")), Err(ApiError::Unauthorized));
        assert_eq!(bearer(&headers("aul_dev_x")), Err(ApiError::Unauthorized));
    }
}
