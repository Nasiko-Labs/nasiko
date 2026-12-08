//! Releasing what no push finished: blobs claimed with no manifest naming
//! them, and upload sessions left open.
//!
//! A push uploads its blobs before its manifest, so a claimed blob with no
//! manifest is normal for the length of a push — and permanent when the push
//! is interrupted or its manifest refused. The sweep must release the second
//! without ever touching the first.
//!
//! Needs Postgres — `DATABASE_URL` must point at one (`just infra` provides it).

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::{MANIFEST_TYPE, publish, state, state_with_blobs};
use nasiko_oci::OciState;
use nasiko_oci::ops::{blobs, manifests};
use serde_json::json;
use sqlx::PgPool;

const WEEK: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Make every claim in `repository` look `days` old.
async fn age(state: &OciState, repository: &str, days: i32) {
    sqlx::query(
        "UPDATE oci_blob_refs SET created_at = NOW() - make_interval(days => $2)
          WHERE repository = $1",
    )
    .bind(repository)
    .bind(days)
    .execute(&state.pool)
    .await
    .unwrap();
}

async fn claims(state: &OciState, digest: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT repository FROM oci_blob_refs WHERE digest = $1 ORDER BY 1")
        .bind(digest)
        .fetch_all(&state.pool)
        .await
        .unwrap()
}

/// A version in `repository` whose one layer is `layer`.
async fn publish_version(state: &OciState, repository: &str, tag: &str, layer: &str) -> String {
    let config = publish(state, repository, "{}").await;
    let layer_digest = publish(state, repository, layer).await;
    let manifest = json!({
        "schemaVersion": 2, "mediaType": MANIFEST_TYPE,
        "config": { "mediaType": "application/octet-stream", "digest": config, "size": 2 },
        "layers": [{ "mediaType": "application/octet-stream", "digest": layer_digest,
                     "size": layer.len() }],
    });
    manifests::put_manifest(
        state,
        repository,
        tag,
        MANIFEST_TYPE,
        &serde_json::to_vec(&manifest).unwrap(),
    )
    .await
    .unwrap();
    layer_digest
}

#[sqlx::test(migrations = "../migrations")]
async fn a_blob_no_manifest_names_is_released_after_the_grace_period(pool: PgPool) {
    let state = state(pool);
    let abandoned = publish(&state, "acme/app", "a push that never finished").await;
    age(&state, "acme/app", 8).await;

    let report = blobs::sweep_unreferenced(&state, WEEK).await.unwrap();

    assert_eq!((report.released, report.reclaimed), (1, 1));
    assert!(claims(&state, &abandoned).await.is_empty());
    assert!(!state.storage.blob_exists(&abandoned).await);
}

#[sqlx::test(migrations = "../migrations")]
async fn the_sweep_leaves_published_recent_and_shared_blobs_alone(pool: PgPool) {
    let state = state(pool);
    let published = publish_version(&state, "acme/app", "1.0.0", "a published layer").await;
    let shared = publish(&state, "acme/app", "also in beta").await;
    publish_version(&state, "beta/app", "1.0.0", "also in beta").await;
    age(&state, "acme/app", 30).await;
    let recent = publish(&state, "acme/app", "a push in progress").await;

    let report = blobs::sweep_unreferenced(&state, WEEK).await.unwrap();

    // Only acme's stale, unnamed claim on the shared layer goes — and since
    // beta still claims it, its bytes stay.
    assert_eq!((report.released, report.reclaimed), (1, 0));
    assert_eq!(claims(&state, &published).await, ["acme/app"]);
    assert_eq!(claims(&state, &recent).await, ["acme/app"]);
    assert_eq!(claims(&state, &shared).await, ["beta/app"]);
    assert!(state.storage.blob_exists(&shared).await);
    blobs::get_blob_bytes(&state, "acme/app", &published)
        .await
        .expect("a published version must still pull");
}

#[sqlx::test(migrations = "../migrations")]
async fn uploading_a_blob_again_restarts_its_grace_period(pool: PgPool) {
    let state = state(pool);
    let digest = publish(&state, "acme/app", "re-pushed layer").await;
    age(&state, "acme/app", 8).await;

    // A new push of the same bytes claims them again before its manifest.
    publish(&state, "acme/app", "re-pushed layer").await;
    let report = blobs::sweep_unreferenced(&state, WEEK).await.unwrap();

    assert_eq!(report.released, 0);
    assert_eq!(claims(&state, &digest).await, ["acme/app"]);
}

#[sqlx::test(migrations = "../migrations")]
async fn stale_upload_sessions_expire_with_their_staged_chunks(pool: PgPool) {
    let (state, stored) = state_with_blobs(pool);
    let stale = blobs::initiate_upload(&state, "acme/app").await.unwrap();
    blobs::append_chunk(&state, "acme/app", stale, Bytes::from_static(b"half"), None)
        .await
        .unwrap();
    let live = blobs::initiate_upload(&state, "acme/app").await.unwrap();
    sqlx::query("UPDATE oci_uploads SET created_at = NOW() - INTERVAL '8 days' WHERE uuid = $1")
        .bind(stale)
        .execute(&state.pool)
        .await
        .unwrap();

    let report = blobs::sweep_unreferenced(&state, WEEK).await.unwrap();

    assert_eq!(report.expired_uploads, 1);
    assert_eq!(stored.count_containing(&stale.to_string()), 0);
    assert!(
        blobs::upload_offset(&state, "acme/app", stale)
            .await
            .is_err()
    );
    assert!(blobs::upload_offset(&state, "acme/app", live).await.is_ok());
}

#[sqlx::test(migrations = "../migrations")]
async fn a_chunk_for_a_vanished_session_is_not_kept(pool: PgPool) {
    let (state, stored) = state_with_blobs(pool);
    let upload = blobs::initiate_upload(&state, "acme/app").await.unwrap();
    blobs::append_chunk(
        &state,
        "acme/app",
        upload,
        Bytes::from_static(b"part"),
        None,
    )
    .await
    .unwrap();
    // Expired by another instance's sweep.
    sqlx::query("DELETE FROM oci_uploads WHERE uuid = $1")
        .bind(upload)
        .execute(&state.pool)
        .await
        .unwrap();

    let next = blobs::append_chunk(
        &state,
        "acme/app",
        upload,
        Bytes::from_static(b"more"),
        None,
    );
    assert!(next.await.is_err());
    // Only the first chunk, which was committed before the row went, is left;
    // the refused one removed its own object.
    assert_eq!(stored.count_containing(&upload.to_string()), 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn releasing_a_refused_layer_keeps_one_a_version_uses(pool: PgPool) {
    let state = state(pool);
    let in_use = publish_version(&state, "acme/app", "1.0.0", "already published").await;
    let refused = publish(&state, "acme/app", "a refused layer").await;

    blobs::release_unreferenced(&state, "acme/app", vec![in_use.clone(), refused.clone()])
        .await
        .unwrap();

    assert_eq!(claims(&state, &in_use).await, ["acme/app"]);
    assert!(claims(&state, &refused).await.is_empty());
    assert!(!state.storage.blob_exists(&refused).await);
}
