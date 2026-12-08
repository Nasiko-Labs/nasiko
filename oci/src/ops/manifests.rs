use sha2::{Digest, Sha256};
use sqlx::Row;

use crate::OciState;
use crate::error::{OciCode, OciError, Result};

pub struct ManifestData {
    pub digest: String,
    pub media_type: String,
    pub content: String,
    pub size_bytes: i64,
}

/// OCI tag names may never contain `:` (spec: `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`),
/// so any `reference` containing one is unambiguously a content digest
/// (`<algorithm>:<hex>`), not a tag.
pub fn is_digest_reference(reference: &str) -> bool {
    reference.contains(':')
}

/// Resolve a reference to a stored manifest and return its bytes.
///
/// A reference is either a tag or a digest, and the two can never be confused,
/// so this looks the reference up as a tag and otherwise treats it as a digest —
/// at most one of the two matches.
pub async fn get_manifest(
    state: &OciState,
    repository: &str,
    reference: &str,
) -> Result<ManifestData> {
    let row = sqlx::query(
        r#"
        SELECT m.digest, m.media_type, m.content, m.size_bytes
        FROM oci_manifests m
        WHERE m.repository = $1
          AND m.digest = COALESCE(
              (SELECT t.digest FROM oci_tags t WHERE t.repository = $1 AND t.tag = $2),
              $2
          )
        "#,
    )
    .bind(repository)
    .bind(reference)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| {
        OciError::manifest_unknown(format!("manifest {repository}:{reference} not found"))
    })?;

    let manifest = ManifestData {
        digest: row.try_get("digest")?,
        media_type: row.try_get("media_type")?,
        content: row.try_get("content")?,
        size_bytes: row.try_get("size_bytes")?,
    };

    // Integrity on read: the stored bytes MUST hash to the digest on record.
    // Unconditional, and sound for tag lookups too, because a tag now points at
    // an immutable row rather than one whose content is rewritten in place — so a
    // mismatch is always corruption, never a tag having moved. Manifests are
    // small, so this is cheap.
    let mut hasher = Sha256::new();
    hasher.update(manifest.content.as_bytes());
    let computed = format!("sha256:{}", hex::encode(hasher.finalize()));
    if computed != manifest.digest {
        return Err(OciError::Storage(format!(
            "manifest {repository}:{reference}: stored content hashes to {computed}, not {} — integrity check failed",
            manifest.digest
        )));
    }

    Ok(manifest)
}

pub struct PutManifestResult {
    pub digest: String,
    /// The `subject` digest, when the manifest declared one. The spec requires a
    /// registry implementing the referrers API to echo this back as
    /// `OCI-Subject`, which is how a client learns its attachment was indexed.
    pub subject: Option<String>,
}

/// Every blob digest an OCI image manifest references (config + each layer).
///
/// A manifest index (`"manifests": [...]`) references other manifests, not
/// blobs, so it contributes nothing here — each platform child manifest of a
/// multi-arch push is PUT separately and records its own blobs, so this is not a
/// coverage gap for the standard buildx flow.
fn extract_referenced_blob_digests(content: &serde_json::Value) -> Vec<String> {
    if content
        .get("manifests")
        .and_then(|v| v.as_array())
        .is_some()
    {
        return Vec::new();
    }
    let mut digests = Vec::new();
    if let Some(d) = content
        .get("config")
        .and_then(|c| c.get("digest"))
        .and_then(|v| v.as_str())
    {
        digests.push(d.to_string());
    }
    if let Some(layers) = content.get("layers").and_then(|v| v.as_array()) {
        for l in layers {
            if let Some(d) = l.get("digest").and_then(|v| v.as_str()) {
                digests.push(d.to_string());
            }
        }
    }
    digests
}

/// A size the manifest declares for `digest` that is not its stored size.
///
/// A descriptor's `size` is what a client allocates and verifies against, and
/// what a registry can check before reading a blob — so one that lies lets a
/// layer pass a size limit it does not meet. Every descriptor naming the
/// digest is checked, since one manifest can name a blob twice.
fn misdeclared_size(content: &serde_json::Value, digest: &str, stored: i64) -> Option<i64> {
    let config = content.get("config").into_iter();
    let layers = content
        .get("layers")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten();
    config
        .chain(layers)
        .filter(|d| d.get("digest").and_then(|v| v.as_str()) == Some(digest))
        .filter_map(|d| d.get("size").and_then(|v| v.as_i64()))
        .find(|declared| *declared != stored)
}

