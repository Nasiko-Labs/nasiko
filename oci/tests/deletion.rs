//! What a delete frees, and what it must leave alone.
//!
//! A blob claim is per repository, not per manifest, and blobs are shared by
//! digest across repositories. So deleting a version has to work out which of
//! its blobs nothing else here still needs, and the bytes may only go once no
//! repository at all claims them. Getting the first wrong leaks storage
//! forever; getting the second wrong breaks a version someone else published.
//!
//! Needs Postgres — `DATABASE_URL` must point at one (`just infra` provides it).

mod common;

use common::{MANIFEST_TYPE, publish, state};
use nasiko_oci::OciState;
use nasiko_oci::error::{OciCode, OciError};
use nasiko_oci::ops::{blobs, manifests};
use serde_json::json;
use sqlx::PgPool;

const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";

/// Upload each body into `repository` and push an image manifest naming them
/// — the first as config, the rest as layers — under `reference`. Returns the
/// manifest digest and the blob digests in the order given.
async fn push_image(
    state: &OciState,
    repository: &str,
    reference: &str,
    bodies: &[&str],
    subject: Option<&str>,
) -> (String, Vec<String>) {
    let mut digests = Vec::new();
    for body in bodies {
        digests.push(publish(state, repository, body).await);
    }
    let descriptor = |i: usize| {
        json!({ "mediaType": "application/octet-stream",
                                        "digest": digests[i], "size": bodies[i].len() })
    };
    let mut manifest = json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_TYPE,
        "config": descriptor(0),
        "layers": (1..bodies.len()).map(descriptor).collect::<Vec<_>>(),
    });
    if let Some(subject) = subject {
        manifest["subject"] = json!({ "mediaType": MANIFEST_TYPE, "digest": subject, "size": 1 });
    }
    let body = serde_json::to_vec(&manifest).unwrap();
    let pushed = manifests::put_manifest(state, repository, reference, MANIFEST_TYPE, &body)
        .await
        .expect("push should succeed");
    (pushed.digest, digests)
}

/// Push an index over `children` (manifest digests) under `reference`.
async fn push_index(
    state: &OciState,
    repository: &str,
    reference: &str,
    children: &[&str],
) -> String {
    let index = json!({
        "schemaVersion": 2,
        "mediaType": INDEX_TYPE,
        "manifests": children.iter().map(|d| json!({
            "mediaType": MANIFEST_TYPE, "digest": d, "size": 1,
            "platform": { "os": "linux", "architecture": "amd64" },
        })).collect::<Vec<_>>(),
    });
    let body = serde_json::to_vec(&index).unwrap();
    manifests::put_manifest(state, repository, reference, INDEX_TYPE, &body)
        .await
        .expect("index push should succeed")
        .digest
}

async fn claims(state: &OciState, digest: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT repository FROM oci_blob_refs WHERE digest = $1 ORDER BY 1")
        .bind(digest)
        .fetch_all(&state.pool)
        .await
        .unwrap()
}

