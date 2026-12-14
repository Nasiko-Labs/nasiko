//! Agent X-ray for agents that arrive as an image (PRD 009): `nasiko push` (`POST /api/agents`),
//! a deploy by image (`POST /api/containers`, `nasiko deploy`), an image imported from a registry
//! (`catalog/import.rs`), and seed and internal agents (`seed.rs`). There is no upload to read, so the image's config and layers are read instead:
//! from the platform's own registry, or from the registry an import reached.
//!
//! [`spawn_image_check`] runs in the background, so no way in waits for it. When the agent was
//! just deployed, the live check follows on the same report. The report has no build behind it;
//! its way in says where it came from.
//!
//! Only images X-ray may read are read. An image on a host other than the platform's registry
//! (and its aliases) is never fetched by this module: an import passes the registry it already
//! vetted, and everything else stores no report. A digest read from a manifest is checked before
//! it becomes part of a URL, and every image is read under [`MAX_IMAGE_BYTES`].

use std::time::Instant;

use async_trait::async_trait;
use futures::StreamExt;
use nasiko_oci::error::{OciCode, OciError};
use nasiko_xray::image::Platform;
use nasiko_xray::{AnalysisContext, ImageInput};
use uuid::Uuid;

use super::xray::{self, CheckKind, Checked, Outcome, ReportOf, WayIn};
use crate::state::AppState;

/// The most image a check reads, as stored (compressed). Every layer is held in memory while the
/// image is read, so this bounds the server's memory; a larger image gets a report that says it
/// was not read.
pub const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// The largest manifest or config read. Real ones are a few KiB.
const MAX_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;

/// Where an image is.
pub enum ImageAt {
    /// In the platform's own registry, by the reference the agent row holds. A reference to any
    /// other host stores no report.
    Platform(String),
    /// In the registry an import reached, with the manifest it fetched. `base` is
    /// `https://<host>/v2/<repository>`; `client` follows no redirect.
    Remote {
        client: reqwest::Client,
        base: String,
        manifest: serde_json::Value,
    },
}

/// One check of an image.
pub struct ImageCheck {
    pub agent_id: Uuid,
    /// Who sent the image; `None` for the platform's own agents.
    pub actor_id: Option<Uuid>,
    pub way_in: WayIn,
    pub image: ImageAt,
    /// The names of env vars the deploy sets beyond the platform's own. Never their values.
    pub caller_env_names: Vec<String>,
    /// The ports the deploy routes to; empty means the platform default.
    pub ports: Vec<u16>,
}

/// A deploy of the image that just returned, for the live check after the image check.
pub struct Deployed {
    /// The address the deploy returned; empty when the agent has none until it runs.
    pub agent_url: String,
    /// When the deploy returned: the agent's startup time is counted from here.
    pub at: Instant,
}

impl Deployed {
    pub fn now(agent_url: String) -> Self {
        Self {
            agent_url,
            at: Instant::now(),
        }
    }
}

/// Checks the image in the background and stores the report, then, when `deployed`, checks the
/// running agent and adds what it saw. Does nothing while `XRAY_ENABLED` is off.
pub(crate) fn spawn_image_check(state: &AppState, check: ImageCheck, deployed: Option<Deployed>) {
    if !state.config.xray_enabled {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let agent_id = check.agent_id;
        let Some(report_id) = check_image(&state, check).await else {
            return;
        };
        if let Some(deployed) = deployed {
            let report = ReportOf::Id(report_id);
            xray::live_check(&state, agent_id, report, deployed.agent_url, deployed.at).await;
        }
    });
}

/// A deploy by image (`POST /api/containers`, `nasiko deploy`; TRD Q11, decided 2026-12-11). An
/// image the agent did not run before, or an agent with no report yet, is checked from its layers
/// and then live. An image already checked (`nasiko push` registered it, or this is a redeploy) is
/// checked live only, on the agent's latest report: a redeploy of the same image adds no report.
pub(crate) fn spawn_deploy_check(
    state: &AppState,
    check: ImageCheck,
    previous_image: Option<String>,
    deployed: Deployed,
) {
    if !state.config.xray_enabled {
        return;
    }
    let ImageAt::Platform(image) = &check.image else {
        return;
    };
    let same_image = previous_image.as_deref() == Some(image.as_str());
    let state = state.clone();
    tokio::spawn(async move {
        let agent_id = check.agent_id;
        let report_id = if same_image && xray::has_report(&state.db, agent_id).await {
            match xray::latest_for_agent(&state.db, agent_id).await {
                Ok(latest) => latest.map(|stored| stored.id),
                Err(e) => {
                    tracing::warn!(%agent_id, error = %e, "agent x-ray: could not read the report to check live");
                    None
                }
            }
        } else {
            check_image(&state, check).await
        };
        if let Some(report_id) = report_id {
            let report = ReportOf::Id(report_id);
            xray::live_check(&state, agent_id, report, deployed.agent_url, deployed.at).await;
        }
    });
}

