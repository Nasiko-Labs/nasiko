//! `/api/insights/*`: the insights tools over REST, for the UI and dashboards (TECH-2026-050
//! §6, INS-1). A thin adapter: every rule lives in `nasiko_insights`, the same functions the MCP
//! tools call; this only takes the caller's scope from the session and maps the result to HTTP.
//!
//! - `POST /insights/catalog` — what can be queried and where each dataset's cold tier ends.
//! - `POST /insights/pg` — `{sql, validate?}`: one read-only SELECT over the `insights.*` views.
//! - `POST /insights/lance` — `{sql, validate?}`: one read-only DataFusion SELECT over the Lance
//!   datasets.
//!
//! A result is `{data: QueryResult}`. A refused or failed query is `{error, code}` with the
//! contract's `hint`, `position` and `sqlstate` beside them when known, and the HTTP status of its
//! code (`oss/docs/API_CONVENTIONS.md`). The TRD's `/api/v1/insights/*` path predates that
//! document's no-`/v1` rule, which wins.

use std::time::Instant;

use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use nasiko_insights::catalog::{self, TierBounds};
use nasiko_insights::lance_query::{self, LanceQueryInput};
use nasiko_insights::pg_query::{self, PgQueryInput};
use nasiko_insights::result::{QueryError, code};
use nasiko_insights::scope::Scope;
use serde::Serialize;

use crate::auth::Claims;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/insights/catalog", post(get_catalog))
        .route("/insights/pg", post(run_pg))
        .route("/insights/lance", post(run_lance))
}

#[derive(Serialize)]
struct Envelope<T> {
    data: T,
}

/// `{error, code}`, plus what the contract adds for a query the caller can fix.
#[derive(Serialize)]
struct ErrorBody {
    error: String,
    code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sqlstate: Option<String>,
}

async fn get_catalog(State(state): State<AppState>, claims: Claims) -> Response {
    if let Err(e) = scope(&state, &claims).await {
        return e.into_response();
    }
    match catalog::load(&state.db).await {
        Ok(catalog) => Json(Envelope { data: catalog }).into_response(),
        Err(e) => internal("insights catalog", e).into_response(),
    }
}

async fn run_pg(
    State(state): State<AppState>,
    claims: Claims,
    body: Result<Json<PgQueryInput>, JsonRejection>,
) -> Response {
    let started = Instant::now();
    let Json(input) = match body {
        Ok(body) => body,
        Err(e) => return invalid_arguments(e),
    };
    let scope = match scope(&state, &claims).await {
        Ok(scope) => scope,
        Err(e) => return e.into_response(),
    };
    answer(
        "insights_pg_query",
        pg_query::run(&state.db, &input, &scope).await,
        started,
    )
}

async fn run_lance(
    State(state): State<AppState>,
    claims: Claims,
    body: Result<Json<LanceQueryInput>, JsonRejection>,
) -> Response {
    let started = Instant::now();
    let Json(input) = match body {
        Ok(body) => body,
        Err(e) => return invalid_arguments(e),
    };
    let scope = match scope(&state, &claims).await {
        Ok(scope) => scope,
        Err(e) => return e.into_response(),
    };
    let bounds = match TierBounds::load(&state.db).await {
        Ok(bounds) => bounds,
        Err(e) => return internal("insights_lance_query", e).into_response(),
    };
    let store = state.event_store();
    answer(
        "insights_lance_query",
        lance_query::run(&store, &bounds, &input, &scope).await,
        started,
    )
}

/// The caller's scope, from the session alone (§7), by the rule the MCP tools use.
async fn scope(state: &AppState, claims: &Claims) -> Result<Scope, Failure> {
    let user_id = claims.user_uuid().map_err(|(status, message)| Failure {
        status,
        body: error_body(code::NOT_PERMITTED, message),
    })?;
    Scope::for_user(&state.db, user_id)
        .await
        .map_err(|e| internal("insights scope", e))
}

fn answer<T: Serialize>(tool: &str, result: Result<T, QueryError>, started: Instant) -> Response {
    match result {
        Ok(data) => Json(Envelope { data }).into_response(),
        Err(e) if e.code == code::INTERNAL => {
            // A 5xx body never carries internal text; the operator gets it here.
            tracing::error!(tool, error = %e.message, took_ms = started.elapsed().as_millis() as u64, "insights query failed");
            internal_failure().into_response()
        }
        Err(e) => Failure::from(e).into_response(),
    }
}

/// An error and the HTTP status its code stands for.
struct Failure {
    status: StatusCode,
    body: ErrorBody,
}

