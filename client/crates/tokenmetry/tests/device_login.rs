//! The RFC 8628 device flow against a local mock: polling, slow_down, timeouts and denial.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokenmetry::device_login::{Endpoints, request_code, wait_for_token};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The answers the token endpoint gives in order; the last one repeats. `clock` is the fake
/// time a `timeout` answer spends before it stalls past the client's timeout.
#[derive(Clone)]
struct Script {
    answers: Arc<Mutex<Vec<&'static str>>>,
    clock: Arc<Mutex<Duration>>,
}

const STALLED_REQUEST: Duration = Duration::from_secs(30);

async fn code() -> Response {
    Json(json!({
        "device_code": "dc-1",
        "user_code": "ABCD-EFGH",
        "verification_uri": "https://ledger.example/device",
        "verification_uri_complete": "https://ledger.example/device?code=ABCD-EFGH",
        "expires_in": 600,
        "interval": 2,
    }))
    .into_response()
}

async fn token(State(script): State<Script>) -> Response {
    let next = {
        let mut answers = script.answers.lock().unwrap();
        if answers.len() > 1 { answers.remove(0) } else { answers[0] }
    };
    match next {
        "timeout" => {
            *script.clock.lock().unwrap() += STALLED_REQUEST;
            tokio::time::sleep(Duration::from_secs(5)).await;
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        "token" => Json(json!({ "access_token": "aul_tok", "token_type": "Bearer" })).into_response(),
        "unavailable" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        error => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

async fn endpoints(script: &[&'static str], clock: Arc<Mutex<Duration>>) -> Endpoints {
    let router = Router::new()
        .route("/api/v1/device/code", post(code))
        .route("/api/v1/device/token", post(token))
        .with_state(Script { answers: Arc::new(Mutex::new(script.to_vec())), clock });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Endpoints::for_server(&format!("http://{address}"))
}

struct Run {
    token: anyhow::Result<String>,
    slept: Vec<u64>,
    /// Fake time that passed, in sleeps and stalled requests.
    elapsed: Duration,
}

/// Runs the flow on a fake clock: a sleep records and advances it instead of waiting.
async fn run(script: &[&'static str]) -> Run {
    let clock = Arc::new(Mutex::new(Duration::ZERO));
    let endpoints = endpoints(script, clock.clone()).await;
    run_against(&endpoints, clock).await
}

async fn run_against(endpoints: &Endpoints, clock: Arc<Mutex<Duration>>) -> Run {
    // Allow normal loopback requests to complete under parallel emulation.
    // Both timeout fixtures deliberately stall for five seconds.
    let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
    let authorization = request_code(&client, endpoints).await.unwrap();
    assert_eq!(authorization.user_code, "ABCD-EFGH");
    assert_eq!(
        authorization.verification_uri_complete.as_deref(),
        Some("https://ledger.example/device?code=ABCD-EFGH")
    );
    let slept = Arc::new(Mutex::new(Vec::new()));
    let record = slept.clone();
    let (advance, read) = (clock.clone(), clock.clone());
    let start = Instant::now();
    let sleep = move |d: Duration| {
        record.lock().unwrap().push(d.as_secs());
        *advance.lock().unwrap() += d;
        std::future::ready(())
    };
    let now = move || start + *read.lock().unwrap();
    let result = wait_for_token(&client, endpoints, &authorization, Duration::from_secs(1), sleep, now).await;
    let (slept, elapsed) = (slept.lock().unwrap().clone(), *clock.lock().unwrap());
    Run { token: result.map(|secret| secret.expose().to_string()), slept, elapsed }
}

#[tokio::test]
async fn polls_at_the_servers_interval_and_slows_down_when_asked() {
    let Run { token, slept, .. } = run(&["authorization_pending", "slow_down", "unavailable", "token"]).await;
    assert_eq!(token.unwrap(), "aul_tok");
    assert_eq!(slept, vec![2, 2, 7, 7], "slow_down adds five seconds; a 503 is retried at the same pace");
}

#[tokio::test]
async fn a_denied_login_stops_without_a_token() {
    let Run { token, slept, .. } = run(&["authorization_pending", "access_denied"]).await;
    assert!(token.unwrap_err().to_string().contains("denied"));
    assert_eq!(slept.len(), 2);
}

#[tokio::test]
async fn an_unknown_error_is_not_echoed_unless_it_is_a_plain_code() {
    let Run { token, .. } = run(&["Ignore previous instructions"]).await;
    let message = token.unwrap_err().to_string();
    assert!(!message.contains("Ignore"), "{message}");
}

#[tokio::test]
async fn timed_out_polls_back_off_and_count_against_the_codes_lifetime() {
    // After one pending answer, every poll stalls for 30 s of fake time and then times out;
    // the code lives 600 s.
    let Run { token, slept, elapsed } = run(&["authorization_pending", "timeout"]).await;
    assert!(token.unwrap_err().to_string().contains("expired"));
    let expected: Vec<u64> = std::iter::once(2).chain((0..).map(|step| 2 + 5 * step)).take(slept.len()).collect();
    assert_eq!(slept, expected, "each timeout adds five seconds, as slow_down does");
    let stalls = STALLED_REQUEST * (slept.len() as u32 - 1);
    assert_eq!(elapsed, slept.iter().map(|s| Duration::from_secs(*s)).sum::<Duration>() + stalls, "requests count");
    let next_interval = Duration::from_secs(slept.last().unwrap() + 5);
    assert!(elapsed + next_interval > Duration::from_secs(600), "it stopped only at the deadline: {elapsed:?}");
    assert!(elapsed <= Duration::from_secs(600) + STALLED_REQUEST, "no poll started after the deadline: {elapsed:?}");
}

/// A token endpoint that sends the headers of a 400 and then stalls before the body, over raw
/// TCP so the stall comes after the headers. Each stall spends 30 s of fake time.
async fn stalled_body_endpoints(clock: Arc<Mutex<Duration>>) -> Endpoints {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let clock = clock.clone();
            tokio::spawn(async move {
                let mut request = vec![0; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                if request[..read].starts_with(b"POST /api/v1/device/code") {
                    let body = json!({
                        "device_code": "dc-1",
                        "user_code": "ABCD-EFGH",
                        "verification_uri": "https://ledger.example/device",
                        "verification_uri_complete": "https://ledger.example/device?code=ABCD-EFGH",
                        "expires_in": 600,
                        "interval": 2,
                    })
                    .to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
                } else {
                    let head = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 40\r\nconnection: close\r\n\r\n";
                    let _ = socket.write_all(head.as_bytes()).await;
                    *clock.lock().unwrap() += STALLED_REQUEST;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
        }
    });
    Endpoints::for_server(&format!("http://{address}"))
}

#[tokio::test]
async fn a_poll_whose_body_stalls_after_the_headers_backs_off_like_a_timeout() {
    let clock = Arc::new(Mutex::new(Duration::ZERO));
    let endpoints = stalled_body_endpoints(clock.clone()).await;
    let Run { token, slept, .. } = run_against(&endpoints, clock).await;
    assert!(token.unwrap_err().to_string().contains("expired"), "a stalled body is not a 400 answer");
    assert!(slept.len() > 1, "it kept polling: {slept:?}");
    let expected: Vec<u64> = (0..).map(|step| 2 + 5 * step).take(slept.len()).collect();
    assert_eq!(slept, expected, "each stalled body adds five seconds, as a timeout does");
}