/// Reads and checks the image, and stores the outcome. `None` when there is nothing to store (an
/// image X-ray may not read) or it could not be stored.
pub(crate) async fn check_image(state: &AppState, check: ImageCheck) -> Option<Uuid> {
    let read = match &check.image {
        ImageAt::Platform(image) => read_platform_image(state, image).await,
        ImageAt::Remote {
            client,
            base,
            manifest,
        } => {
            let registry = RemoteRegistry { client, base };
            read_image(&registry, manifest.clone()).await.map(Some)
        }
    };
    let (outcome, context) = match read {
        Ok(None) => return None,
        Ok(Some(input)) => {
            let context =
                xray::deploy_context(state, check.agent_id, check.caller_env_names, check.ports)
                    .await;
            (analyze(input, context.clone()).await, context)
        }
        Err(reason) => (Outcome::Failed(reason), AnalysisContext::local()),
    };
    let checked = Checked {
        agent_id: check.agent_id,
        build_id: None,
        actor_id: check.actor_id,
        way_in: check.way_in,
        kind: CheckKind::Source,
    };
    let report_id = xray::record(state, checked, &outcome).await;
    // An image is never patched: Doctor gives steps only.
    if let (Some(report_id), Outcome::Finished(report)) = (report_id, &outcome) {
        super::doctor::record_guides(state, report_id, report, &context).await;
    }
    report_id
}

/// Runs the crate on the blocking pool under the usual time limit, in a folder of its own that
/// only this process can read, removed before the check returns.
async fn analyze(input: ImageInput, context: AnalysisContext) -> Outcome {
    xray::run_with_limit(
        move || {
            let dest = std::env::temp_dir().join(format!("nasiko-xray-image-{}", Uuid::new_v4()));
            private_dir(&dest)
                .map_err(|e| format!("Could not make a folder to read the image in: {e}"))?;
            let report = nasiko_xray::analyze_image(&input, &dest, &context);
            let _ = std::fs::remove_dir_all(&dest);
            report.map_err(|e| format!("The image could not be read: {e}"))
        },
        xray::TIME_LIMIT,
    )
    .await
}

fn private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// An image in the platform's registry, or `None` when the reference is not one X-ray reads: a
/// host other than the platform's registry, or no host and no such image here.
async fn read_platform_image(state: &AppState, image: &str) -> Result<Option<ImageInput>, String> {
    let Some(reference) = PlatformRef::parse(
        &state.config.agent_image_registry,
        &state.config.agent_image_registry_aliases,
        image,
    ) else {
        return Ok(None);
    };
    let oci = nasiko_oci::OciState::new(
        state.db.clone(),
        state.oci_storage.clone(),
        state.config.agent_image_registry.clone(),
    );
    let manifest = match nasiko_oci::ops::get_manifest(
        &oci,
        &reference.repository,
        &reference.reference,
    )
    .await
    {
        Ok(manifest) => manifest,
        Err(e) if is_unknown(&e) && !reference.names_host => return Ok(None),
        Err(e) if is_unknown(&e) => {
            return Err(format!(
                "The image {image} is not in the platform's registry."
            ));
        }
        Err(e) => return Err(format!("The image's manifest could not be read: {e}")),
    };
    let manifest = parse_json(manifest.content.as_bytes())?;
    let registry = PlatformRegistry {
        oci: &oci,
        repository: &reference.repository,
    };
    read_image(&registry, manifest).await.map(Some)
}

fn is_unknown(error: &OciError) -> bool {
    matches!(
        error,
        OciError::NotFound(_)
            | OciError::Oci(OciCode::ManifestUnknown, _)
            | OciError::Oci(OciCode::NameUnknown, _)
    )
}

/// A reference into the platform's registry.
#[derive(Debug, PartialEq, Eq)]
struct PlatformRef {
    repository: String,
    /// A tag or a digest.
    reference: String,
    /// The reference named the platform's host, rather than none.
    names_host: bool,
}