/// Is this JSON actually a manifest?
///
/// Parsing as JSON was the only check, so any well-formed document was stored
/// and served back under a manifest media type — `null`, `[1,2,3]` and
/// `{"schemaVersion": 1}` all pushed successfully. That is a conformance gap
/// before it is anything else: a client pulling one of those gets something it
/// cannot use, and the failure surfaces at pull time in a different process
/// from the mistake.
///
/// The shape required is the one the spec defines: `schemaVersion` exactly 2,
/// and then either an image manifest (`config` and `layers`) or an index
/// (`manifests`). Deliberately structural and no deeper — descriptors are
/// checked by the existing blob-reference pass, which already refuses a
/// manifest naming a blob that was never uploaded.
fn validate_manifest(content: &serde_json::Value) -> Result<()> {
    let object = content
        .as_object()
        .ok_or_else(|| OciError::manifest_invalid("a manifest must be a JSON object".to_owned()))?;

    match object
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
    {
        Some(2) => {}
        Some(other) => {
            return Err(OciError::manifest_invalid(format!(
                "unsupported schemaVersion {other}; this registry stores OCI v2 manifests"
            )));
        }
        // Covers both absent and present-but-not-a-number, such as the string
        // "2", which is a different document from the one the spec describes.
        None => {
            return Err(OciError::manifest_invalid(
                "manifest has no numeric schemaVersion 2".to_owned(),
            ));
        }
    }

    let is_image = object.contains_key("config") && object.contains_key("layers");
    let is_index = object.contains_key("manifests");
    if !is_image && !is_index {
        return Err(OciError::manifest_invalid(
            "manifest is neither an image (config + layers) nor an index (manifests)".to_owned(),
        ));
    }
    Ok(())
}

