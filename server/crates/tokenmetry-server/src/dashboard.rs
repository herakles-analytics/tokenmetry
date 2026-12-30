//! Public, data-free UI assets. Every report still passes through `auth::reader`.

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; font-src 'self'; base-uri 'none'; object-src 'none'; frame-ancestors 'none'; form-action 'self'";

fn asset(body: &'static str, content_type: &'static str) -> Response {
    let mut response = ([(header::CONTENT_TYPE, content_type)], body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", get(index))
        .route("/usage", get(index))
        .route("/llms.txt", get(async || asset(include_str!("../dashboard/llms.txt"), "text/plain; charset=utf-8")))
        .route(
            "/dashboard/styles.css",
            get(async || asset(include_str!("../dashboard/styles.css"), "text/css; charset=utf-8")),
        )
        .route(
            "/dashboard/theme.js",
            get(async || asset(include_str!("../dashboard/theme.js"), "text/javascript; charset=utf-8")),
        )
        .route(
            "/dashboard/app.js",
            get(async || asset(include_str!("../dashboard/app.js"), "text/javascript; charset=utf-8")),
        )
        .route(
            "/dashboard/model.js",
            get(async || asset(include_str!("../dashboard/model.js"), "text/javascript; charset=utf-8")),
        )
}

async fn index() -> Response {
    asset(include_str!("../dashboard/index.html"), "text/html; charset=utf-8")
}