impl PlatformRef {
    /// `None` for a reference to any other host.
    fn parse(registry: &str, aliases: &[String], image: &str) -> Option<Self> {
        let (host, rest) = match image.split_once('/') {
            Some((first, rest))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (Some(first), rest)
            }
            _ => (None, image),
        };
        if let Some(host) = host {
            let ours = (!registry.is_empty() && host == registry)
                || aliases.iter().any(|alias| alias == host);
            if !ours {
                return None;
            }
        }
        let (repository, reference) = match rest.split_once('@') {
            Some((repository, digest)) => (repository, digest),
            None => match rest.rsplit_once(':') {
                Some((repository, tag)) => (repository, tag),
                None => (rest, "latest"),
            },
        };
        // A tag after the name and a digest after it (`name:tag@sha256:...`) names the digest.
        let repository = repository.split(':').next().unwrap_or(repository);
        if repository.is_empty() || reference.is_empty() {
            return None;
        }
        Some(Self {
            repository: repository.to_string(),
            reference: reference.to_string(),
            names_host: host.is_some(),
        })
    }
}

/// Where the documents and blobs of one repository are read from.
#[async_trait]
trait Registry: Sync {
    /// The manifest at `digest`.
    async fn manifest(&self, digest: &str) -> Result<Vec<u8>, String>;
    /// The blob at `digest`, refused past `limit` bytes.
    async fn blob(&self, digest: &str, limit: u64) -> Result<Vec<u8>, String>;
}

struct PlatformRegistry<'a> {
    oci: &'a nasiko_oci::OciState,
    repository: &'a str,
}

#[async_trait]
impl Registry for PlatformRegistry<'_> {
    async fn manifest(&self, digest: &str) -> Result<Vec<u8>, String> {
        nasiko_oci::ops::get_manifest(self.oci, self.repository, digest)
            .await
            .map(|m| m.content.into_bytes())
            .map_err(|e| format!("The image's manifest {digest} could not be read: {e}"))
    }

    async fn blob(&self, digest: &str, limit: u64) -> Result<Vec<u8>, String> {
        let bytes = nasiko_oci::ops::get_blob_bytes(self.oci, self.repository, digest)
            .await
            .map_err(|e| format!("The image's blob {digest} could not be read: {e}"))?;
        if bytes.len() as u64 > limit {
            return Err(too_large());
        }
        Ok(bytes.to_vec())
    }
}

struct RemoteRegistry<'a> {
    client: &'a reqwest::Client,
    base: &'a str,
}

impl RemoteRegistry<'_> {
    async fn get(&self, path: &str, limit: u64, accept: Option<&str>) -> Result<Vec<u8>, String> {
        let url = format!("{}/{path}", self.base);
        let mut request = self.client.get(&url);
        if let Some(accept) = accept {
            request = request.header(reqwest::header::ACCEPT, accept);
        }
        let response = request
            .send()
            .await
            .map_err(|e| format!("The registry could not be reached: {}", e.without_url()))?;
        if !response.status().is_success() {
            return Err(format!(
                "The registry answered {} for {path}.",
                response.status()
            ));
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|e| format!("The registry's answer broke off: {}", e.without_url()))?;
            if (body.len() + chunk.len()) as u64 > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

#[async_trait]
impl Registry for RemoteRegistry<'_> {
    async fn manifest(&self, digest: &str) -> Result<Vec<u8>, String> {
        let accept = crate::catalog::import::MANIFEST_ACCEPT;
        self.get(
            &format!("manifests/{digest}"),
            MAX_DOCUMENT_BYTES,
            Some(accept),
        )
        .await
    }

    async fn blob(&self, digest: &str, limit: u64) -> Result<Vec<u8>, String> {
        self.get(&format!("blobs/{digest}"), limit, None).await
    }
}