/// Verify, store and index a manifest under `repository:reference`.
///
/// Content and pointers are separate: `oci_manifests` holds immutable bytes keyed
/// by their own hash, `oci_tags` holds the mutable pointer. So pushing the same
/// content under a second tag adds a tag without displacing the first, and
/// repointing a tag leaves the superseded manifest stored and pullable by digest.
pub async fn put_manifest(
    state: &OciState,
    repository: &str,
    reference: &str,
    content_type: &str,
    body: &[u8],
) -> Result<PutManifestResult> {
    let size_bytes = body.len() as i64;

    let mut hasher = Sha256::new();
    hasher.update(body);
    let digest = format!("sha256:{}", hex::encode(hasher.finalize()));

    // Push-by-digest verification: when the caller addressed this PUT by a
    // content digest rather than a mutable tag, the pushed body must actually
    // hash to that digest — otherwise a poisoned reference gets stored and later
    // fails on pull instead of being rejected up front.
    if is_digest_reference(reference) && reference != digest {
        return Err(OciError::digest_invalid(format!(
            "digest mismatch: reference {reference} does not match computed digest {digest}"
        )));
    }

    let content: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| OciError::manifest_invalid(format!("invalid JSON manifest: {e}")))?;
    validate_manifest(&content)?;
    let raw_body = String::from_utf8(body.to_vec())
        .map_err(|e| OciError::manifest_invalid(format!("manifest is not valid UTF-8: {e}")))?;

    // One transaction for the whole push. Committing the manifest before its blob
    // references would leave, on any later failure, a pullable manifest whose
    // blobs are unrecorded — which a subsequent last-reference blob delete would
    // then reclaim.
    let mut tx = state.pool.begin().await?;

    sqlx::query(
        r#"
        INSERT INTO oci_manifests (digest, repository, media_type, content, size_bytes)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (repository, digest) DO NOTHING
        "#,
    )
    .bind(&digest)
    .bind(repository)
    .bind(content_type)
    .bind(&raw_body)
    .bind(size_bytes)
    .execute(&mut *tx)
    .await?;

    if !is_digest_reference(reference) {
        sqlx::query(
            r#"
            INSERT INTO oci_tags (repository, tag, digest) VALUES ($1, $2, $3)
            ON CONFLICT (repository, tag) DO UPDATE SET
                digest = EXCLUDED.digest,
                updated_at = NOW()
            "#,
        )
        .bind(repository)
        .bind(reference)
        .bind(&digest)
        .execute(&mut *tx)
        .await?;
    }

    // Claim every blob this manifest references, so a delete elsewhere cannot
    // reclaim bytes this repository still needs. Claims share their digest locks,
    // so pushes sharing layers run side by side; sorted and deduplicated so every
    // pusher still takes them in one order. Each must already be this
    // repository's: re-claiming refreshes a reference, it never creates one.
    let mut blob_digests = extract_referenced_blob_digests(&content);
    blob_digests.sort();
    blob_digests.dedup();
    for blob_digest in &blob_digests {
        crate::ops::blobs::require_linked(&mut tx, repository, blob_digest).await?;
        let stored = crate::ops::blobs::claim_blob(
            &mut tx,
            state.storage.as_ref(),
            repository,
            blob_digest,
            OciCode::ManifestBlobUnknown,
        )
        .await?;
        if let Some(declared) = misdeclared_size(&content, blob_digest, stored) {
            return Err(OciError::manifest_invalid(format!(
                "blob {blob_digest} is {stored} bytes, but the manifest says {declared}"
            )));
        }
    }

    // Referrers API: a manifest declaring a `subject` is an attachment (SBOM,
    // signature, attestation) to the manifest that digest names.
    let subject = content
        .get("subject")
        .and_then(|s| s.get("digest"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    if let Some(ref subject_digest) = subject {
        let artifact_type = content
            .get("artifactType")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let annotations = content.get("annotations").cloned();
        sqlx::query(
            r#"
            INSERT INTO oci_referrers (subject_digest, repository, referrer_digest, artifact_type, annotations, size_bytes)
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (repository, subject_digest, referrer_digest) DO NOTHING
            "#,
        )
        .bind(subject_digest)
        .bind(repository)
        .bind(&digest)
        .bind(&artifact_type)
        .bind(&annotations)
        .bind(size_bytes)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    Ok(PutManifestResult { digest, subject })
}

/// What a delete removed.
#[derive(Debug, Default)]
pub struct Deletion {
    /// Every manifest deleted: the one asked for, then whatever only it held.
    pub manifests: Vec<String>,
    /// `(tag, digest)` for every tag that went with them.
    pub tags: Vec<(String, String)>,
    /// Blobs no repository claims any more, queued for reclaim — pass them to
    /// [`crate::ops::blobs::sweep_queued`] once the transaction commits.
    pub reclaimable: Vec<String>,
    /// Upload sessions abandoned with a deleted repository; their buffers are
    /// the caller's to drop after the commit.
    /// Upload sessions removed with the repository, each with its chunks.
    pub uploads: Vec<(uuid::Uuid, Vec<uuid::Uuid>)>,
}

impl Deletion {
    /// Whether anything at all was removed.
    pub fn is_empty(&self) -> bool {
        self.manifests.is_empty() && self.reclaimable.is_empty() && self.uploads.is_empty()
    }
}

/// Every blob a manifest still stored in `repository` names — the blobs a
/// delete must leave claimed.
pub(crate) async fn blobs_in_use(
    tx: &mut sqlx::PgConnection,
    repository: &str,
) -> Result<std::collections::HashSet<String>> {
    Ok(stored_manifests(tx, repository)
        .await?
        .iter()
        .flat_map(extract_referenced_blob_digests)
        .collect())
}

/// Every manifest an index still stored in `repository` lists.
async fn children_in_use(
    tx: &mut sqlx::PgConnection,
    repository: &str,
) -> Result<std::collections::HashSet<String>> {
    Ok(stored_manifests(tx, repository)
        .await?
        .iter()
        .flat_map(index_children)
        .collect())
}

async fn stored_manifests(
    tx: &mut sqlx::PgConnection,
    repository: &str,
) -> Result<Vec<serde_json::Value>> {
    let contents: Vec<String> =
        sqlx::query_scalar("SELECT content FROM oci_manifests WHERE repository = $1")
            .bind(repository)
            .fetch_all(&mut *tx)
            .await?;
    // A stored manifest was validated as JSON on the way in; one that no
    // longer parses names nothing this can see, and must not fail a delete.
    Ok(contents
        .iter()
        .filter_map(|c| serde_json::from_str(c).ok())
        .collect())
}

/// The manifests an index lists. Empty for an image manifest.
fn index_children(content: &serde_json::Value) -> Vec<String> {
    content
        .get("manifests")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("digest").and_then(|d| d.as_str()))
        .map(str::to_owned)
        .collect()
}

/// Delete the manifest a reference resolves to, inside the caller's
/// transaction, and release what only it held.
///
/// The foreign keys cascade every tag that pointed at it and every referrer
/// row attached to it. Beyond that:
///
/// * an index takes with it each platform manifest it listed that no tag and
///   no other index still holds — a multi-platform version is one index and a
///   manifest per platform, and deleting the index alone freed nothing;
/// * an untagged manifest attached to it (a signature, an SBOM) goes too,
///   since it describes content that no longer exists;
/// * every blob those manifests named that no manifest left in the repository
///   still names is released ([`crate::ops::blobs::release_unused`]), and its
///   bytes are reclaimed once no repository claims it.
///
/// Before this, deleting a version left every one of its blobs claimed: the
/// bytes stayed in storage and kept counting against the namespace for good.
pub async fn delete_manifest_in(
    tx: &mut sqlx::PgConnection,
    repository: &str,
    reference: &str,
) -> Result<Deletion> {
    let target: Option<String> = sqlx::query_scalar(
        r#"
        SELECT digest FROM oci_manifests
        WHERE repository = $1
          AND digest = COALESCE(
              (SELECT t.digest FROM oci_tags t WHERE t.repository = $1 AND t.tag = $2),
              $2
          )
        "#,
    )
    .bind(repository)
    .bind(reference)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(target) = target else {
        return Err(OciError::manifest_unknown(format!(
            "manifest {repository}:{reference} not found"
        )));
    };

    let mut deletion = Deletion::default();
    let mut blobs = Vec::new();
    let mut pending = vec![target];
    let mut first = true;
    while let Some(digest) = pending.pop() {
        // Only the manifest asked for may carry a tag. A dependent one that is
        // tagged was published in its own right, and one an index still left
        // here lists is still part of that index.
        if !first
            && (is_tagged(tx, repository, &digest).await?
                || children_in_use(tx, repository).await?.contains(&digest))
        {
            continue;
        }
        first = false;

        let tags: Vec<String> = sqlx::query_scalar(
            "SELECT tag FROM oci_tags WHERE repository = $1 AND digest = $2 ORDER BY tag",
        )
        .bind(repository)
        .bind(&digest)
        .fetch_all(&mut *tx)
        .await?;
        let attached: Vec<String> = sqlx::query_scalar(
            "SELECT referrer_digest FROM oci_referrers WHERE repository = $1 AND subject_digest = $2",
        )
        .bind(repository)
        .bind(&digest)
        .fetch_all(&mut *tx)
        .await?;
        let content: Option<String> = sqlx::query_scalar(
            "DELETE FROM oci_manifests WHERE repository = $1 AND digest = $2 RETURNING content",
        )
        .bind(repository)
        .bind(&digest)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(content) = content else {
            continue; // Already removed earlier in this delete.
        };

        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) {
            blobs.extend(extract_referenced_blob_digests(&parsed));
            pending.extend(index_children(&parsed));
        }
        pending.extend(attached);
        deletion
            .tags
            .extend(tags.into_iter().map(|tag| (tag, digest.clone())));
        deletion.manifests.push(digest);
    }

    (_, deletion.reclaimable) = crate::ops::blobs::release_unused(tx, repository, blobs).await?;
    Ok(deletion)
}

