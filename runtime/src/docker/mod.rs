pub mod batch;
pub mod sandbox;
mod stats;
pub use stats::DockerStatsProvider;

use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bollard::Docker;
use bollard::auth::DockerCredentials;
use bollard::container::LogsOptions;
use bollard::container::{
    Config, CreateContainerOptions, InspectContainerOptions, ListContainersOptions, LogOutput,
    RemoveContainerOptions, RestartContainerOptions, StartContainerOptions, StopContainerOptions,
    WaitContainerOptions,
};
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::image::{BuildImageOptions, CreateImageOptions, ImportImageOptions};
use bollard::models::{
    ContainerStateStatusEnum, HostConfig, Mount, MountTypeEnum, MountVolumeOptions, PortBinding,
};
use bollard::network::ConnectNetworkOptions;
use bollard::volume::CreateVolumeOptions;
use futures_util::{Stream, StreamExt};
use std::sync::Arc;
use tokio::io::{AsyncRead, ReadBuf};
use tracing::{info, instrument, warn};

use crate::{
    ContainerRuntime, ImageSource, SessionAttach, StdioHandle,
    error::{Result, RuntimeError},
    types::{
        BuildReport, ContainerId, DeploymentSpec, DeploymentStatus, InstanceInfo, RegistryAuth,
        RuntimeState, WorkspaceEntry, WorkspaceFile, WorkspaceRef, validate_build_inputs,
    },
};

// ── Config ─────────────────────────────────────────────────────────────────────

/// Configuration for the Docker runtime backend.
#[derive(Debug, Clone)]
pub struct DockerRuntimeConfig {
    /// IP address to bind container ports to.
    /// Default: `"127.0.0.1"` (loopback only). Use `"0.0.0.0"` for external access.
    pub bind_host: String,
    /// Docker network to attach agent containers to after they start.
    /// When set, `endpoint()` returns the container's IP on this network + internal port,
    /// so the server can reach agents even when running inside Docker itself.
    /// Example: `"nasiko-cloud-rs_default"` when running via docker-compose.
    /// Default: `None` (use host-mapped port at `localhost`).
    pub network: Option<String>,
    /// Per-operation timeout for Docker API calls (create, start, stop, inspect, logs).
    /// Default: 30 seconds.
    pub operation_timeout: Duration,
    /// Timeout for the entire image build stream. Docker builds can take minutes.
    /// This is intentionally separate from `operation_timeout` — never set them to the same value.
    /// Default: 30 minutes.
    pub build_timeout: Duration,
    /// OCI registry host (e.g. `"localhost:8443"`) to pull images from before creating containers.
    /// When set, images that don't already include a registry host are pulled from here first.
    /// Default: `None` (use Docker's local cache / Docker Hub).
    pub registry_host: Option<String>,
    /// Username for authenticating pulls of a private image (e.g. a private
    /// Docker Hub repo). `None` (the default) means every pull is anonymous —
    /// unchanged behavior for public images. Only meaningful together with
    /// `registry_password`; bollard needs both or neither.
    pub registry_username: Option<String>,
    /// Password or access token paired with `registry_username`. Read once at
    /// startup from server config — never logged, never echoed back in any
    /// API response.
    pub registry_password: Option<String>,
    /// Bare host of the registry `registry_username`/`registry_password`
    /// belong to (e.g. `ghcr.io`). `None` means Docker Hub. The credential is
    /// only attached to pulls from this host — never to any other registry,
    /// including the built-in one.
    pub registry_credentials_host: Option<String>,
    /// Name of the single named Docker volume every `--writable` agent shares
    /// (each mounted at a different `volume-subpath`, keyed by `container_id` —
    /// see [`DeploymentSpec::writable`](crate::types::DeploymentSpec::writable)).
    /// Created on first use if it doesn't already exist. Default: `"nasiko-agent-memory"`.
    pub agent_memory_volume: String,
    /// Image used by the short-lived helper container that pre-creates a
    /// `--writable` agent's subdirectory inside `agent_memory_volume` (Docker,
    /// unlike Kubernetes' `subPath`, does not create it automatically). Must
    /// have `mkdir` on its `PATH`. Default: `"alpine:3.21"` — override for
    /// air-gapped or internal mirror setups (mirrors the Kubernetes runtime's
    /// init-image config, same rationale).
    pub agent_memory_init_image: String,
}

impl Default for DockerRuntimeConfig {
    fn default() -> Self {
        DockerRuntimeConfig {
            bind_host: "127.0.0.1".to_owned(),
            network: None,
            operation_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(30 * 60),
            registry_host: None,
            registry_username: None,
            registry_password: None,
            registry_credentials_host: None,
            agent_memory_volume: "nasiko-agent-memory".to_owned(),
            agent_memory_init_image: "alpine:3.21".to_owned(),
        }
    }
}

// ── Public struct ──────────────────────────────────────────────────────────────

/// Docker-based agent runtime for local development.
///
/// Each agent maps to a single Docker container named `nasiko-agent-{container_id}`.
/// Names are deterministic — no fuzzy matching, no prefix heuristics.
///
/// # Limitations
/// - Replicas > 1 are clamped to 1 (Docker has no native multi-replica concept).
/// - Host ports are ephemeral: Docker assigns a free port at container start time.
///   Call [`endpoint`](ContainerRuntime::endpoint) after deploy to discover the bound port.
/// - Concurrent deploys of the same `container_id` may race; the caller is responsible
///   for serialising concurrent operations on the same agent.
pub struct DockerRuntime {
    client: Docker,
    config: DockerRuntimeConfig,
    image_source: Option<Arc<dyn ImageSource>>,
}

impl std::fmt::Debug for DockerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DockerRuntime").finish_non_exhaustive()
    }
}

// ── Constructor & helpers ──────────────────────────────────────────────────────

