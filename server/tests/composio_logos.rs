//! The boot refresh of Composio toolkit logos: a toolkit with no logo or the old simple-icons CDN link
//! gets the stored mark, and a logo an admin set, a link or an inline image, stays.
//!
//!   cargo test -p nasiko-server --test composio_logos -- --test-threads=1

mod common;

use nasiko_mcp_gateway::logos;
use nasiko_server::seed::refresh_toolkit_logos;
use serial_test::serial;
use uuid::Uuid;

const CDN_LINK: &str = "https://cdn.jsdelivr.net/npm/simple-icons@latest/icons/slack.svg";

async fn insert_toolkit(server: &common::TestServer, name: &str, logo: Option<&str>) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, name, logo_url, auth_config_id) \
         VALUES ('composio', $1, $2, 'ac_test') RETURNING id",
    )
    .bind(name)
    .bind(logo)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn stored_logo(server: &common::TestServer, id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT logo_url FROM mcp_connectors WHERE id = $1")
        .bind(id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

#[tokio::test]
#[serial]
async fn composio_toolkits_get_their_stored_mark_and_an_admins_logo_stays() {
    let server = common::TestServer::start().await;
    let slack = insert_toolkit(&server, "slack", Some(CDN_LINK)).await;
    let github = insert_toolkit(&server, "github", None).await;
    let gmail = insert_toolkit(&server, "gmail", Some("https://example.com/own.png")).await;
    let notion = insert_toolkit(&server, "notion", Some("data:image/png;base64,AAAA")).await;
    let custom = insert_toolkit(&server, "customkit", Some(CDN_LINK)).await;

    refresh_toolkit_logos(&server.db).await;

    assert_eq!(
        stored_logo(&server, slack).await.as_deref(),
        Some(logos::SLACK),
        "the old CDN link"
    );
    assert_eq!(
        stored_logo(&server, github).await.as_deref(),
        Some(logos::GITHUB),
        "no logo"
    );
    assert_eq!(
        stored_logo(&server, gmail).await.as_deref(),
        Some("https://example.com/own.png"),
        "an admin's link stays"
    );
    assert_eq!(
        stored_logo(&server, notion).await.as_deref(),
        Some("data:image/png;base64,AAAA"),
        "an admin's inline image stays"
    );
    assert_eq!(
        stored_logo(&server, custom).await.as_deref(),
        Some(CDN_LINK),
        "a toolkit the product has no mark for"
    );

    refresh_toolkit_logos(&server.db).await;
    assert_eq!(
        stored_logo(&server, slack).await.as_deref(),
        Some(logos::SLACK),
        "a second run changes nothing"
    );

    server.cleanup().await;
}