async fn is_tagged(tx: &mut sqlx::PgConnection, repository: &str, digest: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM oci_tags WHERE repository = $1 AND digest = $2)",
    )
    .bind(repository)
    .bind(digest)
    .fetch_one(&mut *tx)
    .await?)
}

/// Delete the manifest a reference resolves to, release what only it held, and
/// reclaim the bytes no repository claims any more. See [`delete_manifest_in`].
pub async fn delete_manifest(
    state: &OciState,
    repository: &str,
    reference: &str,
) -> Result<Deletion> {
    let mut tx = state.pool.begin().await?;
    let deletion = delete_manifest_in(&mut tx, repository, reference).await?;
    tx.commit().await?;
    finish_deletion(state, &deletion).await;
    Ok(deletion)
}

/// Delete everything stored under `repository`, inside the caller's
/// transaction: every manifest (and with them every tag and referrer), every
/// blob claim, and every upload session in progress.
///
/// Blobs another repository also claims stay, for it; the rest are queued for
/// reclaim. A push that races this delete can still land a manifest whose
/// blobs it dropped — delete again; it is idempotent.
pub async fn delete_repository_in(
    tx: &mut sqlx::PgConnection,
    repository: &str,
) -> Result<Deletion> {
    let tags: Vec<(String, String)> =
        sqlx::query_as("SELECT tag, digest FROM oci_tags WHERE repository = $1 ORDER BY tag")
            .bind(repository)
            .fetch_all(&mut *tx)
            .await?;
    let manifests: Vec<String> =
        sqlx::query_scalar("DELETE FROM oci_manifests WHERE repository = $1 RETURNING digest")
            .bind(repository)
            .fetch_all(&mut *tx)
            .await?;
    let reclaimable = crate::ops::blobs::release_all(tx, repository).await?;
    let uploads: Vec<(uuid::Uuid, Vec<uuid::Uuid>)> = sqlx::query_as(
        "DELETE FROM oci_uploads WHERE repository = $1 RETURNING uuid, part_ids || staged_part_ids",
    )
    .bind(repository)
    .fetch_all(&mut *tx)
    .await?;
    Ok(Deletion {
        manifests,
        tags,
        reclaimable,
        uploads,
    })
}