impl DockerRuntime {
    /// Connect to the local Docker daemon using the platform default
    /// (Unix socket on Linux/macOS, named pipe on Windows). Pings the daemon
    /// with up to 3 attempts (100ms / 500ms backoff) before returning.
    pub async fn new(config: DockerRuntimeConfig) -> Result<Self> {
        let client = Docker::connect_with_local_defaults()
            .map_err(|e| RuntimeError::BackendUnreachable(e.to_string()))?;

        let mut last_err = String::new();
        for attempt in 0u32..3 {
            match client.ping().await {
                Ok(_) => {
                    return Ok(DockerRuntime {
                        client,
                        config,
                        image_source: None,
                    });
                }
                Err(e) => {
                    last_err = e.to_string();
                    if attempt < 2 {
                        let delay = if attempt == 0 { 100 } else { 500 };
                        warn!(attempt, "Docker ping failed, retrying");
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
            }
        }
        Err(RuntimeError::BackendUnreachable(last_err))
    }

    /// Satisfy image-cache misses from `source` (via `docker load`) before
    /// falling back to a registry pull. Wired at the composition root; see
    /// [`ImageSource`].
    pub fn with_image_source(mut self, source: Arc<dyn ImageSource>) -> Self {
        self.image_source = Some(source);
        self
    }

    /// Deterministic container name for an agent: `nasiko-agent-{container_id}`.
    fn container_name(id: &ContainerId) -> String {
        format!("nasiko-agent-{}", id.as_str())
    }

    /// Build the registry credentials for image pulls from config, when both
    /// halves are set. `None` (either field unset) means anonymous pulls —
    /// unchanged behavior for public images.
    fn registry_credentials(&self) -> Option<DockerCredentials> {
        let username = self.config.registry_username.clone()?;
        let password = self.config.registry_password.clone()?;
        Some(DockerCredentials {
            username: Some(username),
            password: Some(password),
            // Which registry the credential is for — `pull_image` only
            // attaches it to pulls from this host.
            serveraddress: Some(
                self.config
                    .registry_credentials_host
                    .clone()
                    .unwrap_or_else(|| DOCKER_HUB_HOST.to_owned()),
            ),
            ..Default::default()
        })
    }

    /// Extract the agent ID from a container name, stripping the leading `/` that
    /// Docker adds and the `nasiko-agent-` prefix.
    fn container_id_from_name(name: &str) -> Option<ContainerId> {
        // Docker names arrive as "/nasiko-agent-{id}" from the list API
        let stripped = name.strip_prefix('/').unwrap_or(name);
        stripped.strip_prefix("nasiko-agent-").map(ContainerId::new)
    }

    /// Bring up the shared workspace-reader container if it isn't already.
    /// Called on every workspace request — one local `inspect_container` — so a
    /// daemon restart or a manual `docker rm` self-heals on the next read
    /// instead of needing a control-plane restart.
    async fn ensure_workspace_reader(&self) -> Result<()> {
        ensure_workspace_reader(
            &self.client,
            self.config.operation_timeout,
            &self.config.agent_memory_volume,
            &self.config.agent_memory_init_image,
        )
        .await
    }

    /// Idempotently ensures a bridge network named `name` exists. Called once at
    /// server startup for `MCP_SERVERS_NETWORK` — never per-deploy, to avoid a
    /// create/create race between concurrent deploys. Inspect-then-create rather
    /// than `check_duplicate` (Docker networks are keyed by random ID, not name,
    /// so `check_duplicate` cannot fully guarantee no duplicates are created).
    pub async fn ensure_network(&self, name: &str) -> Result<()> {
        match self
            .client
            .inspect_network(
                name,
                None::<bollard::network::InspectNetworkOptions<String>>,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(ref e) if is_not_found(e) => {
                self.client
                    .create_network(bollard::network::CreateNetworkOptions {
                        name: name.to_owned(),
                        driver: "bridge".to_owned(),
                        ..Default::default()
                    })
                    .await
                    .map_err(map_bollard_err)?;
                Ok(())
            }
            Err(e) => Err(map_bollard_err(e)),
        }
    }

    /// Connect an arbitrary container (by name or ID) to a Docker network.
    /// Used at startup to attach the server's own container to the MCP servers
    /// network when it runs inside Docker.
    pub async fn connect_container_to_network(&self, container: &str, network: &str) -> Result<()> {
        self.client
            .connect_network(
                network,
                bollard::network::ConnectNetworkOptions {
                    container,
                    ..Default::default()
                },
            )
            .await
            .map_err(map_bollard_err)
    }

    /// Names of every Docker network `container_id`'s container is currently
    /// attached to. Introspection helper (not part of `ContainerRuntime` — this
    /// is Docker-specific, used to verify network-segmentation guarantees in
    /// tests, e.g. that an uploaded MCP server's container is on
    /// `mcp_servers_network` only, never the default network agents/DB/Redis
    /// share).
    pub async fn container_networks(&self, container_id: &ContainerId) -> Result<Vec<String>> {
        container_id.validate()?;
        let name = DockerRuntime::container_name(container_id);
        let info = self
            .client
            .inspect_container(&name, None::<InspectContainerOptions>)
            .await
            .map_err(|e| {
                if is_not_found(&e) {
                    RuntimeError::ContainerNotFound(container_id.clone())
                } else {
                    map_bollard_err(e)
                }
            })?;
        Ok(info
            .network_settings
            .and_then(|ns| ns.networks)
            .map(|nets| nets.into_keys().collect())
            .unwrap_or_default())
    }
}

// ── Error mapping ──────────────────────────────────────────────────────────────

fn is_not_found(err: &bollard::errors::Error) -> bool {
    matches!(
        err,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// Returns true for HTTP 304 (Not Modified) — e.g., stop on an already-stopped
/// container or start on an already-running container.
fn is_not_modified(err: &bollard::errors::Error) -> bool {
    matches!(
        err,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 304,
            ..
        }
    )
}

/// Returns true for HTTP 409 (Conflict) — e.g. creating a container whose name
/// another request already took.
fn is_conflict(err: &bollard::errors::Error) -> bool {
    matches!(
        err,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 409,
            ..
        }
    )
}

/// Prepend the build steps that ran before a mid-stream failure to the error, keeping its variant,
/// so a failed build's log is the whole story (steps + reason), not just the final line. A no-op when
/// nothing was captured yet.
fn prepend_build_steps(logs: &str, err: RuntimeError) -> RuntimeError {
    let steps = logs.trim_end();
    if steps.is_empty() {
        return err;
    }
    match err {
        RuntimeError::Internal(m) => RuntimeError::Internal(format!("{steps}\n{m}")),
        RuntimeError::ImageNotFound(m) => RuntimeError::ImageNotFound(format!("{steps}\n{m}")),
        RuntimeError::BackendUnreachable(m) => {
            RuntimeError::BackendUnreachable(format!("{steps}\n{m}"))
        }
        RuntimeError::ResourceConflict(m) => {
            RuntimeError::ResourceConflict(format!("{steps}\n{m}"))
        }
        other => RuntimeError::Internal(format!("{steps}\n{other}")),
    }
}

fn map_bollard_err(err: bollard::errors::Error) -> RuntimeError {
    warn!(error = %err, "bollard API error");
    match &err {
        bollard::errors::Error::IOError { .. }
        | bollard::errors::Error::HyperResponseError { .. } => {
            RuntimeError::BackendUnreachable(err.to_string())
        }
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message,
        } if message.contains("No such image") => RuntimeError::ImageNotFound(message.clone()),
        bollard::errors::Error::DockerResponseServerError {
            status_code: 409,
            message,
        } => RuntimeError::ResourceConflict(message.clone()),
        // bollard folds a mid-stream `{"error": ...}` payload (build/pull/push)
        // into this variant, but its `Display` is the bare string "Docker stream
        // error" — the daemon's actual message lives only in the field. Surface
        // it, or every mid-stream build failure reaches the operator as an
        // untraceable "internal error: Docker stream error".
        bollard::errors::Error::DockerStreamError { error } => {
            RuntimeError::Internal(error.clone())
        }
        _ => RuntimeError::Internal(err.to_string()),
    }
}

// ── State mapping ──────────────────────────────────────────────────────────────

/// Map a Docker container state to [`RuntimeState`].
///
/// For EXITED containers, a zero exit code means intentionally stopped;
/// a non-zero exit code means the process crashed.
fn map_container_state(
    status: Option<ContainerStateStatusEnum>,
    exit_code: Option<i64>,
) -> RuntimeState {
    match status {
        Some(ContainerStateStatusEnum::RUNNING) => RuntimeState::Running,
        Some(ContainerStateStatusEnum::CREATED) | Some(ContainerStateStatusEnum::RESTARTING) => {
            RuntimeState::Pending
        }
        Some(ContainerStateStatusEnum::PAUSED) | Some(ContainerStateStatusEnum::REMOVING) => {
            RuntimeState::Stopped
        }
        Some(ContainerStateStatusEnum::EXITED) => match exit_code {
            Some(0) | None => RuntimeState::Stopped,
            _ => RuntimeState::Crashed,
        },
        Some(ContainerStateStatusEnum::DEAD) => RuntimeState::Crashed,
        _ => RuntimeState::Unknown,
    }
}

/// Map the plain `state` string from `ContainerSummary` (list API) to [`RuntimeState`].
/// No exit code is available in list responses — EXITED is mapped to Stopped conservatively.
/// Use [`status`](ContainerRuntime::status) for accurate state when exit code matters.
fn map_summary_state(state: Option<&str>) -> RuntimeState {
    match state {
        Some("running") => RuntimeState::Running,
        Some("created") | Some("restarting") => RuntimeState::Pending,
        Some("exited") | Some("paused") | Some("removing") => RuntimeState::Stopped,
        Some("dead") => RuntimeState::Crashed,
        _ => RuntimeState::Unknown,
    }
}

/// Parse Docker's `State.StartedAt`. Returns `None` for the "never started"
/// sentinel (`"0001-01-01T00:00:00Z"`) or unparseable values.
fn parse_docker_started_at(raw: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::Datelike;

    let parsed = chrono::DateTime::parse_from_rfc3339(raw?).ok()?;
    // Docker reports year 1 for containers that never started; treat anything
    // implausibly old as the sentinel rather than a real start time.
    if parsed.year() < 2000 {
        return None;
    }
    Some(parsed.with_timezone(&chrono::Utc))
}

// ── Port helpers ───────────────────────────────────────────────────────────────

type PortBindingsMap = HashMap<String, Option<Vec<PortBinding>>>;
type ExposedPortsMap = HashMap<String, HashMap<(), ()>>;

/// Build port bindings and exposed-ports maps from a port list.
/// Host port is left empty so Docker assigns an ephemeral port.
/// `bind_host` controls which interface ports are bound to (default: `"127.0.0.1"`).
fn build_port_config(ports: &[u16], bind_host: &str) -> (PortBindingsMap, ExposedPortsMap) {
    let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    let mut exposed_ports: HashMap<String, HashMap<(), ()>> = HashMap::new();

    for &port in ports {
        let key = format!("{port}/tcp");
        exposed_ports.insert(key.clone(), HashMap::new());
        port_bindings.insert(
            key,
            Some(vec![PortBinding {
                host_ip: Some(bind_host.to_owned()),
                // Empty string → Docker picks an available ephemeral port
                host_port: Some(String::new()),
            }]),
        );
    }

    (port_bindings, exposed_ports)
}

/// The `--writable` agent-memory subdirectory path for `spec`, namespaced by
/// owning user — see `DeploymentSpec::writable`'s doc comment. An
/// organizational aid only, not an access-control boundary.
fn agent_memory_subpath(spec: &DeploymentSpec) -> String {
    format!("{}/{}", spec.owner_id, spec.container_id.as_str())
}

/// The `user` a container runs as: the conventional "nobody" uid:gid for fully
/// hardened agents, otherwise whatever the image declares (root for most).
///
/// `--writable` agents deliberately keep the image's user (typically root):
/// read-only root already confines their writes to the `/workspace` mount and
/// `/tmp` tmpfs, and running as root lets them write into the volume subdir
/// without depending on a deploy-time `chown` (Docker has no `fsGroup`, and the
/// image may declare its own non-65534 user). `KubeRuntime` uses `fsGroup: 65534`
/// to solve the same problem the other way; each runtime is internally
/// consistent, and the workspace reader only ever reads world-readable files.
fn run_as_user(spec: &DeploymentSpec) -> Option<String> {
    spec.harden.then(|| "65534:65534".to_owned())
}

/// A named-volume mount of `volume`'s `subpath` at `target` (Docker's `volume-subpath`).
/// Shared with the sandbox provider so both lay the workspace mount out identically.
/// `no_copy: true` disables Docker's volume copy-up, which would otherwise overwrite an
/// empty subpath's `65534:65534` ownership (set by `ensure_agent_memory_subdir`) with the
/// image's `WORKDIR` `root:root` metadata on container creation.
fn volume_subpath_mount(target: &str, volume: &str, subpath: &str) -> Mount {
    Mount {
        target: Some(target.to_owned()),
        source: Some(volume.to_owned()),
        typ: Some(MountTypeEnum::VOLUME),
        volume_options: Some(MountVolumeOptions {
            no_copy: Some(true),
            subpath: Some(subpath.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Builds the `HostConfig` for a container. `spec.harden` or `spec.writable`
/// both get **filesystem** hardening — read-only rootfs plus a `/tmp` tmpfs;
/// only full `spec.harden` additionally drops capabilities and sets
/// no-new-privileges. Pure and hermetically testable: no Docker client involved.
///
/// `writable` takes the filesystem half because otherwise the two runtimes
/// disagree about where a stray write lands. `KubeRuntime` gives every writable
/// pod a read-only root, so an agent that writes an absolute path outside its
/// mount fails loudly there — while on Docker the same write silently landed on
/// the ephemeral container layer and was lost on the next restart, the opposite
/// of what `--writable` promises. Read-only root makes `/workspace` (or the
/// `--writable-path`) plus `/tmp` the only writable locations, which makes the
/// promise true — but it does *not* drop capabilities, because `--writable` is
/// about *where* writes land, not privilege reduction, and some agents shell
/// out to tools that need those capabilities.
fn build_host_config(
    spec: &DeploymentSpec,
    port_bindings: PortBindingsMap,
    agent_memory_volume: &str,
) -> HostConfig {
    let lim = spec.resources.as_ref().cloned().unwrap_or_default();
    // `--writable`: mount the shared agent-memory volume at /workspace, scoped to
    // this agent's own subdirectory via `volume-subpath` (Docker's analogue of a
    // Kubernetes subPath — see DeploymentSpec::writable's doc comment). The
    // subdirectory itself is pre-created by `ensure_agent_memory_subdir` before
    // this container is created; Docker (unlike Kubernetes) does not create it.
    let mounts = spec.writable.then(|| {
        vec![volume_subpath_mount(
            spec.writable_mount_path(),
            agent_memory_volume,
            &agent_memory_subpath(spec),
        )]
    });
    let base = HostConfig {
        port_bindings: Some(port_bindings),
        memory: Some(parse_memory_bytes(&lim.memory)),
        nano_cpus: Some(lim.cpu_milli as i64 * 1_000_000),
        // Without this, Docker creates every container on the default "bridge"
        // network first; `create_and_start`'s later `connect_network` call
        // only ever ADDS the target network, it never removes "bridge" — so a
        // network-segmented deploy (network_override) ended up dual-homed on
        // both the isolated network and the default one, defeating the whole
        // point of segmentation (RUN-11, found via a real isolation test, not
        // theoretical). Only `network_override` deploys are re-homed this way;
        // ordinary agent deploys (which never set it) are unaffected.
        network_mode: spec.network_override.clone(),
        mounts,
        runtime: spec.overrides.runtime_class.clone(),
        ..Default::default()
    };
    if !spec.harden && !spec.writable {
        return base;
    }
    HostConfig {
        // Read-only root for both: it is what makes `/workspace` (or the
        // `--writable-path`) plus `/tmp` the *only* writable locations, so a
        // stray write to the image filesystem fails loudly instead of silently
        // landing on the ephemeral layer and being lost on the next restart.
        readonly_rootfs: Some(true),
        // The `/tmp` tmpfs comes along for writable too: without a writable
        // `/tmp`, read-only root breaks agents that use it at runtime (opencode,
        // the coding/claude-sdk agents). `KubeRuntime` gives a pod a writable `/tmp`
        // only with a scratch area (`WorkloadOverrides::scratch_bytes`).
        tmpfs: Some(HashMap::from([("/tmp".to_owned(), "size=64m".to_owned())])),
        // Capability/privilege hardening is full-`--harden` only. `--writable`
        // is about *where writes land*, not dropping capabilities — some agents
        // shell out to tools (cargo/git/rustc) that need them, and read-only
        // root already delivers the write-confinement `--writable` promises.
        cap_drop: spec.harden.then(|| vec!["ALL".to_owned()]),
        security_opt: spec
            .harden
            .then(|| vec!["no-new-privileges:true".to_owned()]),
        ..base
    }
}

/// Extract the first bound host port from a `NetworkSettings.Ports` map.
/// Ports are sorted numerically so the lowest container port is preferred.
/// Returns `None` if no bindings are present.
fn extract_host_port(ports: &HashMap<String, Option<Vec<PortBinding>>>) -> Option<String> {
    let mut keys: Vec<&String> = ports.keys().collect();
    // Numeric sort: "10000/tcp" < "9000/tcp" lexicographically but 9000 < 10000 numerically
    keys.sort_by_key(|k| {
        k.split('/')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(0)
    });

    for key in keys {
        if let Some(Some(bindings)) = ports.get(key)
            && let Some(binding) = bindings.first()
            && let Some(hp) = &binding.host_port
            && !hp.is_empty()
        {
            return Some(hp.clone());
        }
    }
    None
}

// ── Resource helpers ───────────────────────────────────────────────────────────

/// Parse a memory string (`"512Mi"`, `"1Gi"`, or bare bytes) into bytes.
fn parse_memory_bytes(s: &str) -> i64 {
    let msg = "parse_memory_bytes called with unvalidated input";
    let overflow = "memory value overflows i64 — validate() should have rejected this";
    if let Some(n) = s.strip_suffix("Gi") {
        n.parse::<i64>()
            .expect(msg)
            .checked_mul(1024 * 1024 * 1024)
            .expect(overflow)
    } else if let Some(n) = s.strip_suffix("Mi") {
        n.parse::<i64>()
            .expect(msg)
            .checked_mul(1024 * 1024)
            .expect(overflow)
    } else if let Some(n) = s.strip_suffix("G") {
        n.parse::<i64>()
            .expect(msg)
            .checked_mul(1_000_000_000)
            .expect(overflow)
    } else if let Some(n) = s.strip_suffix("M") {
        n.parse::<i64>()
            .expect(msg)
            .checked_mul(1_000_000)
            .expect(overflow)
    } else {
        s.parse::<i64>().expect(msg)
    }
}

/// The container's non-empty IP address on the named network, if it is attached to it.
/// Shared with the sandbox provider's `attach`.
fn network_ip<'a>(ns: &'a bollard::models::NetworkSettings, network: &str) -> Option<&'a str> {
    ns.networks
        .as_ref()
        .and_then(|nets| nets.get(network))
        .and_then(|n| n.ip_address.as_deref())
        .filter(|ip| !ip.is_empty())
}

/// Resolve the endpoint URL for a running container.
///
/// When `network` is `Some(name)`, looks up the container's IP on that network
/// and uses the lowest *container* port (not the host-mapped port). This lets
/// the server reach agents when both run inside Docker on the same network.
///
/// Falls back to `http://localhost:<host_port>` when:
/// - `network` is `None`, or
/// - the container is not connected to the named network.
fn extract_endpoint(
    network_settings: &Option<bollard::models::NetworkSettings>,
    network: Option<&str>,
) -> Option<String> {
    let ns = network_settings.as_ref()?;

    // Try the named network first: use container IP + lowest container port
    if let Some(net_name) = network {
        let ip = network_ip(ns, net_name);

        if let Some(ip) = ip {
            // Pick the lowest container port from exposed bindings
            if let Some(ports) = ns.ports.as_ref() {
                let mut keys: Vec<&String> = ports.keys().collect();
                keys.sort_by_key(|k| {
                    k.split('/')
                        .next()
                        .and_then(|p| p.parse::<u16>().ok())
                        .unwrap_or(0)
                });
                for key in keys {
                    if let Some(container_port) =
                        key.split('/').next().and_then(|p| p.parse::<u16>().ok())
                    {
                        return Some(format!("http://{ip}:{container_port}"));
                    }
                }
            }
        }
    }

    // Try any network the container is actually on (covers network_override
    // containers whose network differs from the runtime's default).
    if network.is_some()
        && let Some(nets) = ns.networks.as_ref()
    {
        for ep_net in nets.values() {
            let ip = ep_net.ip_address.as_deref().filter(|ip| !ip.is_empty());
            if let Some(ip) = ip
                && let Some(ports) = ns.ports.as_ref()
            {
                let mut keys: Vec<&String> = ports.keys().collect();
                keys.sort_by_key(|k| {
                    k.split('/')
                        .next()
                        .and_then(|p| p.parse::<u16>().ok())
                        .unwrap_or(0)
                });
                for key in &keys {
                    if let Some(container_port) =
                        key.split('/').next().and_then(|p| p.parse::<u16>().ok())
                    {
                        return Some(format!("http://{ip}:{container_port}"));
                    }
                }
            }
        }
    }

    // Fall back to host-mapped port
    ns.ports
        .as_ref()
        .and_then(extract_host_port)
        .map(|hp| format!("http://localhost:{hp}"))
}

/// Label recording the JSON-serialized `DeploymentSpec::env_vars` applied at
/// container-creation time, so `deploy()` can detect env/secret changes on a
/// redeploy with an unchanged image tag (RUN-10a).
///
/// `inspect_container().config.env` is NOT usable for this: it reports the full
/// *merged* env (image-declared vars like `PATH` plus what we passed in), which is
/// always a superset of `spec.env_vars` — comparing against it produces a false
/// "changed" on every deploy. Recording exactly what we asked for, and diffing
/// against that, avoids the false positive.
const ENV_VARS_LABEL: &str = "nasiko.com/env-vars";

/// The [`WorkloadOverrides`](crate::WorkloadOverrides) a container was created with, as JSON,
/// so a later deploy recreates it when its command or runtime changed. A container created before
/// this label carries none, which reads as the defaults it was in fact created with.
const OVERRIDES_LABEL: &str = "nasiko.com/workload-overrides";

/// Whether the overrides recorded on a container ([`OVERRIDES_LABEL`]) differ from `wanted`.
/// Only what Docker applies counts: the command and the runtime.
fn overrides_changed(
    config: Option<&bollard::models::ContainerConfig>,
    wanted: &crate::WorkloadOverrides,
) -> bool {
    let recorded: crate::WorkloadOverrides = config
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get(OVERRIDES_LABEL))
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_default();
    recorded.command != wanted.command || recorded.runtime_class != wanted.runtime_class
}

/// The container's `Entrypoint` and `Cmd` for `command`: none of either for an empty one (the
/// image's own), else `command` with an empty `Cmd`, so the image's `CMD` is dropped as
/// Kubernetes drops it when a pod names a `command`.
fn process_argv(command: &[String]) -> (Option<Vec<String>>, Option<Vec<String>>) {
    if command.is_empty() {
        (None, None)
    } else {
        (Some(command.to_vec()), Some(Vec::new()))
    }
}

/// Read back the env vars recorded in [`ENV_VARS_LABEL`] on a running container.
/// Returns `None` if the label is missing (pre-fix container) or fails to parse —
/// callers should treat that as "unknown, assume changed" rather than as "unchanged".
fn stored_env_vars(
    config: Option<&bollard::models::ContainerConfig>,
) -> Option<HashMap<String, String>> {
    config
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get(ENV_VARS_LABEL))
        .and_then(|v| serde_json::from_str(v).ok())
}

// ── Deploy helpers ─────────────────────────────────────────────────────────────

/// Create and start a container from a `DeploymentSpec`.
/// If `network` is `Some`, the container is also connected to that Docker network
/// after starting so that server-side code running inside Docker can reach it.
#[allow(clippy::too_many_arguments)]
async fn create_and_start(
    client: &Docker,
    spec: &DeploymentSpec,
    bind_host: &str,
    network: Option<&str>,
    timeout: Duration,
    registry_host: Option<&str>,
    registry_credentials: Option<&DockerCredentials>,
    image_source: Option<&dyn ImageSource>,
    agent_memory_volume: &str,
    agent_memory_init_image: &str,
) -> Result<()> {
    let name = DockerRuntime::container_name(&spec.container_id);

    ensure_image_present(
        client,
        &spec.image,
        registry_host,
        registry_credentials,
        image_source,
        spec.force_pull,
    )
    .await?;

    if spec.writable {
        ensure_agent_memory_subdir(
            client,
            timeout,
            agent_memory_volume,
            agent_memory_init_image,
            &agent_memory_subpath(spec),
        )
        .await?;
    }

    // The writable directory *is* the agent's HOME. Agents that keep state or
    // cache under `$HOME` (opencode, most CLIs) then write it into the persistent
    // mount instead of the image filesystem — which, under read-only root, is the
    // difference between working and crashing on a `mkdir $HOME`. Only defaulted:
    // an explicit `HOME` in the caller's env still wins.
    let mut env_map = spec.env_vars.clone();
    if spec.writable {
        env_map
            .entry("HOME".to_owned())
            .or_insert_with(|| spec.writable_mount_path().to_owned());
    }
    let env_vec: Vec<String> = env_map.iter().map(|(k, v)| format!("{k}={v}")).collect();

    let (port_bindings, exposed_ports) = build_port_config(&spec.ports, bind_host);

    let host_config = build_host_config(spec, port_bindings, agent_memory_volume);

    // Record the env vars we actually asked for as a label (see ENV_VARS_LABEL) so a
    // later deploy() can detect changes without being confused by image-baked-in vars
    // (e.g. PATH) that `inspect_container` reports as part of the merged env.
    let env_json = serde_json::to_string(&spec.env_vars).unwrap_or_default();
    let overrides_json = serde_json::to_string(&spec.overrides).unwrap_or_default();
    let labels = HashMap::from([
        (ENV_VARS_LABEL.to_owned(), env_json),
        (OVERRIDES_LABEL.to_owned(), overrides_json),
    ]);

    let user = run_as_user(spec);
    let (entrypoint, cmd) = process_argv(&spec.overrides.command);

    let config = Config {
        image: Some(spec.image.clone()),
        entrypoint,
        cmd,
        env: Some(env_vec),
        exposed_ports: Some(exposed_ports),
        host_config: Some(host_config),
        labels: Some(labels),
        user,
        ..Default::default()
    };

    let options = CreateContainerOptions {
        name: name.as_str(),
        platform: None,
    };

    tokio::time::timeout(timeout, client.create_container(Some(options), config))
        .await
        .map_err(|_| RuntimeError::Timeout("create_container".to_owned()))?
        .map_err(map_bollard_err)?;

    tokio::time::timeout(
        timeout,
        client.start_container(&name, None::<StartContainerOptions<String>>),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("start_container".to_owned()))?
    .map_err(map_bollard_err)?;

    // `network_override` deploys already got `net` as their sole `NetworkMode`
    // at creation (see `build_host_config`) — connecting again here would just
    // error "already attached". Only deploys that rely on the runtime's
    // *default* network (agents, which never set `network_override`) still
    // need this explicit post-start connect, since their `NetworkMode` at
    // creation was Docker's own default ("bridge"), not `net`.
    if let Some(net) = network
        && spec.network_override.is_none()
    {
        let connect_opts = ConnectNetworkOptions {
            container: name.as_str(),
            ..Default::default()
        };
        tokio::time::timeout(timeout, client.connect_network(net, connect_opts))
            .await
            .map_err(|_| RuntimeError::Timeout("connect_network".to_owned()))?
            .map_err(map_bollard_err)?;
    }

    Ok(())
}

/// Ensures `volume` exists and already contains a `subdir` directory, so a
/// `--writable` agent's real container can mount it via `volume-subpath`
/// immediately after. Unlike Kubernetes' `subPath`, Docker's `volume-subpath`
/// does not create the target directory itself — attempting to mount a
/// not-yet-existing one fails outright (verified against a real daemon).
///
/// Runs a short-lived helper container (`init_image`, must have `sh`, `mkdir`,
/// `stat` and `chown` on `PATH`) that mounts the *whole* volume (no subpath)
/// and creates `subdir` inside it. `create_volume` is idempotent — safe to call
/// on every deploy.
///
/// It also hands the directory to uid 65534, the uid `--writable` agents run
/// as (see `build_host_config`). Docker has no `fsGroup`, so this is the
/// analogue of the pod-level `fsGroup: 65534` the Kubernetes runtime sets: a
/// kubelet/daemon-created directory is root-owned, which a non-root agent
/// cannot write to. The `chown` is guarded on the directory's current owner
/// rather than run unconditionally — the same reasoning as Kubernetes'
/// `fsGroupChangePolicy: OnRootMismatch`, since the recursive walk is O(files)
/// and would otherwise be paid on every single deploy. It runs once: on the
/// first deploy after this uid change, migrating whatever the agent wrote back
/// when it ran as root.
async fn ensure_agent_memory_subdir(
    client: &Docker,
    timeout: Duration,
    volume: &str,
    init_image: &str,
    subdir: &str,
) -> Result<()> {
    tokio::time::timeout(
        timeout,
        client.create_volume(CreateVolumeOptions {
            name: volume.to_owned(),
            ..Default::default()
        }),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("create_volume".to_owned()))?
    .map_err(map_bollard_err)?;

    if client.inspect_image(init_image).await.is_err() {
        pull_image(client, init_image, None, None).await?;
    }

    // Named per-agent (not a fixed name) so two different agents' first
    // `--writable` deploy can't race each other creating this helper — each
    // only ever contends with a *previous* attempt for the *same* agent.
    // `subdir` is `{owner_id}/{container_id}` — Docker container names can't
    // contain `/`, so sanitize just for the name (the real nested path below,
    // used for `mkdir -p` and the mount, is untouched).
    let helper_name = format!("nasiko-memory-init-{}", subdir.replace('/', "-"));

    // Remove any leftover from a previous, interrupted attempt for this same
    // agent — container names are unique daemon-wide, so a stale one here
    // would make create_container below fail with a 409 conflict.
    remove_memory_init_helper(client, &helper_name).await;

    let config = Config {
        image: Some(init_image.to_owned()),
        cmd: Some(agent_memory_init_cmd(subdir)),
        host_config: Some(HostConfig {
            mounts: Some(vec![Mount {
                target: Some("/data".to_owned()),
                source: Some(volume.to_owned()),
                typ: Some(MountTypeEnum::VOLUME),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let create_result = tokio::time::timeout(
        timeout,
        client.create_container(
            Some(CreateContainerOptions {
                name: helper_name.as_str(),
                platform: None,
            }),
            config,
        ),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("create_container (agent-memory init)".to_owned()))?
    .map_err(map_bollard_err);

    if let Err(e) = create_result {
        remove_memory_init_helper(client, &helper_name).await;
        return Err(e);
    }

    let start_result = tokio::time::timeout(
        timeout,
        client.start_container(&helper_name, None::<StartContainerOptions<String>>),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("start_container (agent-memory init)".to_owned()))?
    .map_err(map_bollard_err);

    if let Err(e) = start_result {
        remove_memory_init_helper(client, &helper_name).await;
        return Err(e);
    }

    let wait_result = tokio::time::timeout(
        timeout,
        client
            .wait_container(&helper_name, None::<WaitContainerOptions<String>>)
            .next(),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("wait_container (agent-memory init)".to_owned()));

    remove_memory_init_helper(client, &helper_name).await;

    match wait_result? {
        Some(Ok(res)) if res.status_code == 0 => Ok(()),
        Some(Ok(res)) => Err(RuntimeError::Internal(format!(
            "agent-memory init container exited with status {}",
            res.status_code
        ))),
        Some(Err(e)) => Err(map_bollard_err(e)),
        None => Err(RuntimeError::Internal(
            "agent-memory init container: wait stream ended with no result".to_owned(),
        )),
    }
}

/// The init helper's argv: prepare the agent's subdirectory — create it and hand
/// it to uid 65534. The body is [`crate::types::WORKSPACE_SETUP_SCRIPT`], shared
/// with `KubeRuntime`'s writable initContainer so both backends lay the directory
/// out identically.
fn agent_memory_init_cmd(subdir: &str) -> Vec<String> {
    vec![
        "sh".to_owned(),
        "-c".to_owned(),
        // `$1`, not string interpolation: the path is data to the shell, never
        // code, so nothing in a subdirectory name can be executed.
        crate::types::WORKSPACE_SETUP_SCRIPT.to_owned(),
        "_".to_owned(),
        format!("/data/{subdir}"),
    ]
}

/// Force-removes the agent-memory init helper container, ignoring any error
/// (it may never have been created, or already be gone) — best-effort cleanup,
/// never itself a reason to fail the deploy.
async fn remove_memory_init_helper(client: &Docker, name: &str) {
    let _ = client
        .remove_container(
            name,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;
}

// ── Workspace reader ───────────────────────────────────────────────────────────

/// Name of the single long-lived helper container that reads every agent's
/// `--writable` directory. One per daemon, not one per request: starting a
/// container per download would put its start latency in front of every click,
/// and N concurrent downloads would mean N containers.
const WORKSPACE_READER_NAME: &str = "nasiko-workspace-reader";

/// Cap on how many files one `list_workspace` call reports. The volume is
/// 20Gi-scale, so an agent that writes a deep tree must not turn a UI request
/// into an unbounded response.
const WORKSPACE_LIST_LIMIT: usize = 5_000;

/// Ensures the workspace-reader container exists and is running, so
/// `list_workspace`/`read_workspace_file` have somewhere to exec.
///
/// It mounts the *whole* agent-memory volume (no `volume-subpath`) **read-only**
/// at `/data`, which is what lets one container serve every agent and what makes
/// reads work while the agent itself is stopped, destroyed or crash-looping. The
/// read-only mount is the guarantee that a helper with a shell can never mutate
/// an agent's data; per-agent scoping is enforced by the caller, which is the
/// only thing that builds the path.
///
/// Idempotent, and self-healing across daemon restarts: an existing-but-stopped
/// container is started rather than recreated.
async fn ensure_workspace_reader(
    client: &Docker,
    timeout: Duration,
    volume: &str,
    image: &str,
) -> Result<()> {
    match client
        .inspect_container(WORKSPACE_READER_NAME, None::<InspectContainerOptions>)
        .await
    {
        Ok(info) => {
            let running = info
                .state
                .as_ref()
                .and_then(|st| st.status)
                .is_some_and(|st| st == ContainerStateStatusEnum::RUNNING);
            if running {
                return Ok(());
            }
            // Left over from a daemon restart. Starting beats recreating — the
            // container holds no state of its own.
            let started = tokio::time::timeout(
                timeout,
                client
                    .start_container(WORKSPACE_READER_NAME, None::<StartContainerOptions<String>>),
            )
            .await;
            match started {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(e)) if is_not_modified(&e) => return Ok(()),
                // Wedged in a state we can't revive; rebuild it below.
                _ => {
                    let _ = client
                        .remove_container(
                            WORKSPACE_READER_NAME,
                            Some(RemoveContainerOptions {
                                force: true,
                                ..Default::default()
                            }),
                        )
                        .await;
                }
            }
        }
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(map_bollard_err(e)),
    }

    if client.inspect_image(image).await.is_err() {
        pull_image(client, image, None, None).await?;
    }

    let config = Config {
        image: Some(image.to_owned()),
        // Idles until exec'd into. `sleep infinity` is busybox-supported.
        cmd: Some(vec!["sleep".to_owned(), "infinity".to_owned()]),
        host_config: Some(HostConfig {
            mounts: Some(vec![Mount {
                target: Some(WORKSPACE_READER_MOUNT.to_owned()),
                source: Some(volume.to_owned()),
                typ: Some(MountTypeEnum::VOLUME),
                read_only: Some(true),
                ..Default::default()
            }]),
            // Nothing here needs the network, and a container holding every
            // agent's files should not be able to reach one.
            network_mode: Some("none".to_owned()),
            readonly_rootfs: Some(true),
            cap_drop: Some(vec!["ALL".to_owned()]),
            // Reading *any* agent's file is the job, and agents run as uid
            // 65534 with whatever umask they choose — a restrictive one would
            // otherwise be unreadable here. `DAC_READ_SEARCH` grants exactly
            // that and nothing else: bypass read permission, never write. The
            // mount above is read-only, so this cannot become a write path,
            // and which file gets read is decided by the caller, not here.
            cap_add: Some(vec!["DAC_READ_SEARCH".to_owned()]),
            security_opt: Some(vec!["no-new-privileges:true".to_owned()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let created = tokio::time::timeout(
        timeout,
        client.create_container(
            Some(CreateContainerOptions {
                name: WORKSPACE_READER_NAME,
                platform: None,
            }),
            config,
        ),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("create_container (workspace reader)".to_owned()))?;

    // 409 means a concurrent request won the race — its container serves just
    // as well as ours would have.
    if let Err(e) = created
        && !is_conflict(&e)
    {
        return Err(map_bollard_err(e));
    }

    match tokio::time::timeout(
        timeout,
        client.start_container(WORKSPACE_READER_NAME, None::<StartContainerOptions<String>>),
    )
    .await
    .map_err(|_| RuntimeError::Timeout("start_container (workspace reader)".to_owned()))?
    {
        Ok(()) => Ok(()),
        Err(e) if is_not_modified(&e) || is_conflict(&e) => Ok(()),
        Err(e) => Err(map_bollard_err(e)),
    }
}

/// Where the agent-memory volume is mounted inside the workspace reader.
const WORKSPACE_READER_MOUNT: &str = "/data";

/// Runs `cmd` in the workspace reader and returns its stdout, failing if the
/// command exits non-zero (stderr is folded into the error).
///
/// `cmd` is an argv vector, never a shell string — where a shell is genuinely
/// needed the path is passed as a positional parameter (`sh -c '…' _ "$path"`)
/// so it is data to the shell, not code.
async fn exec_capture(client: &Docker, timeout: Duration, cmd: Vec<String>) -> Result<String> {
    let exec = client
        .create_exec(
            WORKSPACE_READER_NAME,
            CreateExecOptions {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                cmd: Some(cmd),
                ..Default::default()
            },
        )
        .await
        .map_err(map_bollard_err)?;

    let collect = async {
        let StartExecResults::Attached { mut output, .. } = client
            .start_exec(&exec.id, None)
            .await
            .map_err(map_bollard_err)?
        else {
            return Err(RuntimeError::Internal(
                "workspace reader: exec detached unexpectedly".to_owned(),
            ));
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        while let Some(chunk) = output.next().await {
            match chunk.map_err(map_bollard_err)? {
                LogOutput::StdOut { message } => stdout.extend_from_slice(&message),
                LogOutput::StdErr { message } => stderr.extend_from_slice(&message),
                _ => {}
            }
        }
        Ok::<_, RuntimeError>((stdout, stderr))
    };

    let (stdout, stderr) = tokio::time::timeout(timeout, collect)
        .await
        .map_err(|_| RuntimeError::Timeout("workspace reader exec".to_owned()))??;

    // Only meaningful after the output stream has drained.
    let code = client
        .inspect_exec(&exec.id)
        .await
        .map_err(map_bollard_err)?
        .exit_code
        .unwrap_or(0);
    if code != 0 {
        return Err(RuntimeError::Internal(format!(
            "workspace reader exited {code}: {}",
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Streams `cmd`'s stdout out of the workspace reader without buffering it.
///
/// Anything the command writes to stderr aborts the stream: the caller has
/// already stat'd the file, so stderr here means the read failed partway and a
/// truncated body would be silently wrong.
async fn exec_stream(
    client: &Docker,
    cmd: Vec<String>,
) -> Result<futures_util::stream::BoxStream<'static, Result<bytes::Bytes>>> {
    let exec = client
        .create_exec(
            WORKSPACE_READER_NAME,
            CreateExecOptions {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                cmd: Some(cmd),
                ..Default::default()
            },
        )
        .await
        .map_err(map_bollard_err)?;

    let StartExecResults::Attached { output, .. } = client
        .start_exec(&exec.id, None)
        .await
        .map_err(map_bollard_err)?
    else {
        return Err(RuntimeError::Internal(
            "workspace reader: exec detached unexpectedly".to_owned(),
        ));
    };

    Ok(output
        .map(|chunk| match chunk.map_err(map_bollard_err)? {
            LogOutput::StdOut { message } => Ok(message),
            LogOutput::StdErr { message } => Err(RuntimeError::Internal(format!(
                "workspace reader: {}",
                String::from_utf8_lossy(&message).trim()
            ))),
            _ => Ok(bytes::Bytes::new()),
        })
        .boxed())
}

/// Adapts bollard's demultiplexed exec-output stream into an [`AsyncRead`] over
/// the process's **stdout only**.
///
/// Docker frames a non-TTY exec's output as tagged `StdOut`/`StdErr` chunks. For
/// an ACP session only stdout carries JSON-RPC; stderr is the agent's
/// diagnostics and would corrupt the protocol stream if interleaved, so it is
/// logged and dropped here. `leftover` holds bytes from a stdout frame that did
/// not fit the caller's buffer in a single `poll_read`.
struct AttachStdout {
    inner:
        Pin<Box<dyn Stream<Item = std::result::Result<LogOutput, bollard::errors::Error>> + Send>>,
    leftover: bytes::Bytes,
}

impl AsyncRead for AttachStdout {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // The job of this method: fill `buf` with the next bytes of the agent's
        // stdout. Docker hands us that output as a stream of tagged chunks, so we
        // pull chunks until we have stdout bytes to give back. Anything that does
        // not fit `buf` right now is parked in `leftover` for the next call.
        //
        // `get_mut` is safe because `AttachStdout` is `Unpin` (a boxed stream and
        // `Bytes` both are), letting us use plain field access instead of pin
        // projection.
        let this = self.get_mut();
        loop {
            // Step 1: if we parked leftover stdout bytes last time, hand those
            // back first before pulling anything new.
            if !this.leftover.is_empty() {
                let n = this.leftover.len().min(buf.remaining());
                if n == 0 {
                    // The caller's buffer has no room; return without copying so
                    // we don't busy-loop. The leftover stays for the next call.
                    return Poll::Ready(Ok(()));
                }
                let chunk = this.leftover.split_to(n);
                buf.put_slice(&chunk);
                return Poll::Ready(Ok(()));
            }
            // Step 2: no leftovers — ask Docker for the next output chunk.
            match this.inner.as_mut().poll_next(cx) {
                // A stdout chunk: this is the JSON-RPC the agent is sending us.
                // Park it in `leftover` and loop to copy it into `buf`.
                Poll::Ready(Some(Ok(LogOutput::StdOut { message }))) => {
                    if message.is_empty() {
                        continue;
                    }
                    this.leftover = message;
                }
                // A stderr chunk: the agent's own log output, NOT protocol. Send
                // it to our logs and keep looping — never mix it into the stream
                // the ACP client reads, or it would corrupt the JSON.
                //
                // Note: Docker drains stderr *inline* here (stdout and stderr
                // share one demuxed stream, and the ACP client reads stdout
                // continuously, which pumps it). The K8s backend instead drains
                // stderr in a dedicated task — intentional: there the two are
                // separate channels on a connection that must be kept alive
                // independently. See `KubeRuntime::attach_stdio`.
                Poll::Ready(Some(Ok(LogOutput::StdErr { message }))) => {
                    let text = String::from_utf8_lossy(&message);
                    let text = text.trim_end();
                    if !text.is_empty() {
                        tracing::debug!(target: "nasiko_runtime::acp", stderr = %text, "coding-agent stderr");
                    }
                }
                // Other frame kinds (`Console`/`StdIn`) never occur on a non-TTY
                // stdout attach; ignore them and keep looping.
                Poll::Ready(Some(Ok(_))) => {}
                // Docker reported a stream error — surface it as an I/O error.
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(std::io::Error::other(e))),
                // The stream ended: the agent closed stdout, which means the
                // process finished. Return with `buf` unfilled — that is EOF.
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                // Nothing available yet; the runtime will wake us when there is.
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Parses `find … -exec stat -c '%s %n'` output into entries whose paths are
/// relative to `dir`. Malformed lines are skipped rather than failing the whole
/// listing — one odd filename should not hide every other file from the user.
fn parse_workspace_listing(stdout: &str, dir: &str) -> Vec<WorkspaceEntry> {
    let prefix = format!("{dir}/");
    stdout
        .lines()
        .filter_map(|line| {
            // `stat -c '%Y %s %n'` — mtime, size, then the path (which may itself
            // contain spaces, so it must be the final, un-split field).
            let mut parts = line.splitn(3, ' ');
            let mtime: i64 = parts.next()?.parse().ok()?;
            let size: u64 = parts.next()?.parse().ok()?;
            let path = parts.next()?.strip_prefix(&prefix)?;
            Some(WorkspaceEntry {
                path: path.to_owned(),
                size,
                mtime,
            })
        })
        .take(WORKSPACE_LIST_LIMIT)
        .collect()
}

/// Make `image` available in the daemon's local cache: a no-op when already
/// present (local dev builds it via `docker build`), then a `docker load`
/// from `image_source` when one is wired, and a registry pull as the last
/// resort.
///
/// `force_pull` skips the cache check — the difference between "reuse
/// whatever's cached" and "get what the tag currently points to right now,"
/// which matters for a mutable tag like `:latest` that the daemon may have
/// cached from a now-stale earlier pull. The image source still goes first:
/// it serves the tag's current content (an embedded-registry image, e.g. a
/// freshly mirrored seed), and a registry pull of such a ref would go to the
/// wrong place.
async fn ensure_image_present(
    client: &Docker,
    image: &str,
    registry_host: Option<&str>,
    registry_credentials: Option<&DockerCredentials>,
    image_source: Option<&dyn ImageSource>,
    force_pull: bool,
) -> Result<()> {
    if !force_pull && client.inspect_image(image).await.is_ok() {
        return Ok(());
    }
    if let Some(source) = image_source
        && load_image_from_source(client, image, source).await
    {
        return Ok(());
    }
    pull_image(client, image, registry_host, registry_credentials).await
}

/// `docker load` the image from `source`. Every failure degrades to the pull
/// path — logged, never fatal — so a broken source cannot take down deploys
/// that a registry pull would have served.
async fn load_image_from_source(client: &Docker, image: &str, source: &dyn ImageSource) -> bool {
    let archive = match source.docker_archive(image).await {
        Ok(Some(archive)) => archive,
        Ok(None) => return false,
        Err(e) => {
            warn!(image, error = %e, "image source failed; falling back to registry pull");
            return false;
        }
    };

    let opts = ImportImageOptions { quiet: true };
    let mut stream = client.import_image(opts, bytes::Bytes::from(archive), None);
    while let Some(res) = stream.next().await {
        if let Err(e) = res {
            warn!(image, error = %e, "docker load failed; falling back to registry pull");
            return false;
        }
    }

    // Trust the daemon, not the load stream: only a ref that now resolves counts.
    let loaded = client.inspect_image(image).await.is_ok();
    if loaded {
        info!(image, "image loaded from image source");
    } else {
        warn!(
            image,
            "docker load completed but image still unresolved; falling back to pull"
        );
    }
    loaded
}

async fn pull_image(
    client: &Docker,
    image: &str,
    registry_host: Option<&str>,
    registry_credentials: Option<&DockerCredentials>,
) -> Result<()> {
    // Qualify with the configured registry only when the ref does not already
    // name one of its own.
    //
    // The guard used to be `!image.starts_with(host)`, which only recognised a
    // ref already qualified with THIS registry. A ref qualified with a
    // DIFFERENT one sailed past it and got a second host bolted on the front:
    // with OCI_REGISTRY_HOST=localhost:8443 and an agent image of
    // `localhost:5050/weave-dashboard-generator:v1`, the daemon was asked for
    // `localhost:8443/localhost:5050/weave-dashboard-generator:v1`. It fails
    // as a pull error, which reads as a missing image — the one thing it is
    // not, since the image pulls by hand.
    let pull_ref = match registry_host {
        Some(host) if !has_registry_host(image) => format!("{host}/{image}"),
        _ => image.to_owned(),
    };
    let opts = CreateImageOptions {
        from_image: pull_ref.as_str(),
        ..Default::default()
    };
    // Never offer the configured credential to a registry it wasn't issued for.
    let credentials = registry_credentials
        .filter(|c| credentials_match(c.serveraddress.as_deref(), &pull_ref))
        .cloned();
    let mut stream = client.create_image(Some(opts), None, credentials);
    while let Some(res) = stream.next().await {
        if let Err(e) = res {
            return Err(RuntimeError::ImageNotFound(format!(
                "pull {pull_ref} failed: {e}"
            )));
        }
    }

    // A qualified pull lands as `{host}/{image}` in the daemon, but the
    // container is created with the bare `image` ref — without a retag the
    // create that follows would fail with "no such image".
    if pull_ref != image {
        tag_as_bare_ref(client, &pull_ref, image).await?;
    }
    Ok(())
}

/// Tag `pull_ref` so it also resolves as the bare `image` ref.
async fn tag_as_bare_ref(client: &Docker, pull_ref: &str, image: &str) -> Result<()> {
    let (repo, tag) = split_repo_tag(image);
    client
        .tag_image(
            pull_ref,
            Some(bollard::image::TagImageOptions { repo, tag }),
        )
        .await
        .map_err(|e| RuntimeError::ImageNotFound(format!("tag {pull_ref} as {image} failed: {e}")))
}

/// Whether an image reference already names a registry.
///
/// Docker's own rule, and the only one that works: the first path segment is a
/// registry host when it contains a `.` or a `:`, or is exactly `localhost`.
/// Everything else is a Docker Hub namespace — `nasiko/echo-agent:v1` — which
/// is precisely what a configured `registry_host` exists to qualify.
///
/// `seed.rs::extract_name` already carries this knowledge, in a comment about
/// registry hosts commonly having their own port. It was true there and absent
/// here, and the gap cost a working deployment.
fn has_registry_host(image: &str) -> bool {
    match image.split_once('/') {
        Some((first, _)) => first == "localhost" || first.contains('.') || first.contains(':'),
        None => false,
    }
}

const DOCKER_HUB_HOST: &str = "docker.io";

/// The registry host an image ref pulls from, with Docker Hub's aliases folded
/// into one name.
fn image_registry_host(image: &str) -> &str {
    let host = match image.split_once('/') {
        Some((first, _)) if has_registry_host(image) => first,
        _ => DOCKER_HUB_HOST,
    };
    normalise_docker_hub(host)
}

fn normalise_docker_hub(host: &str) -> &str {
    match host {
        "" | "docker.io" | "index.docker.io" | "registry-1.docker.io" => DOCKER_HUB_HOST,
        other => other,
    }
}

/// Whether a credential issued for `credential_host` (`None` = Docker Hub)
/// may be sent when pulling `image`.
fn credentials_match(credential_host: Option<&str>, image: &str) -> bool {
    normalise_docker_hub(credential_host.unwrap_or(DOCKER_HUB_HOST).trim())
        == image_registry_host(image)
}

/// Build logins in the shape `build_image` sends as `X-Registry-Config`: keyed
/// by registry host, the key the daemon matches a `FROM` reference against.
/// `None` for no logins, so a plain build sends no header at all.
fn build_credentials(pull_auth: &[RegistryAuth]) -> Option<HashMap<String, DockerCredentials>> {
    if pull_auth.is_empty() {
        return None;
    }
    Some(
        pull_auth
            .iter()
            .map(|auth| {
                (
                    auth.host.clone(),
                    DockerCredentials {
                        username: Some(auth.username.clone()),
                        password: Some(auth.password.clone()),
                        serveraddress: Some(auth.host.clone()),
                        ..Default::default()
                    },
                )
            })
            .collect(),
    )
}

/// Split `repo:tag` on the tag separator; a `:` inside the last path segment
/// only (a colon before a `/` is a registry port, not a tag).
fn split_repo_tag(image: &str) -> (&str, &str) {
    match image.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => (repo, tag),
        _ => (image, "latest"),
    }
}

/// Inspect a container and build a `DeploymentStatus`. Returns `Unknown` status
/// if the container does not exist (not an error).
///
/// When `network` is `Some`, the endpoint is the container's IP on that network
/// plus the lowest exposed port — so in-Docker callers can reach the agent directly.
/// Falls back to `localhost:host_port` when `network` is `None` or the container
/// is not connected to the named network.
async fn inspect_to_status(
    client: &Docker,
    container_id: &ContainerId,
    network: Option<&str>,
    timeout: Duration,
) -> Result<DeploymentStatus> {
    let name = DockerRuntime::container_name(container_id);

    let info = match tokio::time::timeout(
        timeout,
        client.inspect_container(&name, None::<InspectContainerOptions>),
    )
    .await
    {
        Err(_) => return Err(RuntimeError::Timeout("inspect_container".to_owned())),
        Ok(Err(ref e)) if is_not_found(e) => {
            return Ok(DeploymentStatus {
                container_id: container_id.clone(),
                state: RuntimeState::Unknown,
                replicas_live: 0,
                endpoint: None,
                message: None,
                restart_count: 0,
            });
        }
        Ok(Err(e)) => return Err(map_bollard_err(e)),
        Ok(Ok(info)) => info,
    };

    let container_state = info.state.as_ref();
    let status_enum = container_state.and_then(|s| s.status);
    let exit_code = container_state.and_then(|s| s.exit_code);
    let error_msg = container_state
        .and_then(|s| s.error.clone())
        .filter(|s| !s.is_empty());

    let state = map_container_state(status_enum, exit_code);
    let replicas_live = if state == RuntimeState::Running { 1 } else { 0 };

    let endpoint = if state == RuntimeState::Running {
        extract_endpoint(&info.network_settings, network)
    } else {
        None
    };

    Ok(DeploymentStatus {
        container_id: container_id.clone(),
        state,
        replicas_live,
        endpoint,
        message: error_msg,
        restart_count: 0,
    })
}

// ── ContainerRuntime impl ──────────────────────────────────────────────────────────

#[async_trait]
impl ContainerRuntime for DockerRuntime {
    #[instrument(skip(self, spec), fields(container_id = %spec.container_id))]
    async fn deploy(&self, spec: &DeploymentSpec) -> Result<DeploymentStatus> {
        spec.validate()?;

        let name = DockerRuntime::container_name(&spec.container_id);
        let timeout = self.config.operation_timeout;
        // Only the MCP-server-upload build path sets `network_override` — every
        // existing agent deploy falls through to the runtime's default network.
        let network = spec
            .network_override
            .as_deref()
            .or(self.config.network.as_deref());
        let registry_credentials = self.registry_credentials();

        match tokio::time::timeout(
            timeout,
            self.client
                .inspect_container(&name, None::<InspectContainerOptions>),
        )
        .await
        {
            Err(_) => return Err(RuntimeError::Timeout("inspect_container".to_owned())),
            Ok(Err(ref e)) if is_not_found(e) => {
                // Container does not exist: create and start it
                create_and_start(
                    &self.client,
                    spec,
                    &self.config.bind_host,
                    self.config.network.as_deref(),
                    timeout,
                    self.config.registry_host.as_deref(),
                    registry_credentials.as_ref(),
                    self.image_source.as_deref(),
                    &self.config.agent_memory_volume,
                    &self.config.agent_memory_init_image,
                )
                .await?;
            }
            Ok(Err(e)) => return Err(map_bollard_err(e)),
            Ok(Ok(existing)) => {
                let existing_image = existing
                    .config
                    .as_ref()
                    .and_then(|c| c.image.as_deref())
                    .unwrap_or("");
                // Docker containers can't have their env vars updated in-place — the only
                // way to apply changed env/secrets is to recreate the container. Without
                // this check, redeploying with the same image tag but rotated secrets was
                // a silent no-op (RUN-10a). K8s handles this correctly via its Secret +
                // Deployment reconcile; this mirrors that behavior for Docker.
                // A missing/unparseable label (pre-fix container) is treated as "changed"
                // — recreating once is safe; silently keeping stale env is not.
                let env_changed = stored_env_vars(existing.config.as_ref())
                    .is_none_or(|stored| stored != spec.env_vars);
                let process_changed = overrides_changed(existing.config.as_ref(), &spec.overrides);

                if existing_image == spec.image && !env_changed && !process_changed {
                    // Same image, same env: ensure the container is running (idempotent).
                    // `spec.force_pull` is NOT consulted here — this branch never touches
                    // the image cache at all. A caller that wants a fresh pull of a mutable
                    // tag (e.g. `:latest`) must destroy the container first (as the admin
                    // restart-with-refresh path does), landing in the "not found" branch
                    // above instead, where `ensure_image_present` actually runs.
                    let current_status = existing.state.as_ref().and_then(|s| s.status);

                    if current_status != Some(ContainerStateStatusEnum::RUNNING) {
                        tokio::time::timeout(
                            timeout,
                            self.client
                                .start_container(&name, None::<StartContainerOptions<String>>),
                        )
                        .await
                        .map_err(|_| RuntimeError::Timeout("start_container".to_owned()))?
                        .or_else(|e| {
                            if is_not_modified(&e) {
                                Ok(())
                            } else {
                                Err(map_bollard_err(e))
                            }
                        })?;
                    }
                } else {
                    // Different image, changed env/secrets, or a changed command or runtime:
                    // stop → remove → recreate.
                    // Same container name is reused, so nothing else in the system (which
                    // addresses the agent by ContainerId → container name) needs to know
                    // the container was recreated rather than left running.
                    tokio::time::timeout(
                        timeout,
                        self.client
                            .stop_container(&name, None::<StopContainerOptions>),
                    )
                    .await
                    .map_err(|_| RuntimeError::Timeout("stop_container".to_owned()))?
                    .or_else(|e| {
                        if is_not_modified(&e) {
                            Ok(())
                        } else {
                            Err(map_bollard_err(e))
                        }
                    })?;

                    tokio::time::timeout(
                        timeout,
                        self.client.remove_container(
                            &name,
                            Some(RemoveContainerOptions {
                                force: true,
                                ..Default::default()
                            }),
                        ),
                    )
                    .await
                    .map_err(|_| RuntimeError::Timeout("remove_container".to_owned()))?
                    .map_err(map_bollard_err)?;

                    create_and_start(
                        &self.client,
                        spec,
                        &self.config.bind_host,
                        self.config.network.as_deref(),
                        timeout,
                        self.config.registry_host.as_deref(),
                        registry_credentials.as_ref(),
                        self.image_source.as_deref(),
                        &self.config.agent_memory_volume,
                        &self.config.agent_memory_init_image,
                    )
                    .await?;
                }
            }
        }

        inspect_to_status(&self.client, &spec.container_id, network, timeout).await
    }

    #[instrument(skip(self))]
    async fn destroy(&self, container_id: &ContainerId) -> Result<()> {
        container_id.validate()?;
        let name = DockerRuntime::container_name(container_id);
        let timeout = self.config.operation_timeout;

        match tokio::time::timeout(
            timeout,
            self.client
                .inspect_container(&name, None::<InspectContainerOptions>),
        )
        .await
        {
            Err(_) => return Err(RuntimeError::Timeout("inspect_container".to_owned())),
            Ok(Err(ref e)) if is_not_found(e) => return Ok(()), // idempotent
            Ok(Err(e)) => return Err(map_bollard_err(e)),
            Ok(Ok(_)) => {}
        }

        // Stop first (ignore 304 = already stopped)
        tokio::time::timeout(
            timeout,
            self.client
                .stop_container(&name, None::<StopContainerOptions>),
        )
        .await
        .map_err(|_| RuntimeError::Timeout("stop_container".to_owned()))?
        .or_else(|e| {
            if is_not_modified(&e) {
                Ok(())
            } else {
                Err(map_bollard_err(e))
            }
        })?;

        tokio::time::timeout(
            timeout,
            self.client.remove_container(
                &name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            ),
        )
        .await
        .map_err(|_| RuntimeError::Timeout("remove_container".to_owned()))?
        .map_err(map_bollard_err)?;

        Ok(())
    }

    /// Set the replica count.
    ///
    /// Docker has no native multi-replica concept. `replicas > 1` is logged as a
    /// warning and treated as 1. `replicas == 0` stops the container.
    #[instrument(skip(self))]
    async fn scale(&self, container_id: &ContainerId, replicas: u32) -> Result<()> {
        container_id.validate()?;
        let name = DockerRuntime::container_name(container_id);
        let timeout = self.config.operation_timeout;

        // Verify the container exists
        match tokio::time::timeout(
            timeout,
            self.client
                .inspect_container(&name, None::<InspectContainerOptions>),
        )
        .await
        {
            Err(_) => return Err(RuntimeError::Timeout("inspect_container".to_owned())),
            Ok(Err(ref e)) if is_not_found(e) => {
                return Err(RuntimeError::ContainerNotFound(container_id.clone()));
            }
            Ok(Err(e)) => return Err(map_bollard_err(e)),
            Ok(Ok(_)) => {}
        }

        if replicas == 0 {
            tokio::time::timeout(
                timeout,
                self.client
                    .stop_container(&name, None::<StopContainerOptions>),
            )
            .await
            .map_err(|_| RuntimeError::Timeout("stop_container".to_owned()))?
            .or_else(|e| {
                if is_not_modified(&e) {
                    Ok(())
                } else {
                    Err(map_bollard_err(e))
                }
            })?;
        } else {
            if replicas > 1 {
                // Docker supports only a single container per name. Scaling to N > 1
                // requires an orchestrator (e.g. Docker Swarm or Kubernetes).
                // We clamp to 1 and emit a warning so the caller is aware.
                warn!(
                    container_id = %container_id,
                    requested_replicas = replicas,
                    "Docker backend does not support replicas > 1; clamping to 1"
                );
            }
            tokio::time::timeout(
                timeout,
                self.client
                    .start_container(&name, None::<StartContainerOptions<String>>),
            )
            .await
            .map_err(|_| RuntimeError::Timeout("start_container".to_owned()))?
            .or_else(|e| {
                if is_not_modified(&e) {
                    Ok(())
                } else {
                    Err(map_bollard_err(e))
                }
            })?;
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn restart(&self, container_id: &ContainerId) -> Result<()> {
        container_id.validate()?;
        let name = DockerRuntime::container_name(container_id);
        let timeout = self.config.operation_timeout;

        tokio::time::timeout(
            timeout,
            self.client
                .restart_container(&name, None::<RestartContainerOptions>),
        )
        .await
        .map_err(|_| RuntimeError::Timeout("restart_container".to_owned()))?
        .map_err(|e| {
            if is_not_found(&e) {
                RuntimeError::ContainerNotFound(container_id.clone())
            } else {
                map_bollard_err(e)
            }
        })?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn status(&self, container_id: &ContainerId) -> Result<DeploymentStatus> {
        container_id.validate()?;
        inspect_to_status(
            &self.client,
            container_id,
            self.config.network.as_deref(),
            self.config.operation_timeout,
        )
        .await
    }

    #[instrument(skip(self))]
    async fn list(&self) -> Result<Vec<DeploymentStatus>> {
        let timeout = self.config.operation_timeout;
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        // Anchor with ^/ to avoid substring matches (e.g. old-nasiko-agent-foo)
        filters.insert("name".to_owned(), vec!["^/nasiko-agent-".to_owned()]);

        let options = ListContainersOptions::<String> {
            all: true,
            filters,
            ..Default::default()
        };

        let containers = tokio::time::timeout(timeout, self.client.list_containers(Some(options)))
            .await
            .map_err(|_| RuntimeError::Timeout("list_containers".to_owned()))?
            .map_err(map_bollard_err)?;

        let mut statuses = Vec::with_capacity(containers.len());

        for container in containers {
            let name = container
                .names
                .as_deref()
                .and_then(|names| names.first())
                .map(String::as_str)
                .unwrap_or("");

            let Some(container_id) = DockerRuntime::container_id_from_name(name) else {
                continue;
            };

            let state = map_summary_state(container.state.as_deref());
            let replicas_live = if state == RuntimeState::Running { 1 } else { 0 };

            statuses.push(DeploymentStatus {
                container_id,
                state,
                replicas_live,
                endpoint: None, // List does not provide port bindings; use endpoint() or status()
                message: None,
                restart_count: 0,
            });
        }

        Ok(statuses)
    }

    /// One entry per running `nasiko-agent-*` container, with the Docker
    /// container ID as `instance_key` and the true `State.StartedAt`.
    ///
    /// Error policy: any transport-level failure (list, non-404 inspect) fails
    /// the whole call — a partial list would make the container-hours meter
    /// mass-close billing sessions for instances that are still alive. Only a
    /// container that disappeared between list and inspect (404) is skipped.
    #[instrument(skip(self))]
    async fn list_instances(&self) -> Result<Vec<InstanceInfo>> {
        let timeout = self.config.operation_timeout;
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        // Anchor with ^/ to avoid substring matches (e.g. old-nasiko-agent-foo)
        filters.insert("name".to_owned(), vec!["^/nasiko-agent-".to_owned()]);

        let options = ListContainersOptions::<String> {
            all: false, // running containers only — stopped instances are not billable
            filters,
            ..Default::default()
        };

        let containers = tokio::time::timeout(timeout, self.client.list_containers(Some(options)))
            .await
            .map_err(|_| RuntimeError::Timeout("list_containers".to_owned()))?
            .map_err(map_bollard_err)?;

        let mut instances = Vec::with_capacity(containers.len());

        for container in containers {
            let Some(docker_id) = container.id.as_deref() else {
                continue;
            };

            let name = container
                .names
                .as_deref()
                .and_then(|names| names.first())
                .map(String::as_str)
                .unwrap_or("");

            let Some(container_id) = DockerRuntime::container_id_from_name(name) else {
                continue;
            };

            // Inspect for the true StartedAt and authoritative state. A container
            // that stopped between list and inspect is skipped, not an error.
            let info = match tokio::time::timeout(
                timeout,
                self.client
                    .inspect_container(docker_id, None::<InspectContainerOptions>),
            )
            .await
            {
                Err(_) => return Err(RuntimeError::Timeout("inspect_container".to_owned())),
                Ok(Err(ref e)) if is_not_found(e) => continue,
                Ok(Err(e)) => return Err(map_bollard_err(e)),
                Ok(Ok(info)) => info,
            };

            let container_state = info.state.as_ref();
            let state = map_container_state(
                container_state.and_then(|s| s.status),
                container_state.and_then(|s| s.exit_code),
            );
            let started_at =
                parse_docker_started_at(container_state.and_then(|s| s.started_at.as_deref()));

            instances.push(InstanceInfo {
                container_id,
                // Docker container ID (64-hex), NOT the name: names are reused across
                // recreate cycles, and `docker restart` keeps the ID but resets
                // StartedAt — the (instance_key, started_at) identity the meter keys on.
                instance_key: docker_id.to_owned(),
                started_at,
                ready: state == RuntimeState::Running,
            });
        }

        Ok(instances)
    }

    #[instrument(skip(self))]
    async fn endpoint(&self, container_id: &ContainerId) -> Result<String> {
        container_id.validate()?;
        let name = DockerRuntime::container_name(container_id);
        let timeout = self.config.operation_timeout;

        let info = tokio::time::timeout(
            timeout,
            self.client
                .inspect_container(&name, None::<InspectContainerOptions>),
        )
        .await
        .map_err(|_| RuntimeError::Timeout("inspect_container".to_owned()))?
        .map_err(|e| {
            if is_not_found(&e) {
                RuntimeError::ContainerNotFound(container_id.clone())
            } else {
                map_bollard_err(e)
            }
        })?;

        extract_endpoint(&info.network_settings, self.config.network.as_deref()).ok_or_else(|| {
            RuntimeError::Internal(format!("container {name} has no reachable endpoint"))
        })
    }

    #[instrument(skip(self, attach), fields(session_id = %attach.session_id))]
    async fn attach_stdio(
        &self,
        container_id: &ContainerId,
        attach: SessionAttach,
    ) -> Result<StdioHandle> {
        // Reject a bad container id or session request before touching Docker.
        container_id.validate()?;
        attach.validate()?;

        let name = DockerRuntime::container_name(container_id);

        // The agent works out of its writable mount root. That folder is already
        // scoped on the shared volume (to `<owner_id>/<container_id>`) by the
        // mount set up at deploy time, so from inside the container it is simply
        // `<mount>`. How on-disk state is partitioned per session is internal to
        // the ACP agent, so we do not carve a per-session subdirectory here.
        let workdir = DeploymentSpec::DEFAULT_WRITABLE_PATH.to_owned();

        // Build the command Docker will run. We want to: ensure the workspace
        // dir exists, move into it, then launch the agent — all in one go, so we
        // avoid a second round-trip to Docker. A tiny shell script does the
        // mkdir+cd+launch; the folder path and the agent's command are passed as
        // *arguments* to that script (`$1`, then the rest), never pasted into the
        // script text, so they can never be run as code.
        let mut argv = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "d=\"$1\"; shift; mkdir -p \"$d\" && cd \"$d\" && exec \"$@\"".to_owned(),
            "nasiko-acp".to_owned(),
            workdir,
        ];
        argv.extend(attach.command.iter().cloned());

        // Per-session environment variables (e.g. the session credential) as the
        // `KEY=VALUE` strings Docker expects.
        let env: Vec<String> = attach.env.iter().map(|(k, v)| format!("{k}={v}")).collect();

        // Create the exec: run our command as a NEW process inside the already
        // running container (one process per session). We attach stdin+stdout so
        // we can talk to it, and `tty: false` keeps the pipe raw — a fake
        // terminal would mangle the line-by-line JSON-RPC.
        let exec = self
            .client
            .create_exec(
                &name,
                CreateExecOptions {
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    tty: Some(false),
                    cmd: Some(argv),
                    env: (!env.is_empty()).then_some(env),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                // A missing container is a specific, expected error (the caller
                // should deploy first); anything else is a generic Docker error.
                if is_not_found(&e) {
                    RuntimeError::ContainerNotFound(container_id.clone())
                } else {
                    map_bollard_err(e)
                }
            })?;

        // Start the exec and grab the live pipes. `input` is the agent's stdin
        // (we write to it); `output` is its combined stdout/stderr stream (we
        // wrap it so only stdout reaches the caller — see `AttachStdout`).
        let StartExecResults::Attached { input, output } = self
            .client
            .start_exec(&exec.id, None)
            .await
            .map_err(map_bollard_err)?
        else {
            // We asked to attach, so Docker should always give us an attached
            // stream; a detached result means something is wrong.
            return Err(RuntimeError::Internal(
                "coding-agent exec detached unexpectedly".to_owned(),
            ));
        };

        // Hand back the two-way pipe. The caller (the ACP client) writes
        // JSON-RPC to `stdin` and reads the agent's replies from `stdout`.
        Ok(StdioHandle {
            stdin: input,
            stdout: Box::pin(AttachStdout {
                inner: output,
                leftover: bytes::Bytes::new(),
            }),
        })
    }

    #[instrument(skip(self))]
    async fn logs(&self, container_id: &ContainerId, tail: u32) -> Result<Vec<String>> {
        container_id.validate()?;
        let tail = tail.min(10_000);
        let name = DockerRuntime::container_name(container_id);
        let timeout = self.config.operation_timeout;

        let options = LogsOptions::<String> {
            stdout: true,
            stderr: true,
            tail: tail.to_string(),
            ..Default::default()
        };

        let stream_fut = async {
            let mut stream = self.client.logs(&name, Some(options));
            let mut lines = Vec::new();

            while let Some(chunk) = stream.next().await {
                let output = chunk.map_err(|e| {
                    if is_not_found(&e) {
                        RuntimeError::ContainerNotFound(container_id.clone())
                    } else {
                        map_bollard_err(e)
                    }
                })?;
                for line in output.to_string().lines() {
                    lines.push(line.to_owned());
                }
            }

            Ok::<Vec<String>, RuntimeError>(lines)
        };

        tokio::time::timeout(timeout, stream_fut)
            .await
            .map_err(|_| RuntimeError::Timeout("logs stream".to_owned()))?
    }

    #[instrument(skip(self))]
    async fn list_workspace(&self, workspace: &WorkspaceRef) -> Result<Vec<WorkspaceEntry>> {
        workspace.container_id.validate()?;
        self.ensure_workspace_reader().await?;

        let dir = format!("{WORKSPACE_READER_MOUNT}/{}", workspace.subpath());
        // An agent that has never written anything (or was never `--writable`)
        // has no subdirectory at all — an empty listing, not an error.
        let stdout = exec_capture(
            &self.client,
            self.config.operation_timeout,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                crate::types::WORKSPACE_LIST_SCRIPT.to_owned(),
                "_".to_owned(),
                dir.clone(),
            ],
        )
        .await?;

        Ok(parse_workspace_listing(&stdout, &dir))
    }

    #[instrument(skip(self))]
    async fn read_workspace_file(
        &self,
        workspace: &WorkspaceRef,
        rel_path: &str,
    ) -> Result<WorkspaceFile> {
        workspace.container_id.validate()?;
        // Defence in depth: the server validates before calling, but this is
        // the last point before an untrusted string reaches a filesystem path.
        crate::types::validate_workspace_relative_path(rel_path)
            .map_err(RuntimeError::InvalidSpec)?;
        self.ensure_workspace_reader().await?;

        // The scope dir is the fence; the script joins `rel_path` onto it,
        // resolves symlinks, and refuses anything that lands outside it. Both
        // the stat and the cat re-apply the check, so a symlink swapped in
        // between them still cannot escape (see `WORKSPACE_STAT_SCRIPT`).
        let scope = format!("{WORKSPACE_READER_MOUNT}/{}", workspace.subpath());

        // Stat first: it proves the file exists and is a regular file (not a
        // directory or device), and yields the length before any bytes are
        // committed to the response — so a missing file is a clean error rather
        // than an empty download.
        let size = exec_capture(
            &self.client,
            self.config.operation_timeout,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                crate::types::WORKSPACE_STAT_SCRIPT.to_owned(),
                "_".to_owned(),
                scope.clone(),
                rel_path.to_owned(),
            ],
        )
        .await
        .map_err(|_| RuntimeError::Internal(format!("no such file in workspace: {rel_path}")))?
        .trim()
        .parse::<u64>()
        .map_err(|e| RuntimeError::Internal(format!("workspace stat: {e}")))?;

        let stream = exec_stream(
            &self.client,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                crate::types::WORKSPACE_CAT_SCRIPT.to_owned(),
                "_".to_owned(),
                scope,
                rel_path.to_owned(),
            ],
        )
        .await?;
        Ok(WorkspaceFile { size, stream })
    }

    #[instrument(skip(self, tar_context), fields(image_tag))]
    async fn build(&self, tar_context: &[u8], image_tag: &str) -> Result<BuildReport> {
        self.build_with_pull_auth(tar_context, image_tag, &[]).await
    }

    /// The logins travel in the build request itself (`X-Registry-Config`),
    /// which the daemon uses for this build's base-image pulls only — nothing is
    /// written to the host's Docker config.
    async fn build_with_pull_auth(
        &self,
        tar_context: &[u8],
        image_tag: &str,
        pull_auth: &[RegistryAuth],
    ) -> Result<BuildReport> {
        validate_build_inputs(tar_context, image_tag)?;

        let options = BuildImageOptions {
            t: image_tag.to_owned(),
            rm: true,      // remove intermediate containers on success
            forcerm: true, // remove intermediate containers even on failure
            ..Default::default()
        };

        let body = tar_context.to_vec().into();
        let credentials = build_credentials(pull_auth);

        let build_fut = async {
            // Accumulate the daemon's step output so the control plane can show the
            // user what the build did (success) or where it stopped (failure); every
            // line is still traced for operators.
            let mut logs = String::new();
            let mut stream = self.client.build_image(options, credentials, Some(body));
            while let Some(msg) = stream.next().await {
                match msg {
                    Ok(info) => {
                        if let Some(err) = info.error {
                            let detail = info
                                .error_detail
                                .and_then(|d| d.message)
                                .unwrap_or_default();
                            let reason = if detail.is_empty() {
                                err
                            } else {
                                format!("{err}: {detail}")
                            };
                            // Classify on the error text only, never on the step output below it:
                            // a step that prints "not found" must not relabel an unrelated failure
                            // as ImageNotFound (the reported summary is wrong, the log is fine).
                            let not_found = reason.contains("pull access denied")
                                || reason.contains("not found")
                                || reason.contains("does not exist");
                            // Carry the steps that ran before the failure alongside the reason, so
                            // the error message is the whole build log (steps + reason), not just
                            // the final line.
                            let full = if logs.trim().is_empty() {
                                reason
                            } else {
                                format!("{}\n{reason}", logs.trim_end())
                            };
                            return if not_found {
                                Err(RuntimeError::ImageNotFound(full))
                            } else {
                                Err(RuntimeError::Internal(full))
                            };
                        }
                        if let Some(line) = info.stream {
                            let line = line.trim_end();
                            tracing::debug!(target: "agent_runtime::build", "{line}");
                            logs.push_str(line);
                            logs.push('\n');
                        }
                    }
                    // A mid-stream daemon failure (e.g. "COPY failed: …") arrives as a
                    // stream Error, *not* in `info.error`. Carry the steps that already ran,
                    // the same as the `info.error` path, or the user sees only the final
                    // line with no build context (the whole point of capturing logs).
                    Err(e) => return Err(prepend_build_steps(&logs, map_bollard_err(e))),
                }
            }
            Ok(BuildReport {
                image_tag: image_tag.to_owned(),
                logs,
            })
        };

        tokio::time::timeout(self.config.build_timeout, build_fut)
            .await
            .map_err(|_| RuntimeError::Timeout("image build".to_owned()))?
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    fn spec(harden: bool) -> DeploymentSpec {
        DeploymentSpec {
            container_id: ContainerId::new("test-hardening"),
            name: "test-hardening".to_owned(),
            image: "alpine:latest".to_owned(),
            min_replicas: 1,
            max_replicas: 1,
            replica_target: None,
            env_vars: HashMap::new(),
            ports: vec![8080],
            resources: None,
            image_pull_secret_name: None,
            image_pull_credential_seed: None,
            harden,
            network_override: None,
            workload_kind: Default::default(),
            writable: false,
            writable_path: None,
            owner_id: uuid::Uuid::nil(),
            force_pull: false,
            parkable: false,
            overrides: Default::default(),
        }
    }

    #[test]
    fn harden_true_sets_all_hardening_fields() {
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(true), bindings, "nasiko-agent-memory");
        assert_eq!(hc.readonly_rootfs, Some(true));
        assert_eq!(
            hc.tmpfs,
            Some(HashMap::from([("/tmp".to_owned(), "size=64m".to_owned())]))
        );
        assert_eq!(hc.cap_drop, Some(vec!["ALL".to_owned()]));
        assert_eq!(
            hc.security_opt,
            Some(vec!["no-new-privileges:true".to_owned()])
        );
    }

    #[test]
    fn harden_false_leaves_hardening_fields_unset() {
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(false), bindings, "nasiko-agent-memory");
        assert_eq!(hc.readonly_rootfs, None);
        assert_eq!(hc.tmpfs, None);
        assert_eq!(hc.cap_drop, None);
        assert_eq!(hc.security_opt, None);
    }

    #[test]
    fn runtime_class_selects_the_container_runtime_and_defaults_to_none() {
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(false), bindings.clone(), "nasiko-agent-memory");
        assert_eq!(hc.runtime, None);
        let mut gvisor = spec(true);
        gvisor.overrides.runtime_class = Some("runsc".to_owned());
        let hc = build_host_config(&gvisor, bindings, "nasiko-agent-memory");
        assert_eq!(hc.runtime.as_deref(), Some("runsc"));
    }

    #[test]
    fn a_command_replaces_the_entrypoint_and_drops_the_images_cmd() {
        assert_eq!(process_argv(&[]), (None, None));
        let command = vec!["/usr/bin/tini".to_owned(), "--".to_owned()];
        assert_eq!(
            process_argv(&command),
            (Some(command.clone()), Some(Vec::new()))
        );
    }

    fn labelled(overrides: Option<&crate::WorkloadOverrides>) -> bollard::models::ContainerConfig {
        let labels = overrides.map(|o| {
            HashMap::from([(
                OVERRIDES_LABEL.to_owned(),
                serde_json::to_string(o).unwrap(),
            )])
        });
        bollard::models::ContainerConfig {
            labels,
            ..Default::default()
        }
    }

    #[test]
    fn a_changed_command_or_runtime_recreates_the_container() {
        let defaults = crate::WorkloadOverrides::default();
        let supervisor = crate::WorkloadOverrides {
            command: vec!["harness-supervisor".to_owned()],
            ..crate::WorkloadOverrides::default()
        };
        let gvisor = crate::WorkloadOverrides {
            runtime_class: Some("runsc".to_owned()),
            ..crate::WorkloadOverrides::default()
        };
        // An unlabelled container was created with the defaults.
        assert!(!overrides_changed(Some(&labelled(None)), &defaults));
        assert!(overrides_changed(Some(&labelled(None)), &supervisor));
        assert!(!overrides_changed(
            Some(&labelled(Some(&supervisor))),
            &supervisor
        ));
        assert!(overrides_changed(
            Some(&labelled(Some(&supervisor))),
            &gvisor
        ));
        // Scratch and shutdown are not Docker's to apply, so they never recreate.
        let scratch = crate::WorkloadOverrides {
            scratch_bytes: Some(1 << 30),
            shutdown: crate::Shutdown::Prompt,
            ..crate::WorkloadOverrides::default()
        };
        assert!(!overrides_changed(Some(&labelled(None)), &scratch));
    }
}

#[cfg(test)]
mod writable_tests {
    use super::*;

    const TEST_OWNER: uuid::Uuid = uuid::Uuid::from_u128(0x42);

    fn spec(writable: bool) -> DeploymentSpec {
        DeploymentSpec {
            container_id: ContainerId::new("test-agent-42"),
            name: "test-agent".to_owned(),
            image: "alpine:latest".to_owned(),
            min_replicas: 1,
            max_replicas: 1,
            replica_target: None,
            env_vars: HashMap::new(),
            ports: vec![8080],
            resources: None,
            image_pull_secret_name: None,
            image_pull_credential_seed: None,
            harden: false,
            network_override: None,
            workload_kind: Default::default(),
            writable,
            writable_path: None,
            owner_id: TEST_OWNER,
            force_pull: false,
            parkable: false,
            overrides: Default::default(),
        }
    }

    #[test]
    fn writable_mounts_shared_volume_at_workspace_with_owner_scoped_subpath() {
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(true), bindings, "nasiko-agent-memory");
        let mounts = hc.mounts.expect("writable spec must set a mount");
        assert_eq!(mounts.len(), 1);
        let m = &mounts[0];
        assert_eq!(m.target.as_deref(), Some("/workspace"));
        assert_eq!(m.source.as_deref(), Some("nasiko-agent-memory"));
        assert_eq!(m.typ, Some(MountTypeEnum::VOLUME));
        let vol_opts = m
            .volume_options
            .as_ref()
            .expect("volume_options must be set");
        assert_eq!(
            vol_opts.subpath.as_deref(),
            Some(format!("{TEST_OWNER}/test-agent-42").as_str())
        );
        assert_eq!(
            vol_opts.no_copy,
            Some(true),
            "no_copy must be set so Docker copy-up does not overwrite 65534:65534 ownership"
        );
    }

    #[test]
    fn writable_forces_workspace_to_be_the_only_writable_location() {
        // The whole point of `--writable`: on Docker an agent that wrote an
        // absolute path outside its mount used to hit the ephemeral container
        // layer and lose the data on the next restart, while the same agent on
        // Kubernetes was stopped by `readOnlyRootFilesystem`. This fixture is
        // `harden: false`, so it pins that `writable` alone is enough.
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(true), bindings, "nasiko-agent-memory");

        assert_eq!(hc.readonly_rootfs, Some(true));
        // `/tmp` tmpfs comes along so read-only root doesn't break agents that
        // write to `/tmp` at runtime.
        assert_eq!(
            hc.tmpfs,
            Some(HashMap::from([("/tmp".to_owned(), "size=64m".to_owned())]))
        );
        // Capability/privilege hardening is full-`--harden` only, not `--writable`:
        // `--writable` confines *writes* (read-only root), it does not drop caps.
        assert_eq!(hc.cap_drop, None);
        assert_eq!(hc.security_opt, None);
        // The mount still has to survive the hardening branch, or the agent
        // has a read-only root and nowhere to write at all.
        assert!(hc.mounts.is_some());
    }

    #[test]
    fn agent_memory_init_chowns_only_on_owner_mismatch() {
        let cmd = agent_memory_init_cmd("owner-1/agent-1");
        let script = &cmd[2];
        // Guarded, not unconditional: the recursive walk is O(files) and would
        // otherwise be paid on every deploy. This is Docker's stand-in for
        // Kubernetes' `fsGroupChangePolicy: OnRootMismatch`.
        assert!(script.contains("stat -c %u"), "{script}");
        assert!(script.contains("chown -R 65534:65534"), "{script}");
        // The path is a positional parameter, so a subdirectory name can never
        // be executed as shell.
        assert!(!script.contains("owner-1"), "{script}");
        assert_eq!(cmd.last().unwrap(), "/data/owner-1/agent-1");
    }

    #[test]
    fn writable_keeps_the_image_user_only_full_harden_forces_65534() {
        // `--writable` alone keeps the image's own user (typically root): read-only
        // root already confines writes to the mount, and running as root lets the
        // agent write the volume subdir without depending on a deploy-time chown.
        // Only full `--harden` pins the non-root uid (matching KubeRuntime).
        assert_eq!(run_as_user(&spec(true)), None);
        let mut hardened = spec(true);
        hardened.harden = true;
        assert_eq!(run_as_user(&hardened).as_deref(), Some("65534:65534"));
    }

    #[test]
    fn not_writable_and_not_hardened_stays_unhardened() {
        // Only `--writable` agents change; an ordinary deploy is untouched.
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(false), bindings, "nasiko-agent-memory");
        assert_eq!(hc.readonly_rootfs, None);
        assert_eq!(hc.cap_drop, None);
        assert_eq!(hc.security_opt, None);
        assert_eq!(hc.tmpfs, None);
    }

    #[test]
    fn not_writable_sets_no_mounts() {
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&spec(false), bindings, "nasiko-agent-memory");
        assert_eq!(hc.mounts, None);
    }

    #[test]
    fn writable_and_harden_compose_without_losing_either() {
        let mut s = spec(true);
        s.harden = true;
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&s, bindings, "nasiko-agent-memory");
        assert_eq!(hc.readonly_rootfs, Some(true));
        assert!(hc.mounts.is_some());
    }

    #[test]
    fn writable_path_overrides_mount_target_but_not_volume_layout() {
        let mut s = spec(true);
        s.writable_path = Some("/app/data".to_owned());
        let (bindings, _) = build_port_config(&[8080], "127.0.0.1");
        let hc = build_host_config(&s, bindings, "nasiko-agent-memory");
        let mounts = hc.mounts.expect("writable spec must set a mount");
        assert_eq!(mounts[0].target.as_deref(), Some("/app/data"));
        // Container-side target only: the volume-side subpath is untouched,
        // so changing --writable-path never moves or orphans data.
        assert_eq!(
            mounts[0]
                .volume_options
                .as_ref()
                .expect("volume_options")
                .subpath
                .as_deref(),
            Some(format!("{TEST_OWNER}/test-agent-42").as_str())
        );
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod credential_scope_tests {
    use super::credentials_match;

    #[test]
    fn credential_is_sent_only_to_its_own_registry() {
        assert!(credentials_match(Some("ghcr.io"), "ghcr.io/org/agent:v1"));
        assert!(!credentials_match(
            Some("ghcr.io"),
            "us-central1-docker.pkg.dev/p/r/agent:v1"
        ));
        assert!(!credentials_match(Some("ghcr.io"), "nasiko/agent:v1"));
    }

    #[test]
    fn unset_credential_host_means_docker_hub_only() {
        assert!(credentials_match(None, "nasiko/agent:v1"));
        assert!(credentials_match(None, "docker.io/library/redis:7"));
        assert!(credentials_match(
            Some("index.docker.io"),
            "example/infra-agent"
        ));
        assert!(!credentials_match(None, "ghcr.io/org/agent:v1"));
    }

    #[test]
    fn built_in_registry_never_receives_the_external_credential() {
        assert!(!credentials_match(None, "localhost:8443/nasiko/agent:v1"));
        assert!(!credentials_match(
            Some("ghcr.io"),
            "nasiko.1.2.3.4.nip.io/nasiko/agent:v1"
        ));
    }

    #[test]
    fn ported_registry_host_must_match_exactly() {
        assert!(credentials_match(
            Some("harbor.corp:5000"),
            "harbor.corp:5000/team/agent:v1"
        ));
        assert!(!credentials_match(
            Some("harbor.corp:5000"),
            "harbor.corp:6000/team/agent:v1"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_build_sends_no_registry_logins() {
        assert!(build_credentials(&[]).is_none());
    }

    #[test]
    fn build_logins_are_keyed_by_the_registry_host() {
        let auths = [RegistryAuth {
            host: "localhost:3000".to_owned(),
            username: "maya".to_owned(),
            password: "token".to_owned(),
        }];
        let credentials = build_credentials(&auths).expect("one login");
        let login = &credentials["localhost:3000"];
        assert_eq!(login.username.as_deref(), Some("maya"));
        assert_eq!(login.password.as_deref(), Some("token"));
        assert_eq!(login.serveraddress.as_deref(), Some("localhost:3000"));
    }

    #[test]
    fn a_registry_login_never_prints_its_password() {
        let auth = RegistryAuth {
            host: "registry.example.com".to_owned(),
            username: "maya".to_owned(),
            password: "s3cret-token".to_owned(),
        };
        let printed = format!("{auth:?}");
        assert!(!printed.contains("s3cret-token"), "{printed}");
        assert!(printed.contains("registry.example.com"));
    }

    /// The qualification decision, which is the whole of what `pull_image`
    /// does before it talks to the daemon.
    #[test]
    fn a_ref_that_already_names_a_registry_is_not_qualified_again() {
        // The one that broke: a local dev registry, qualified, with the
        // built-in OCI registry also configured.
        assert!(has_registry_host(
            "localhost:5050/weave-dashboard-generator:v1"
        ));
        assert!(has_registry_host("localhost:8443/nasiko/echo-agent:v1"));
        assert!(has_registry_host("registry.example.com/team/app:1.0"));
        assert!(has_registry_host("registry.example.com:5000/app:1.0"));
        // Bare `localhost` with no port is still a registry.
        assert!(has_registry_host("localhost/app:v1"));
    }

    #[test]
    fn a_hub_namespace_is_not_a_registry_and_still_gets_qualified() {
        // `nasiko` is an organisation on Docker Hub, not a host — qualifying
        // this is the entire reason registry_host exists, so the fix must not
        // stop doing it.
        assert!(!has_registry_host("nasiko/echo-agent:v1"));
        assert!(!has_registry_host("nasiko/translator:1.0.0"));
        // No slash at all: a bare image name, likewise unqualified.
        assert!(!has_registry_host("echo-agent:v1"));
        assert!(!has_registry_host("ubuntu"));
    }

    #[test]
    fn parse_docker_started_at_accepts_valid_rfc3339() {
        let parsed = parse_docker_started_at(Some("2026-07-21T10:00:05.123456789Z"))
            .expect("valid RFC3339 timestamp should parse");
        assert_eq!(parsed.to_rfc3339(), "2026-07-21T10:00:05.123456789+00:00");
    }

    #[test]
    fn parse_docker_started_at_rejects_never_started_sentinel() {
        assert_eq!(parse_docker_started_at(Some("0001-01-01T00:00:00Z")), None);
    }

    #[test]
    fn parse_docker_started_at_rejects_garbage_and_none() {
        assert_eq!(parse_docker_started_at(Some("not-a-timestamp")), None);
        assert_eq!(parse_docker_started_at(None), None);
    }

    #[test]
    fn split_repo_tag_separates_repo_and_tag() {
        assert_eq!(
            split_repo_tag("nasiko/nutrition:1.0.1"),
            ("nasiko/nutrition", "1.0.1")
        );
    }

    #[test]
    fn split_repo_tag_defaults_untagged_to_latest() {
        assert_eq!(
            split_repo_tag("nasiko/nutrition"),
            ("nasiko/nutrition", "latest")
        );
    }

    #[test]
    fn split_repo_tag_ignores_registry_port_colon() {
        assert_eq!(
            split_repo_tag("localhost:5000/nutrition"),
            ("localhost:5000/nutrition", "latest")
        );
        assert_eq!(
            split_repo_tag("localhost:5000/nutrition:2.0"),
            ("localhost:5000/nutrition", "2.0")
        );
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::*;

    const DIR: &str = "/data/00000000-0000-0000-0000-000000000042/agent-1";

    #[test]
    fn listing_paths_are_relative_to_the_agent_directory() {
        // What `find … -exec stat -c '%Y %s %n' {} +` actually prints: mtime,
        // size, then absolute paths under the reader's mount, which the caller
        // never sees.
        let stdout =
            format!("1700000000 12 {DIR}/add_numbers.py\n1700000100 4096 {DIR}/sub/dir/notes.md\n");
        let entries = parse_workspace_listing(&stdout, DIR);
        assert_eq!(
            entries,
            vec![
                WorkspaceEntry {
                    path: "add_numbers.py".to_owned(),
                    size: 12,
                    mtime: 1700000000,
                },
                WorkspaceEntry {
                    path: "sub/dir/notes.md".to_owned(),
                    size: 4096,
                    mtime: 1700000100,
                },
            ]
        );
    }

    #[test]
    fn listing_skips_unparseable_lines_instead_of_failing() {
        // One odd filename (or a stray warning on stdout) must not hide every
        // other file from the user.
        let stdout =
            format!("not-a-time 1 {DIR}/x\n7 8 /elsewhere/y\ngarbage\n1700000000 9 {DIR}/ok.txt\n");
        let entries = parse_workspace_listing(&stdout, DIR);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "ok.txt");
    }

    #[test]
    fn listing_is_capped() {
        let stdout = (0..WORKSPACE_LIST_LIMIT + 10)
            .map(|i| format!("1700000000 1 {DIR}/f{i}\n"))
            .collect::<String>();
        assert_eq!(
            parse_workspace_listing(&stdout, DIR).len(),
            WORKSPACE_LIST_LIMIT
        );
    }

    #[test]
    fn empty_listing_for_an_agent_that_never_wrote_anything() {
        assert!(parse_workspace_listing("", DIR).is_empty());
    }
}

#[cfg(test)]
mod attach_stdout_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, ReadBuf};

    fn out(s: &str) -> std::result::Result<LogOutput, bollard::errors::Error> {
        Ok(LogOutput::StdOut {
            message: bytes::Bytes::from(s.to_owned()),
        })
    }
    fn err(s: &str) -> std::result::Result<LogOutput, bollard::errors::Error> {
        Ok(LogOutput::StdErr {
            message: bytes::Bytes::from(s.to_owned()),
        })
    }

    fn reader(frames: Vec<std::result::Result<LogOutput, bollard::errors::Error>>) -> AttachStdout {
        AttachStdout {
            inner: futures_util::stream::iter(frames).boxed(),
            leftover: bytes::Bytes::new(),
        }
    }

    #[tokio::test]
    async fn reads_stdout_and_drops_stderr() {
        // stderr is diagnostics, not JSON-RPC — it must not appear in the read.
        let mut r = reader(vec![
            out("hel"),
            err("a warning"),
            out("lo\n"),
            out("world"),
        ]);
        let mut buf = String::new();
        r.read_to_string(&mut buf).await.unwrap();
        assert_eq!(buf, "hello\nworld");
    }

    #[tokio::test]
    async fn frame_larger_than_buffer_is_preserved_across_reads() {
        // A stdout frame that doesn't fit one buffer must be handed back in full
        // over successive reads via `leftover`, never truncated.
        let mut r = reader(vec![out("abcdefghij")]);
        let mut collected = Vec::new();
        let mut one = [0u8; 1];
        loop {
            let n = r.read(&mut one).await.unwrap();
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&one[..n]);
        }
        assert_eq!(collected, b"abcdefghij");
    }

    #[tokio::test]
    async fn zero_capacity_buffer_does_not_spin() {
        // A read into an empty buffer returns immediately without losing the
        // pending stdout frame (it is buffered, then delivered on the next read).
        let mut r = reader(vec![out("data")]);
        let mut empty: [u8; 0] = [];
        let mut rb = ReadBuf::new(&mut empty);
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut r).poll_read(cx, &mut rb))
            .await
            .unwrap();
        assert_eq!(rb.filled().len(), 0);
        // The frame is still available on the next real read.
        let mut buf = String::new();
        r.read_to_string(&mut buf).await.unwrap();
        assert_eq!(buf, "data");
    }
}