impl From<QueryError> for Failure {
    fn from(e: QueryError) -> Self {
        Self {
            status: status_of(&e.code),
            body: ErrorBody {
                error: e.message,
                code: e.code,
                hint: e.hint,
                position: e.position,
                sqlstate: e.sqlstate,
            },
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let limited = self.status == StatusCode::TOO_MANY_REQUESTS;
        let mut response = (self.status, Json(self.body)).into_response();
        if limited {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}

/// The status of an error code: what the caller can fix is a 400, a busy server a 429 or 503.
fn status_of(code: &str) -> StatusCode {
    match code {
        code::INVALID_ARGUMENTS => StatusCode::UNPROCESSABLE_ENTITY,
        code::NOT_PERMITTED => StatusCode::FORBIDDEN,
        code::RATE_LIMITED => StatusCode::TOO_MANY_REQUESTS,
        code::TIMEOUT => StatusCode::GATEWAY_TIMEOUT,
        code::RESOURCE_EXHAUSTED => StatusCode::SERVICE_UNAVAILABLE,
        code::INTERNAL => StatusCode::INTERNAL_SERVER_ERROR,
        // invalid_sql, not_allowed, unknown_relation, unknown_column, narrow_query, scan_limit,
        // query_failed, and any code added later: the query is the problem.
        _ => StatusCode::BAD_REQUEST,
    }
}

fn error_body(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        error: message.into(),
        code: code.to_owned(),
        hint: None,
        position: None,
        sqlstate: None,
    }
}

fn invalid_arguments(e: JsonRejection) -> Response {
    Failure {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        body: error_body(
            code::INVALID_ARGUMENTS,
            format!("invalid arguments: {}", e.body_text()),
        ),
    }
    .into_response()
}

fn internal(what: &str, e: impl std::fmt::Display) -> Failure {
    tracing::error!(error = %e, "{what} failed");
    internal_failure()
}

fn internal_failure() -> Failure {
    Failure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        body: error_body(
            code::INTERNAL,
            "the insights query failed due to an internal error; try again later",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_contract_code_has_a_status() {
        let cases = [
            (code::INVALID_SQL, StatusCode::BAD_REQUEST),
            (code::NOT_ALLOWED, StatusCode::BAD_REQUEST),
            (code::UNKNOWN_RELATION, StatusCode::BAD_REQUEST),
            (code::UNKNOWN_COLUMN, StatusCode::BAD_REQUEST),
            (code::NARROW_QUERY, StatusCode::BAD_REQUEST),
            (code::SCAN_LIMIT, StatusCode::BAD_REQUEST),
            (code::QUERY_FAILED, StatusCode::BAD_REQUEST),
            (code::INVALID_ARGUMENTS, StatusCode::UNPROCESSABLE_ENTITY),
            (code::NOT_PERMITTED, StatusCode::FORBIDDEN),
            (code::RATE_LIMITED, StatusCode::TOO_MANY_REQUESTS),
            (code::TIMEOUT, StatusCode::GATEWAY_TIMEOUT),
            (code::RESOURCE_EXHAUSTED, StatusCode::SERVICE_UNAVAILABLE),
            (code::INTERNAL, StatusCode::INTERNAL_SERVER_ERROR),
        ];
        for (c, status) in cases {
            assert_eq!(status_of(c), status, "{c}");
        }
    }

    #[test]
    fn a_rate_limited_answer_says_when_to_retry() {
        let response = Failure::from(QueryError::new(code::RATE_LIMITED, "busy")).into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    }

    #[tokio::test]
    async fn an_internal_failure_carries_no_internal_text() {
        let response = answer::<()>(
            "t",
            Err(QueryError::new(
                code::INTERNAL,
                "connection to 10.0.0.5 refused",
            )),
            Instant::now(),
        );
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], code::INTERNAL);
        assert!(!body.to_string().contains("10.0.0.5"), "{body}");
    }

    #[tokio::test]
    async fn a_query_mistake_keeps_its_hint_and_position() {
        let error = QueryError {
            hint: Some("did you mean cost_usd?".into()),
            position: Some(8),
            sqlstate: Some("42703".into()),
            ..QueryError::new(code::UNKNOWN_COLUMN, "column \"cost\" does not exist")
        };
        let response = answer::<()>("t", Err(error), Instant::now());
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], code::UNKNOWN_COLUMN);
        assert_eq!(body["position"], 8);
        assert_eq!(body["sqlstate"], "42703");
        assert_eq!(body["hint"], "did you mean cost_usd?");
    }
}
