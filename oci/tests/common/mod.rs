//! Scaffolding shared by the OCI integration tests.
//!
//! In `tests/common/` rather than `tests/` so Cargo treats it as a module of
//! each test binary instead of a test binary of its own.

// Each test binary compiles this whole module but uses only part of it.
#![allow(dead_code)]

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use nasiko_oci::OciState;
use nasiko_oci::ops::blobs;
use nasiko_runtime::{BlobStore, BlobStoreError};
use sqlx::PgPool;

pub const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// Storage that keeps blobs in a map. The gates under test are database
/// questions — "does this repository claim this digest" — so a real object
/// store would add latency and a container without changing a single assertion.
#[derive(Default)]
pub struct MemoryBlobs(DashMap<String, Bytes>);

impl MemoryBlobs {
    /// How many objects are stored under a key containing `fragment` — an
    /// upload's staged chunks are keyed by its session id.
    pub fn count_containing(&self, fragment: &str) -> usize {
        self.0.iter().filter(|e| e.key().contains(fragment)).count()
    }
}

#[async_trait]
impl BlobStore for MemoryBlobs {
    async fn put_blob(&self, digest: &str, data: Bytes) -> Result<i64, BlobStoreError> {
        let len = data.len() as i64;
        self.0.insert(digest.to_owned(), data);
        Ok(len)
    }

    async fn get_blob(&self, digest: &str) -> Result<Bytes, BlobStoreError> {
        self.0
            .get(digest)
            .map(|b| b.clone())
            .ok_or_else(|| BlobStoreError::NotFound(digest.to_owned()))
    }

    async fn delete_blob(&self, digest: &str) -> Result<(), BlobStoreError> {
        self.0.remove(digest);
        Ok(())
    }

    async fn blob_exists(&self, digest: &str) -> bool {
        self.0.contains_key(digest)
    }

    async fn blob_size(&self, digest: &str) -> Result<i64, BlobStoreError> {
        self.0
            .get(digest)
            .map(|b| b.len() as i64)
            .ok_or_else(|| BlobStoreError::NotFound(digest.to_owned()))
    }

    async fn presigned_get_url(&self, _digest: &str, _ttl: u64) -> Result<String, BlobStoreError> {
        Err(BlobStoreError::Backend("not used in tests".into()))
    }

    async fn ensure_bucket(&self, _skip_create: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

pub fn state(pool: PgPool) -> OciState {
    state_with_blobs(pool).0
}

/// [`state`], with a handle on its storage for tests that look at what is
/// stored rather than at the database.
pub fn state_with_blobs(pool: PgPool) -> (OciState, Arc<MemoryBlobs>) {
    let blobs = Arc::new(MemoryBlobs::default());
    (OciState::new(pool, blobs.clone(), String::new()), blobs)
}

/// Push `body` into `repository` and hand back its digest.
pub async fn publish(state: &OciState, repository: &str, body: &str) -> String {
    let data = Bytes::from(body.to_owned());
    let digest = blobs::sha256_of(&data);
    blobs::upload_blob_monolithic(state, repository, data, &digest)
        .await
        .expect("upload should succeed")
        .digest
}

/// An image manifest naming `config` and `layer`, which must be the
/// 2-byte `{}` and an 18-byte layer — the sizes it declares.
pub fn manifest_naming(config: &str, layer: &str) -> Vec<u8> {
    format!(
        r#"{{"schemaVersion":2,"mediaType":"{MANIFEST_TYPE}","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config}","size":2}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{layer}","size":18}}]}}"#
    )
    .into_bytes()
}
