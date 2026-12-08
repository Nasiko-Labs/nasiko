//! The blob confidentiality contract, and the size accounting that rides on it.
//!
//! Blobs live in one global content-addressed key space: the same bytes backing
//! `alice/private` back `bob/public` the moment both claim the digest. So the
//! repository in a request path is not decoration — it is the whole of the read
//! gate, and `oci_blob_refs` is the only record of who may reach what.
//!
//! Three independent routes lead to the same bytes, which is why all are asserted
//! here. `get_blob_bytes` is the direct one. Cross-repository mount and a
//! manifest naming the digest are the indirect ones: claim a digest into a
//! repository you own, then read it from there. Closing one and leaving another
//! open closes nothing.
//!
//! Needs Postgres — `DATABASE_URL` must point at one (`just infra` provides it).
//! `#[sqlx::test]` builds a fresh database per test and applies the migrations,
//! so the schema under test is the real one, including `size_bytes`.

mod common;

use common::{MANIFEST_TYPE, manifest_naming, publish, state};
use nasiko_oci::ops::blobs;
use sqlx::PgPool;

#[sqlx::test(migrations = "../migrations")]
async fn a_repository_cannot_read_a_digest_it_never_claimed(pool: PgPool) {
    let state = state(pool);
    let digest = publish(&state, "alice/private", "confidential layer").await;

    // The owner reads its own bytes.
    let owned = blobs::get_blob_bytes(&state, "alice/private", &digest)
        .await
        .expect("the claiming repository must be able to read its own blob");
    assert_eq!(&owned[..], b"confidential layer");

    // Knowing the digest is not authority to read it elsewhere. This is the
    // whole of private-repository confidentiality: digests appear in manifests,
    // logs and CI output, so they are not secrets and cannot be treated as ones.
    assert!(
        !blobs::blob_linked(&state, "bob/public", &digest)
            .await
            .unwrap(),
        "a repository that never claimed the digest must not be linked to it"
    );
    assert!(
        blobs::get_blob_bytes(&state, "bob/public", &digest)
            .await
            .is_err(),
        "reading by digest through an unrelated repository must be refused"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn mount_refuses_a_source_that_does_not_claim_the_digest(pool: PgPool) {
    let state = state(pool);
    let digest = publish(&state, "alice/private", "confidential layer").await;

    // The second route to the same bytes. `from` names a repository that has no
    // claim, so honouring this would let any caller launder an unreadable digest
    // into a repository they own — defeating the gate the test above asserts.
    let mounted = blobs::mount_blob(&state, "mallory/scratch", &digest, Some("mallory/other"))
        .await
        .unwrap();
    assert!(
        !mounted,
        "mount must refuse a source repository that does not claim the digest"
    );
    assert!(
        blobs::get_blob_bytes(&state, "mallory/scratch", &digest)
            .await
            .is_err(),
        "a refused mount must leave no readable claim behind"
    );

    // A mount naming a source that really does hold the digest is the legitimate
    // case the spec exists for, and it stays working.
    let mounted = blobs::mount_blob(&state, "alice/staging", &digest, Some("alice/private"))
        .await
        .unwrap();
    assert!(mounted, "mount from a genuine source must succeed");
    assert!(
        blobs::get_blob_bytes(&state, "alice/staging", &digest)
            .await
            .is_ok(),
        "a successful mount must make the blob readable through the new repository"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn mount_without_a_source_falls_back_rather_than_failing(pool: PgPool) {
    let state = state(pool);
    let digest = publish(&state, "alice/private", "confidential layer").await;

    // The spec requires an unsatisfiable mount to degrade into a normal upload
    // session, not to fail the push — so `false` here is a fallback signal, and
    // must not be mistaken for a reason to relax the check above.
    let mounted = blobs::mount_blob(&state, "bob/public", &digest, None)
        .await
        .unwrap();
    assert!(!mounted, "a mount with no `from` cannot be satisfied");
    assert!(
        !blobs::blob_linked(&state, "bob/public", &digest)
            .await
            .unwrap(),
        "an unsatisfied mount must not record a claim"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn a_manifest_cannot_claim_a_blob_its_repository_does_not_hold(pool: PgPool) {
    let state = state(pool);
    let layer = publish(&state, "alice/private", "confidential layer").await;
    let config = publish(&state, "alice/private", "{}").await;
    let manifest = manifest_naming(&config, &layer);

    // The third route to the same bytes: name the digest in a manifest pushed to
    // a repository you own. Were a stored digest enough, the push would claim
    // alice's layer for mallory and the read gate would then hand it over.
    let pushed = nasiko_oci::ops::put_manifest(
        &state,
        "mallory/scratch",
        "latest",
        MANIFEST_TYPE,
        &manifest,
    )
    .await;
    let Err(err) = pushed else {
        panic!("a manifest naming another repository's blob must be refused");
    };
    assert_eq!(err.code(), nasiko_oci::error::OciCode::ManifestBlobUnknown);
    assert!(
        !blobs::blob_linked(&state, "mallory/scratch", &layer)
            .await
            .unwrap(),
        "a refused manifest must leave no claim behind"
    );

    // The repository that uploaded the blobs pushes the same manifest normally.
    nasiko_oci::ops::put_manifest(&state, "alice/private", "1.0.0", MANIFEST_TYPE, &manifest)
        .await
        .expect("a manifest naming the repository's own blobs must be accepted");
}

#[sqlx::test(migrations = "../migrations")]
async fn claiming_a_blob_records_its_size(pool: PgPool) {
    let state = state(pool);
    let body = "confidential layer";
    let digest = publish(&state, "alice/private", body).await;

    let size: i64 = sqlx::query_scalar(
        "SELECT size_bytes FROM oci_blob_refs WHERE digest = $1 AND repository = $2",
    )
    .bind(&digest)
    .bind("alice/private")
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(
        size,
        body.len() as i64,
        "a claim must record the blob's real size — storage quotas have nothing else to count"
    );

    // Shared bytes are charged to every repository that claims them. Exact
    // attribution is impossible when either side can delete independently, so
    // each claim carries the full size.
    blobs::mount_blob(&state, "alice/staging", &digest, Some("alice/private"))
        .await
        .unwrap();
    let mounted_size: i64 = sqlx::query_scalar(
        "SELECT size_bytes FROM oci_blob_refs WHERE digest = $1 AND repository = $2",
    )
    .bind(&digest)
    .bind("alice/staging")
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(
        mounted_size,
        body.len() as i64,
        "a mounted claim must carry the same size as the original"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn a_manifest_must_state_each_blobs_real_size(pool: PgPool) {
    let state = state(pool);
    let layer = publish(&state, "alice/agent", "confidential layer").await;
    let config = publish(&state, "alice/agent", "{}").await;

    // 18 bytes stored, 10 declared. A registry deciding what to read by the
    // declared size would let an understated layer past its limit.
    let understated = String::from_utf8(manifest_naming(&config, &layer))
        .unwrap()
        .replace("\"size\":18", "\"size\":10")
        .into_bytes();
    let pushed =
        nasiko_oci::ops::put_manifest(&state, "alice/agent", "1.0.0", MANIFEST_TYPE, &understated)
            .await;
    let Err(err) = pushed else {
        panic!("a manifest that misstates a blob's size must be refused");
    };
    assert_eq!(err.code(), nasiko_oci::error::OciCode::ManifestInvalid);

    nasiko_oci::ops::put_manifest(
        &state,
        "alice/agent",
        "1.0.0",
        MANIFEST_TYPE,
        &manifest_naming(&config, &layer),
    )
    .await
    .expect("the true sizes are accepted");
}
