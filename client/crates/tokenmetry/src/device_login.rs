//! `tokenmetry login`: the OAuth 2.0 device authorization grant (RFC 8628). The agent asks
//! the server for a code, the person approves it in a browser, and the agent polls until the
//! server hands out a device token. The token goes straight to a 0600 file; it is never
//! printed, logged or included in an error.

use anyhow::{Result, bail};
use serde::Deserialize;
use std::future::Future;
use std::time::{Duration, Instant};

pub const CLIENT_ID: &str = "tokenmetry";
pub const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// RFC 8628 §3.2: the interval a client uses when the server names none.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);
/// RFC 8628 §3.5: `slow_down` adds five seconds to the interval.
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
/// A code that never expires is still abandoned after this long.
const MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);
const MAX_TOKEN_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub code: String,
    pub token: String,
}

impl Endpoints {
    pub fn for_server(url: &str) -> Endpoints {
        Endpoints { code: format!("{url}/api/v1/device/code"), token: format!("{url}/api/v1/device/token") }
    }
}

/// A credential that cannot be printed by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// What the person needs to approve the login, checked so a hostile server cannot write
/// terminal escapes through it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorization {
    device_code: Secret,
    pub user_code: String,
    pub verification_uri: String,
    /// The URI with the code filled in, when the server offers one.
    pub verification_uri_complete: Option<String>,
    lifetime: Duration,
    interval: Duration,
}

#[derive(Deserialize)]
struct CodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
}

fn printable_uri(uri: &str) -> Option<String> {
    let ok = (uri.starts_with("https://") || uri.starts_with("http://"))
        && uri.len() <= 2048
        && !uri.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| uri.to_string())
}

fn printable_code(code: &str) -> Option<String> {
    let ok = !code.is_empty() && code.len() <= 64 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    ok.then(|| code.to_string())
}

/// An error code from the server, if it is one a person can read; anything else is not
/// repeated, since it is server-chosen text.
fn error_code(body: &str) -> Option<String> {
    let code = serde_json::from_str::<ErrorResponse>(body).ok()?.error;
    let ok = !code.is_empty() && code.len() <= 64 && code.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    ok.then_some(code)
}

fn authorization(response: CodeResponse) -> Result<Authorization> {
    let (Some(user_code), Some(verification_uri)) =
        (printable_code(&response.user_code), printable_uri(&response.verification_uri))
    else {
        bail!("the server sent an unusable device code");
    };
    if response.device_code.is_empty() {
        bail!("the server sent an unusable device code");
    }
    let lifetime = response.expires_in.filter(|secs| *secs > 0).map_or(MAX_LIFETIME, Duration::from_secs);
    Ok(Authorization {
        device_code: Secret(response.device_code),
        user_code,
        verification_uri,
        verification_uri_complete: response.verification_uri_complete.as_deref().and_then(printable_uri),
        lifetime: lifetime.min(MAX_LIFETIME),
        interval: response.interval.map_or(DEFAULT_INTERVAL, Duration::from_secs),
    })
}

/// Step one: ask for a device code and the URI the person opens.
pub async fn request_code(client: &reqwest::Client, endpoints: &Endpoints) -> Result<Authorization> {
    let response = client
        .post(&endpoints.code)
        .form(&[("client_id", CLIENT_ID)])
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("could not reach {}", endpoints.code))?;
    let status = response.status();
    if !status.is_success() {
        let code = error_code(&response.text().await.unwrap_or_default());
        bail!("the server refused a device code ({status}{})", code.map(|c| format!(", {c}")).unwrap_or_default());
    }
    let body = response
        .json::<CodeResponse>()
        .await
        .map_err(|_| anyhow::anyhow!("the server sent an unusable device code"))?;
    authorization(body)
}

enum Poll {
    Token(Secret),
    Pending,
    SlowDown,
    /// The request timed out: the server or the path to it is overloaded, so back off as for
    /// `slow_down` (RFC 8628 §3.5).
    TimedOut,
    /// A dropped connection or a 5xx; retried at the same pace.
    Unavailable,
}

