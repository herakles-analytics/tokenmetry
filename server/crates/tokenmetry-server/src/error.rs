//! Error answers. Bodies name a code and, for a refused request, the field at fault;
//! they never quote a submitted value or a storage error's text.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ledger_store::StoreError;
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    BadRequest {
        code: &'static str,
        message: String,
    },
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    /// A change to the catalog or devices without `Content-Type: application/json`.
    UnsupportedMediaType,
    Internal {
        operation: &'static str,
    },
}

impl ApiError {
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::BadRequest { code, message: message.into() }
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            // The device authenticated, then was revoked before its batch committed.
            StoreError::UnknownDevice => Self::Unauthorized,
            StoreError::UnknownTenant => Self::Forbidden,
            StoreError::Storage { operation, .. } => {
                // The store's text is fixed and holds no values, so it may be logged.
                tracing::error!(error = %error, "storage failed");
                Self::Internal { operation }
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::BadRequest { code, message } => {
                (StatusCode::BAD_REQUEST, json!({ "error": code, "message": message }))
            }
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
            Self::Forbidden => (StatusCode::FORBIDDEN, json!({ "error": "forbidden" })),
            Self::NotFound => (StatusCode::NOT_FOUND, json!({ "error": "not_found" })),
            Self::Conflict => (StatusCode::CONFLICT, json!({ "error": "conflict" })),
            Self::UnsupportedMediaType => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, json!({ "error": "unsupported_media_type" }))
            }
            Self::Internal { operation } => {
                (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "internal", "operation": operation }))
            }
        };
        (status, Json(body)).into_response()
    }
}