async fn manifests_in(state: &OciState, repository: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM oci_manifests WHERE repository = $1")
        .bind(repository)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_a_version_frees_what_only_it_used(pool: PgPool) {
    let state = state(pool);
    let (_, one) = push_image(
        &state,
        "acme/app",
        "1.0.0",
        &["{}", "base", "only-one"],
        None,
    )
    .await;
    let (_, two) = push_image(
        &state,
        "acme/app",
        "1.1.0",
        &["{}", "base", "only-two"],
        None,
    )
    .await;
    let (config, base, only_one, only_two) = (&one[0], &one[1], &one[2], &two[2]);

    let deletion = manifests::delete_manifest(&state, "acme/app", "1.0.0")
        .await
        .unwrap();
    assert_eq!(deletion.tags.len(), 1);
    assert_eq!(deletion.reclaimable, vec![only_one.clone()]);

    // The layer only 1.0.0 used is released, and its bytes reclaimed.
    assert!(claims(&state, only_one).await.is_empty());
    assert!(!state.storage.blob_exists(only_one).await);

    // What 1.1.0 still uses is untouched, and 1.1.0 still pulls whole.
    for still_used in [config, base, only_two] {
        assert_eq!(claims(&state, still_used).await, ["acme/app"]);
        blobs::get_blob_bytes(&state, "acme/app", still_used)
            .await
            .expect("the remaining version must still pull");
    }
    assert!(
        manifests::get_manifest(&state, "acme/app", "1.1.0")
            .await
            .is_ok()
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn a_blob_another_repository_uses_survives_a_delete(pool: PgPool) {
    let state = state(pool);
    let (_, alpha) = push_image(&state, "alpha/app", "1.0.0", &["{}", "shared layer"], None).await;
    push_image(&state, "beta/app", "1.0.0", &["{}", "shared layer"], None).await;
    let shared = &alpha[1];

    let deletion = manifests::delete_manifest(&state, "alpha/app", "1.0.0")
        .await
        .unwrap();

    assert!(
        deletion.reclaimable.is_empty(),
        "beta still claims every blob"
    );
    assert_eq!(claims(&state, shared).await, ["beta/app"]);
    assert!(state.storage.blob_exists(shared).await);
    blobs::get_blob_bytes(&state, "beta/app", shared)
        .await
        .expect("another repository's version must keep its bytes");
}

#[sqlx::test(migrations = "../migrations")]
async fn a_blob_a_version_still_uses_cannot_be_deleted(pool: PgPool) {
    let state = state(pool);
    let (_, digests) = push_image(&state, "acme/app", "1.0.0", &["{}", "in use"], None).await;
    let layer = &digests[1];

    let refused = blobs::delete_blob(&state, "acme/app", layer).await;
    assert!(
        matches!(refused, Err(OciError::Oci(OciCode::Denied, _))),
        "{refused:?}"
    );
    assert_eq!(claims(&state, layer).await, ["acme/app"]);
    blobs::get_blob_bytes(&state, "acme/app", layer)
        .await
        .expect("the version must still pull");

    // A blob no manifest names — an abandoned upload — is still deletable.
    let stray = publish(&state, "acme/app", "never referenced").await;
    blobs::delete_blob(&state, "acme/app", &stray)
        .await
        .unwrap();
    assert!(!state.storage.blob_exists(&stray).await);
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_an_index_takes_the_platform_manifests_only_it_held(pool: PgPool) {
    let state = state(pool);
    let (amd64, amd64_blobs) = push_image(
        &state,
        "acme/app",
        "sha256-unused-a",
        &["{}", "amd64 layer"],
        None,
    )
    .await;
    let (arm64, arm64_blobs) = push_image(
        &state,
        "acme/app",
        "sha256-unused-b",
        &["{}", "arm64 layer"],
        None,
    )
    .await;
    // Children of a real multi-platform push are untagged, pushed by digest.
    sqlx::query("DELETE FROM oci_tags WHERE repository = 'acme/app'")
        .execute(&state.pool)
        .await
        .unwrap();
    push_index(&state, "acme/app", "1.0.0", &[&amd64, &arm64]).await;

    let deletion = manifests::delete_manifest(&state, "acme/app", "1.0.0")
        .await
        .unwrap();

    assert_eq!(deletion.manifests.len(), 3, "the index and both platforms");
    assert_eq!(manifests_in(&state, "acme/app").await, 0);
    for layer in [&amd64_blobs[1], &arm64_blobs[1]] {
        assert!(claims(&state, layer).await.is_empty());
        assert!(!state.storage.blob_exists(layer).await);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn a_platform_manifest_another_index_lists_is_kept(pool: PgPool) {
    let state = state(pool);
    let (child, child_blobs) = push_image(
        &state,
        "acme/app",
        "scratch",
        &["{}", "platform layer"],
        None,
    )
    .await;
    sqlx::query("DELETE FROM oci_tags WHERE repository = 'acme/app'")
        .execute(&state.pool)
        .await
        .unwrap();
    push_index(&state, "acme/app", "1.0.0", &[&child]).await;
    // Same platform image, a second version: an index with other annotations.
    let index = json!({
        "schemaVersion": 2, "mediaType": INDEX_TYPE,
        "annotations": { "org.nasiko.note": "second" },
        "manifests": [{ "mediaType": MANIFEST_TYPE, "digest": child, "size": 1 }],
    });
    manifests::put_manifest(
        &state,
        "acme/app",
        "1.1.0",
        INDEX_TYPE,
        &serde_json::to_vec(&index).unwrap(),
    )
    .await
    .unwrap();

    manifests::delete_manifest(&state, "acme/app", "1.0.0")
        .await
        .unwrap();

    assert!(
        manifests::get_manifest(&state, "acme/app", &child)
            .await
            .is_ok()
    );
    assert_eq!(claims(&state, &child_blobs[1]).await, ["acme/app"]);
}

#[sqlx::test(migrations = "../migrations")]
async fn an_attachment_goes_with_what_it_describes(pool: PgPool) {
    let state = state(pool);
    let (subject, _) = push_image(&state, "acme/app", "1.0.0", &["{}", "the image"], None).await;
    let (signature, sig_blobs) = push_image(
        &state,
        "acme/app",
        "sig",
        &["{}", "a signature"],
        Some(&subject),
    )
    .await;
    // Attached through the referrers API, which needs no tag.
    sqlx::query("DELETE FROM oci_tags WHERE repository = 'acme/app' AND tag = 'sig'")
        .execute(&state.pool)
        .await
        .unwrap();
    assert!(
        manifests::get_manifest(&state, "acme/app", &signature)
            .await
            .is_ok()
    );

    manifests::delete_manifest(&state, "acme/app", "1.0.0")
        .await
        .unwrap();

    assert!(
        manifests::get_manifest(&state, "acme/app", &signature)
            .await
            .is_err()
    );
    assert!(claims(&state, &sig_blobs[1]).await.is_empty());
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_by_one_tag_reports_every_tag_it_removed(pool: PgPool) {
    let state = state(pool);
    let (digest, _) = push_image(&state, "acme/app", "1.0.0", &["{}", "layer"], None).await;
    let body = manifests::get_manifest(&state, "acme/app", "1.0.0")
        .await
        .unwrap()
        .content;
    manifests::put_manifest(&state, "acme/app", "latest", MANIFEST_TYPE, body.as_bytes())
        .await
        .unwrap();

    let deletion = manifests::delete_manifest(&state, "acme/app", "latest")
        .await
        .unwrap();

    let mut tags = deletion.tags.clone();
    tags.sort();
    assert_eq!(
        tags,
        [
            ("1.0.0".to_owned(), digest.clone()),
            ("latest".to_owned(), digest)
        ]
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_a_repository_releases_everything_but_what_others_use(pool: PgPool) {
    let state = state(pool);
    let (_, one) = push_image(&state, "acme/app", "1.0.0", &["{}", "shared", "mine"], None).await;
    push_image(
        &state,
        "acme/app",
        "1.1.0",
        &["{}", "shared", "mine too"],
        None,
    )
    .await;
    push_image(&state, "other/app", "1.0.0", &["{}", "shared"], None).await;
    let stray = publish(&state, "acme/app", "abandoned upload").await;
    let session = blobs::initiate_upload(&state, "acme/app").await.unwrap();
    let (config, shared, mine) = (&one[0], &one[1], &one[2]);

    let mut tx = state.pool.begin().await.unwrap();
    let deletion = manifests::delete_repository_in(&mut tx, "acme/app")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    manifests::finish_deletion(&state, &deletion).await;

    assert_eq!(deletion.manifests.len(), 2);
    assert_eq!(deletion.tags.len(), 2);
    let sessions: Vec<_> = deletion.uploads.iter().map(|(id, _)| *id).collect();
    assert_eq!(sessions, [session]);
    assert_eq!(manifests_in(&state, "acme/app").await, 0);
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM oci_blob_refs WHERE repository = 'acme/app'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);

    for gone in [mine, &stray] {
        assert!(
            !state.storage.blob_exists(gone).await,
            "{gone} should be reclaimed"
        );
    }
    for kept in [config, shared] {
        assert_eq!(claims(&state, kept).await, ["other/app"]);
        assert!(state.storage.blob_exists(kept).await);
    }
    assert!(
        manifests::get_manifest(&state, "other/app", "1.0.0")
            .await
            .is_ok()
    );

    // Idempotent: a second delete finds nothing and fails nothing.
    let mut tx = state.pool.begin().await.unwrap();
    let again = manifests::delete_repository_in(&mut tx, "acme/app")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(again.is_empty());
}