/// Reads an image's config and layers from its manifest. For a multi-platform index, the
/// `linux/amd64` image is read (else the first one), and every platform the index lists is kept
/// for the platform rule.
async fn read_image(
    registry: &dyn Registry,
    manifest: serde_json::Value,
) -> Result<ImageInput, String> {
    let (manifest, platforms) = match index_entries(&manifest)? {
        Some(entries) => {
            let chosen = entries
                .iter()
                .find(|(_, platform)| platform.os == "linux" && platform.architecture == "amd64")
                .or_else(|| entries.first())
                .ok_or("The image index lists no image.")?;
            let bytes = registry.manifest(&chosen.0).await?;
            let platforms = entries.into_iter().map(|(_, platform)| platform).collect();
            (parse_json(&bytes)?, platforms)
        }
        None => (manifest, Vec::new()),
    };

    let config_digest = manifest
        .pointer("/config/digest")
        .and_then(serde_json::Value::as_str)
        .ok_or("The image manifest names no config.")?;
    let config_digest = checked_digest(config_digest)?;
    let layers = manifest
        .get("layers")
        .and_then(serde_json::Value::as_array)
        .ok_or("The image manifest lists no layers.")?;
    let mut digests = Vec::with_capacity(layers.len());
    let mut declared: u64 = 0;
    for layer in layers {
        let digest = layer
            .get("digest")
            .and_then(serde_json::Value::as_str)
            .ok_or("An image layer has no digest.")?;
        digests.push(checked_digest(digest)?);
        let size = layer.get("size").and_then(serde_json::Value::as_u64);
        declared = declared.saturating_add(size.unwrap_or(0));
    }
    if declared > MAX_IMAGE_BYTES {
        return Err(too_large());
    }

    let config = registry.blob(config_digest, MAX_DOCUMENT_BYTES).await?;
    let mut left = MAX_IMAGE_BYTES;
    let mut layers = Vec::with_capacity(digests.len());
    for digest in digests {
        let layer = registry.blob(digest, left).await?;
        left = left.saturating_sub(layer.len() as u64);
        layers.push(layer);
    }
    Ok(ImageInput {
        config,
        layers,
        platforms,
    })
}

/// The entries of an image index (digest and platform), or `None` for a single image. Entries
/// for no platform (`unknown/unknown`: build attestations) are left out.
fn index_entries(manifest: &serde_json::Value) -> Result<Option<Vec<(String, Platform)>>, String> {
    let Some(entries) = manifest
        .get("manifests")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(None);
    };
    let mut images = Vec::new();
    for entry in entries {
        let platform = entry
            .get("platform")
            .and_then(|p| serde_json::from_value::<Platform>(p.clone()).ok())
            .unwrap_or_else(|| Platform::new("", ""));
        if platform.os == "unknown" || platform.architecture == "unknown" {
            continue;
        }
        let Some(digest) = entry.get("digest").and_then(serde_json::Value::as_str) else {
            continue;
        };
        images.push((checked_digest(digest)?.to_string(), platform));
    }
    Ok(Some(images))
}

/// A digest as the OCI spec writes one (`algorithm:encoded`), so a manifest cannot steer a
/// request to another path.
fn checked_digest(digest: &str) -> Result<&str, String> {
    let valid = digest.split_once(':').is_some_and(|(algorithm, encoded)| {
        !algorithm.is_empty()
            && !encoded.is_empty()
            && algorithm
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+._-".contains(c))
            && encoded
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "=_-".contains(c))
    });
    if valid {
        Ok(digest)
    } else {
        Err("The image names a digest that is not valid.".to_string())
    }
}

fn parse_json(bytes: &[u8]) -> Result<serde_json::Value, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("The image manifest is not valid: {e}"))
}

