//! Which origins may read this server's responses, and which may also send the
//! session cookie. Hermetic: the CORS layer on a one-route router.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use tower::ServiceExt;

const DASHBOARD: &str = "https://app.example.com";

async fn preflight(origin: &str) -> axum::response::Response {
    let app = Router::new()
        .route("/api/devices", get(|| async { "ok" }))
        .layer(nasiko_server::cors_layer(&[DASHBOARD.to_owned()]));
    app.oneshot(
        Request::builder()
            .method("OPTIONS")
            .uri("/api/devices")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

fn allowed_origin(res: &axum::response::Response) -> Option<&str> {
    res.headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .map(|v| v.to_str().unwrap())
}

fn allows_credentials(res: &axum::response::Response) -> bool {
    res.headers()
        .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        .is_some()
}

/// The companion app's page may call the API with its bearer token, on both
/// platforms, without the operator configuring anything.
#[tokio::test]
async fn a_native_app_shell_may_read_but_never_with_the_cookie() {
    for origin in nasiko_server::NATIVE_APP_ORIGINS {
        let res = preflight(origin).await;
        assert_eq!(res.status(), StatusCode::OK, "{origin}");
        assert_eq!(allowed_origin(&res), Some(origin));
        assert!(
            !allows_credentials(&res),
            "{origin} must not be offered credentials: it does not identify one app"
        );
        let headers = res
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(headers.contains("authorization"), "{headers}");
    }
}

/// An origin the operator listed keeps what it had: it may send the cookie.
#[tokio::test]
async fn a_listed_origin_still_gets_credentials() {
    let res = preflight(DASHBOARD).await;
    assert_eq!(allowed_origin(&res), Some(DASHBOARD));
    assert!(allows_credentials(&res));
}

#[tokio::test]
async fn any_other_origin_gets_nothing() {
    for origin in [
        "https://evil.example.com",
        "tauri://localhost.evil.example.com",
        "http://tauri.localhost:8080",
    ] {
        let res = preflight(origin).await;
        assert_eq!(allowed_origin(&res), None, "{origin}");
        assert!(!allows_credentials(&res), "{origin}");
    }
}
