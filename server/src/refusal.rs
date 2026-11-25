//! The standard error body (`oss/docs/API_CONVENTIONS.md` §2): `{ "error", "code" }`, always
//! JSON, with a `Retry-After` header on a 429. A 5xx carries only its slug and a generic message;
//! the detail goes to the log.
//!
//! Until the planned `dto` crate owns the envelope types (§8), routes that adopt the convention
//! build their refusals with this.

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

/// A refusal: the HTTP status, a stable `code` clients switch on, and a message they may show.
#[derive(Debug)]
pub struct Refusal {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub retry_after_secs: Option<u64>,
}

impl Refusal {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after_secs: None,
        }
    }

    /// A `429` telling the client how long to wait.
    pub fn rate_limited(code: &'static str, message: impl Into<String>, retry_after: u64) -> Self {
        Self {
            retry_after_secs: Some(retry_after),
            ..Self::new(StatusCode::TOO_MANY_REQUESTS, code, message)
        }
    }

    /// A `500 internal_error`; `context` and `error` go to the log only.
    pub fn internal(context: &str, error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "{context}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal error",
        )
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let body = serde_json::json!({ "error": self.message, "code": self.code });
        let mut response = (self.status, Json(body)).into_response();
        if let Some(secs) = self.retry_after_secs {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, secs.into());
        }
        response
    }
}

/// The success envelope for one object (§1): `{ "data": … }`.
pub fn data<T: serde::Serialize>(status: StatusCode, value: T) -> Response {
    (status, Json(serde_json::json!({ "data": value }))).into_response()
}