fn too_large() -> String {
    format!(
        "The image is larger than {} MiB, so it was not read.",
        MAX_IMAGE_BYTES / (1024 * 1024)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A registry held in memory: manifests and blobs by digest.
    #[derive(Default)]
    struct Held {
        manifests: HashMap<String, Vec<u8>>,
        blobs: HashMap<String, Vec<u8>>,
    }

    #[async_trait]
    impl Registry for Held {
        async fn manifest(&self, digest: &str) -> Result<Vec<u8>, String> {
            self.manifests
                .get(digest)
                .cloned()
                .ok_or("no manifest".into())
        }

        async fn blob(&self, digest: &str, limit: u64) -> Result<Vec<u8>, String> {
            let blob = self.blobs.get(digest).cloned().ok_or("no blob")?;
            if blob.len() as u64 > limit {
                return Err(too_large());
            }
            Ok(blob)
        }
    }

    fn digest(name: &str) -> String {
        format!(
            "sha256:{}",
            name.repeat(64).chars().take(64).collect::<String>()
        )
    }

    fn image(layers: &[(&str, u64)]) -> serde_json::Value {
        serde_json::json!({
            "config": {"digest": digest("c")},
            "layers": layers
                .iter()
                .map(|(name, size)| serde_json::json!({"digest": digest(name), "size": size}))
                .collect::<Vec<_>>(),
        })
    }

    fn held() -> Held {
        let mut held = Held::default();
        held.blobs.insert(digest("c"), b"{}".to_vec());
        held.blobs.insert(digest("a"), b"layer a".to_vec());
        held.blobs.insert(digest("b"), b"layer b".to_vec());
        held
    }

    #[tokio::test]
    async fn an_image_is_read_in_layer_order() {
        let input = read_image(&held(), image(&[("a", 7), ("b", 7)]))
            .await
            .unwrap();
        assert_eq!(input.config, b"{}");
        assert_eq!(input.layers, [b"layer a".to_vec(), b"layer b".to_vec()]);
        assert!(input.platforms.is_empty());
    }

    /// The amd64 image is read, and every real platform is kept for the platform rule; build
    /// attestations are not platforms.
    #[tokio::test]
    async fn an_index_reads_its_amd64_image_and_keeps_every_platform() {
        let mut held = held();
        let single = serde_json::to_vec(&image(&[("a", 7)])).unwrap();
        held.manifests.insert(digest("d"), single);
        let index = serde_json::json!({"manifests": [
            {"digest": digest("e"), "platform": {"os": "linux", "architecture": "arm64"}},
            {"digest": digest("d"), "platform": {"os": "linux", "architecture": "amd64"}},
            {"digest": digest("f"), "platform": {"os": "unknown", "architecture": "unknown"}},
        ]});
        let input = read_image(&held, index).await.unwrap();
        assert_eq!(input.layers, [b"layer a".to_vec()]);
        assert_eq!(
            input.platforms,
            [
                Platform::new("linux", "arm64"),
                Platform::new("linux", "amd64")
            ]
        );
    }

    /// An arm64-only index is still read, so the platform rule can say so.
    #[tokio::test]
    async fn an_index_without_amd64_reads_its_first_image() {
        let mut held = held();
        let single = serde_json::to_vec(&image(&[("b", 7)])).unwrap();
        held.manifests.insert(digest("e"), single);
        let index = serde_json::json!({"manifests": [
            {"digest": digest("e"), "platform": {"os": "linux", "architecture": "arm64"}},
        ]});
        let input = read_image(&held, index).await.unwrap();
        assert_eq!(input.layers, [b"layer b".to_vec()]);
        assert_eq!(input.platforms, [Platform::new("linux", "arm64")]);
    }

    #[tokio::test]
    async fn an_image_over_the_limit_is_not_read() {
        let huge = image(&[("a", MAX_IMAGE_BYTES + 1)]);
        let Err(error) = read_image(&held(), huge).await else {
            panic!("the image was read");
        };
        assert!(error.contains("larger than"), "{error}");
    }

    /// A manifest cannot turn a digest into another request path.
    #[tokio::test]
    async fn a_digest_that_is_a_path_is_refused() {
        let manifest = serde_json::json!({
            "config": {"digest": "sha256:../../../v2/other/manifests/latest"},
            "layers": [],
        });
        let Err(error) = read_image(&held(), manifest).await else {
            panic!("the image was read");
        };
        assert!(error.contains("not valid"), "{error}");
        assert!(checked_digest(&digest("a")).is_ok());
        assert!(checked_digest("sha256:").is_err());
        assert!(checked_digest("nodigest").is_err());
    }

    #[test]
    fn only_the_platforms_registry_is_read() {
        let aliases = ["old.registry.example".to_string()];
        let ours = |image: &str| PlatformRef::parse("registry.example", &aliases, image);
        assert_eq!(
            ours("registry.example/u-1/agent:1.0.0"),
            Some(PlatformRef {
                repository: "u-1/agent".into(),
                reference: "1.0.0".into(),
                names_host: true,
            })
        );
        assert_eq!(
            ours("old.registry.example/nasiko/echo@sha256:abc").map(|r| r.reference),
            Some("sha256:abc".into())
        );
        assert_eq!(
            ours("nasiko/echo").map(|r| (r.reference, r.names_host)),
            Some(("latest".into(), false))
        );
        // Another host is never read, whatever its path names.
        assert_eq!(ours("evil.example/u-1/agent:1.0.0"), None);
        assert_eq!(ours("localhost:5000/u-1/agent:1"), None);
    }
}