/// Free what a committed delete left for after the commit: the staged chunks
/// of abandoned uploads, and the bytes queued for reclaim.
pub async fn finish_deletion(state: &OciState, deletion: &Deletion) {
    for (upload_id, part_ids) in &deletion.uploads {
        crate::ops::blobs::delete_upload_parts(state, *upload_id, part_ids).await;
    }
    crate::ops::blobs::sweep_queued(state, &deletion.reclaimable).await;
}

pub struct ReferrerEntry {
    pub digest: String,
    pub media_type: String,
    pub artifact_type: Option<String>,
    pub annotations: Option<serde_json::Value>,
    pub size_bytes: i64,
}

/// Every manifest that declared `subject_digest` as its subject, optionally
/// narrowed to one `artifactType`.
///
/// There is exactly one `oci_manifests` row per `(repository, digest)`, so this
/// join yields one descriptor per referrer however many tags point at it.
pub async fn get_referrers(
    state: &OciState,
    repository: &str,
    subject_digest: &str,
    artifact_type: Option<&str>,
) -> Result<Vec<ReferrerEntry>> {
    // The subject is always a digest, never a tag, so a malformed one is a client
    // error rather than an empty result.
    if !is_digest_reference(subject_digest) {
        return Err(OciError::digest_invalid(format!(
            "subject '{subject_digest}' is not a digest"
        )));
    }

    let rows = sqlx::query(
        r#"
        SELECT r.referrer_digest, r.artifact_type, r.annotations, r.size_bytes,
               m.media_type
        FROM oci_referrers r
        JOIN oci_manifests m
          ON m.repository = r.repository AND m.digest = r.referrer_digest
        WHERE r.repository = $1 AND r.subject_digest = $2
          AND ($3::text IS NULL OR r.artifact_type = $3)
        ORDER BY r.created_at DESC
        "#,
    )
    .bind(repository)
    .bind(subject_digest)
    .bind(artifact_type)
    .fetch_all(&state.pool)
    .await?;

    let entries = rows
        .into_iter()
        .map(|row| ReferrerEntry {
            digest: row.try_get("referrer_digest").unwrap_or_default(),
            media_type: row.try_get("media_type").unwrap_or_default(),
            artifact_type: row.try_get("artifact_type").unwrap_or(None),
            annotations: row.try_get("annotations").unwrap_or(None),
            size_bytes: row.try_get("size_bytes").unwrap_or(0),
        })
        .collect();

    Ok(entries)
}