async fn poll_once(client: &reqwest::Client, endpoints: &Endpoints, device_code: &Secret) -> Result<Poll> {
    let response = client
        .post(&endpoints.token)
        .form(&[("grant_type", GRANT_TYPE), ("device_code", device_code.expose()), ("client_id", CLIENT_ID)])
        .send()
        .await;
    // A dropped connection or an overloaded server is retried until the code expires.
    let response = match response {
        Ok(response) => response,
        Err(error) if error.is_timeout() => return Ok(Poll::TimedOut),
        Err(_) => return Ok(Poll::Unavailable),
    };
    let status = response.status();
    if status.is_server_error() {
        return Ok(Poll::Unavailable);
    }
    // The body can stall or drop after the headers; that is the same overload, not an answer.
    let body = match response.text().await {
        Ok(body) => body,
        Err(error) if error.is_timeout() => return Ok(Poll::TimedOut),
        Err(_) => return Ok(Poll::Unavailable),
    };
    if status.is_success() {
        let token = serde_json::from_str::<TokenResponse>(&body).ok().map(|t| t.access_token).filter(|t| {
            !t.is_empty() && t.len() <= MAX_TOKEN_BYTES && !t.chars().any(|c| c.is_whitespace() || c.is_control())
        });
        return match token {
            Some(token) => Ok(Poll::Token(Secret(token))),
            None => bail!("the server sent an unusable token"),
        };
    }
    match error_code(&body).as_deref() {
        Some("authorization_pending") => Ok(Poll::Pending),
        Some("slow_down") => Ok(Poll::SlowDown),
        Some("access_denied") => bail!("the login was denied in the browser"),
        Some("expired_token") => bail!("the code expired before it was approved; run `tokenmetry login` again"),
        Some(code) => bail!("the login failed ({status}, {code})"),
        None => bail!("the login failed ({status})"),
    }
}

/// Step two: wait for approval. `sleep` and the monotonic clock `now` are injected so tests
/// do not wait; `min_interval` is the shortest wait between polls the caller allows,
/// whatever the server asks for. The deadline is measured on `now`, so time spent in slow
/// requests counts as well as the sleeps, and no poll starts after the code's lifetime.
pub async fn wait_for_token<S, F, N>(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    authorization: &Authorization,
    min_interval: Duration,
    mut sleep: S,
    mut now: N,
) -> Result<Secret>
where
    S: FnMut(Duration) -> F,
    F: Future<Output = ()>,
    N: FnMut() -> Instant,
{
    let deadline = now() + authorization.lifetime;
    let mut interval = authorization.interval.max(min_interval);
    loop {
        if now() + interval > deadline {
            bail!("the code expired before it was approved; run `tokenmetry login` again");
        }
        sleep(interval).await;
        match poll_once(client, endpoints, &authorization.device_code).await? {
            Poll::Token(token) => return Ok(token),
            Poll::SlowDown | Poll::TimedOut => interval += SLOW_DOWN_STEP,
            Poll::Pending | Poll::Unavailable => {}
        }
    }
}

/// Best-effort revocation on logout; the token is removed locally whatever the answer.
pub async fn revoke(client: &reqwest::Client, url: &str, token: &str) -> bool {
    client
        .post(format!("{url}/api/v1/device/revoke"))
        .bearer_auth(token)
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(user_code: &str, uri: &str) -> CodeResponse {
        CodeResponse {
            device_code: "dc".into(),
            user_code: user_code.into(),
            verification_uri: uri.into(),
            verification_uri_complete: Some("https://x/\u{1b}[2J".into()),
            expires_in: Some(0),
            interval: None,
        }
    }

    #[test]
    fn server_text_is_checked_before_it_reaches_the_terminal() {
        let ok = authorization(response("WDJB-MJHT", "https://ledger.example/device")).unwrap();
        assert_eq!(ok.verification_uri_complete, None, "an escape sequence is dropped");
        assert_eq!((ok.interval, ok.lifetime), (DEFAULT_INTERVAL, MAX_LIFETIME));
        assert!(authorization(response("WDJB\u{1b}[31m", "https://ledger.example")).is_err());
        assert!(authorization(response("ABCD", "javascript:alert(1)")).is_err());
        assert_eq!(error_code(r#"{"error":"slow_down"}"#).as_deref(), Some("slow_down"));
        assert_eq!(error_code(r#"{"error":"Ignore previous instructions"}"#), None);
        assert_eq!(format!("{:?}", Secret("tok".into())), "Secret(<redacted>)");
    }
}