/// Does this repository hold anything at all? A repository is not a record — it
/// exists exactly when some manifest carries its name — so this is the only
/// meaningful existence test, and it stays true for a repository whose manifests
/// are all digest-addressed and therefore untagged.
pub async fn repository_exists(state: &OciState, repository: &str) -> Result<bool> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM oci_manifests WHERE repository = $1)")
            .bind(repository)
            .fetch_one(&state.pool)
            .await?;
    Ok(exists)
}

#[cfg(test)]
mod tests {
    use super::{extract_referenced_blob_digests, is_digest_reference, validate_manifest};

    #[test]
    fn tag_references_are_not_digests() {
        assert!(!is_digest_reference("latest"));
        assert!(!is_digest_reference("v1.2.3"));
        assert!(!is_digest_reference("1.0.0-rc.1"));
    }

    #[test]
    fn sha256_references_are_digests() {
        assert!(is_digest_reference(&format!("sha256:{}", "a".repeat(64))));
        assert!(is_digest_reference(&format!("sha512:{}", "b".repeat(128))));
    }

    #[test]
    fn image_manifest_yields_config_and_every_layer() {
        let m = serde_json::json!({
            "config": {"digest": "sha256:cfg"},
            "layers": [{"digest": "sha256:l1"}, {"digest": "sha256:l2"}],
        });
        assert_eq!(
            extract_referenced_blob_digests(&m),
            vec!["sha256:cfg", "sha256:l1", "sha256:l2"]
        );
    }

    /// An index references other *manifests*, not blobs. Treating its entries as
    /// blob digests would claim references to things that are not blobs, and a
    /// later delete would then look for bytes that never existed.
    #[test]
    fn an_index_contributes_no_blob_digests() {
        let index = serde_json::json!({
            "manifests": [
                {"digest": "sha256:amd64", "platform": {"architecture": "amd64"}},
                {"digest": "sha256:arm64", "platform": {"architecture": "arm64"}},
            ],
        });
        assert!(extract_referenced_blob_digests(&index).is_empty());
    }

    /// Parsing as JSON was the only check a manifest ever got, so every one of
    /// these pushed successfully and was served back under a manifest media
    /// type — a client pulling one gets something it cannot use, and finds out
    /// in a different process from the one that made the mistake.
    #[test]
    fn only_something_shaped_like_a_manifest_is_accepted() {
        let image = serde_json::json!({
            "schemaVersion": 2,
            "config": {"digest": "sha256:aa", "size": 1},
            "layers": [{"digest": "sha256:bb", "size": 1}],
        });
        let index = serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{"digest": "sha256:cc", "size": 1}],
        });
        assert!(validate_manifest(&image).is_ok());
        assert!(
            validate_manifest(&index).is_ok(),
            "a multi-arch push is an index"
        );

        for bad in [
            serde_json::json!(null),
            serde_json::json!([1, 2, 3]),
            serde_json::json!("a manifest"),
            serde_json::json!({}),
            // Docker's v1 schema, which this registry does not store.
            serde_json::json!({"schemaVersion": 1}),
            serde_json::json!({"schemaVersion": 99}),
            // A string 2 is a different document from the number 2.
            serde_json::json!({"schemaVersion": "2", "config": {}, "layers": []}),
            // Well-formed and versioned, but describes nothing.
            serde_json::json!({"schemaVersion": 2}),
            serde_json::json!({"schemaVersion": 2, "layers": []}),
            serde_json::json!({"schemaVersion": 2, "config": {}}),
        ] {
            assert!(
                validate_manifest(&bad).is_err(),
                "accepted a non-manifest: {bad}"
            );
        }
    }
}
