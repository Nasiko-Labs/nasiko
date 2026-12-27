pub mod batch;
#[cfg(feature = "testing")]
pub mod conformance;
mod error;
pub mod harness_agent;
mod sandbox;
mod sandbox_routed;
mod sandbox_unavailable;
mod stats;
mod stdio;
mod types;

#[cfg(feature = "docker")]
mod docker;
#[cfg(feature = "docker")]
mod docker_sandbox_connect;

#[cfg(feature = "simulated")]
pub mod sandbox_fake;
#[cfg(feature = "simulated")]
mod simulated;

pub use batch::{
    BatchFile, BatchJob, BatchLimits, BatchNetwork, BatchOutcome, BatchRunner, BatchStop,
    UnavailableBatchRunner,
};
pub use error::{Result, RuntimeError};
pub use sandbox::{
    HARNESS_HOME_DIR, HARNESS_SCRATCH_DIR, SandboxHandle, SandboxInfo, SandboxKey, SandboxProvider,
    SandboxProviderKind, SandboxSpec, SandboxState, SandboxStats, SandboxTransport, TransportKind,
    TransportTls, WORKSPACE_MOUNT,
};
pub use sandbox_routed::KeyRoutedSandboxProvider;
pub use sandbox_unavailable::UnavailableSandboxProvider;
pub use stats::{
    AgentNameResolver, CachedStatsProvider, ContainerStats, DiskSource, HostStats, PlatformStats,
    ResourceStatsProvider, StatsGroup, UnsupportedStatsProvider,
};
pub use stdio::{SessionAttach, StdioHandle};
pub use types::validate_build_inputs;
pub use types::{
    BuildReport, ContainerId, DeploymentSpec, DeploymentStatus, InstanceInfo, RegistryAuth,
    ResourceLimits, RuntimeState, Shutdown, WorkloadKind, WorkloadOverrides, WorkspaceEntry,
    WorkspaceFile, WorkspaceRef,
};
pub use types::{
    WORKSPACE_CAT_SCRIPT, WORKSPACE_LIST_SCRIPT, WORKSPACE_SETUP_SCRIPT, WORKSPACE_STAT_SCRIPT,
    validate_workspace_relative_path, validate_writable_path,
};

// ─── Legacy type aliases (used by server during transition from old orchestrator) ─────
pub type ContainerSpec = DeploymentSpec;
pub type ContainerStatus = DeploymentStatus;
pub type ContainerState = RuntimeState;

/// Stub — pool scaling is EE-only now. Server code references this during transition.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PoolScalingPolicy {
    pub min_nodes: u32,
    pub max_nodes: u32,
}

/// Stub — scaling events are EE-only.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScaleEvent {
    pub from: u32,
    pub to: u32,
    pub reason: String,
}

/// Stub — node info is EE-only.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NodeInfo {
    pub id: String,
    pub status: String,
}

#[cfg(feature = "docker")]
pub use docker::{
    DockerRuntime, DockerRuntimeConfig, DockerStatsProvider,
    batch::{BATCH_LABEL, DockerBatchConfig, DockerBatchRunner},
    sandbox::DockerSandboxProvider,
};

#[cfg(feature = "docker")]
pub use docker_sandbox_connect::connect_docker_sandbox_provider;

#[cfg(feature = "simulated")]
pub use simulated::SimulatedRuntime;

use async_trait::async_trait;

/// Where an outbound forward to an agent should actually go, plus any header the resolving
/// runtime wants attached to that specific request — e.g. a decorator whose own endpoint sits in
/// front of the real agent and requires its own credential. `headers` is empty for every plain
/// [`endpoint`](ContainerRuntime::endpoint)-equivalent target; callers that don't attach it get
/// exactly today's behavior.
///
/// Deliberately a header list carried alongside the URL, not folded into the URL itself: a
/// credential embedded in a URL travels wherever that URL string travels, including into any
/// `Display` an HTTP client formats for a network or timeout error — visible to end users,
/// response payloads, and logs alike. A header a caller attaches explicitly only ever appears on
/// the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardTarget {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl From<String> for ForwardTarget {
    fn from(url: String) -> Self {
        Self {
            url,
            headers: Vec::new(),
        }
    }
}

/// Core trait for managing the deployment lifecycle of Nasiko agents.
///
/// Every method is async and idempotent:
/// - [`deploy`](ContainerRuntime::deploy) called twice converges; it never duplicates resources.
/// - [`destroy`](ContainerRuntime::destroy) on a missing agent is not an error.
/// - [`scale`](ContainerRuntime::scale) with the current replica count is a no-op.
///
/// The trait is object-safe via `async_trait` and suitable for use as
/// `Arc<dyn ContainerRuntime>` across async task boundaries.
///
/// # Backend selection
///
/// The concrete implementation is chosen at startup from `RUNTIME_BACKEND`:
/// - `"docker"` → [`DockerRuntime`] (requires feature `docker`)
/// - `"kubernetes"` → [`KubeRuntime`] (requires feature `k8s`)
///
/// The caller never imports `bollard` or `kube` directly.
#[async_trait]
pub trait ContainerRuntime: Send + Sync {
    /// Create or update an agent deployment from `spec`.
    ///
    /// If the agent already exists with the same image, this is a no-op.
    /// If the image has changed, the old deployment is replaced atomically.
    ///
    /// In K8s, the first port in `spec.ports` is mapped to service port 80 on the
    /// ClusterIP service; additional ports retain their original numbers.
    ///
    /// Returns the observed [`DeploymentStatus`] immediately after the deploy
    /// call completes. For Kubernetes, the pod may still be `Pending` — callers
    /// that need `Running` must poll [`status`](ContainerRuntime::status).
    async fn deploy(&self, spec: &DeploymentSpec) -> Result<DeploymentStatus>;

    /// Remove all resources (containers, Deployments, Services) for `container_id`.
    ///
    /// Idempotent: if the agent does not exist, returns `Ok(())`.
    async fn destroy(&self, container_id: &ContainerId) -> Result<()>;

    /// Set the replica count for `container_id`.
    ///
    /// `replicas == 0` stops the agent. `replicas >= 1` starts or scales it.
    ///
    /// On the Docker backend, replicas > 1 is clamped to 1 with a warning — Docker
    /// has no native multi-replica concept.
    ///
    /// Returns `RuntimeError::ContainerNotFound` if no deployment exists for this ID.
    async fn scale(&self, container_id: &ContainerId, replicas: u32) -> Result<()>;

    /// Restart the agent container(s), picking up any new env/secrets.
    ///
    /// - Docker: stops and recreates the container from the same image.
    /// - Kubernetes: triggers a rollout restart (annotation bump).
    ///
    /// Returns `RuntimeError::ContainerNotFound` if no deployment exists for this ID.
    async fn restart(&self, container_id: &ContainerId) -> Result<()>;

    /// Return the current observed state of the agent deployment.
    ///
    /// If no resource exists for `container_id`, returns a status with
    /// [`RuntimeState::Unknown`] rather than an error, to support polling
    /// patterns where the resource may not yet exist.
    ///
    /// Returns `RuntimeError::ImageNotFound` (K8s only) when pods are stuck in
    /// `ImagePullBackOff` or `ErrImagePull`.
    async fn status(&self, container_id: &ContainerId) -> Result<DeploymentStatus>;

    /// Return status for every agent managed by this runtime instance.
    ///
    /// Used by the reconciler to build a complete picture of cluster state.
    ///
    /// **Note:** Returns `Pending` for agents with 0 ready replicas, including those
    /// in `CrashLoopBackOff`. Use `status()` for per-agent health detail.
    async fn list(&self) -> Result<Vec<DeploymentStatus>>;

    /// Return the reachable address of the agent after a successful deploy.
    ///
    /// - Docker: `localhost:{host_port}` (ephemeral port assigned by Docker)
    /// - Kubernetes: `{service_name}.{namespace}.svc.cluster.local`
    ///
    /// Returns `RuntimeError::ContainerNotFound` if no deployment exists for `container_id`.
    async fn endpoint(&self, container_id: &ContainerId) -> Result<String>;

    /// Open a per-session, bidirectional stdio stream to a coding-agent
    /// container (`WorkloadKind::AcpCodingAgent`).
    ///
    /// Unlike [`endpoint`](ContainerRuntime::endpoint) — a cheap lookup of a
    /// long-lived HTTP address — this **execs a fresh agent process** for the
    /// session named by `attach` and returns its live stdin/stdout as a
    /// [`StdioHandle`]. The container is reused across sessions (a single
    /// coding-agent container serves many sessions, one process each); the
    /// caller ensures the container is deployed and running first, exactly as
    /// with `endpoint()`.
    ///
    /// The stream is raw and newline-delimited (never a TTY), so the ACP client
    /// can frame JSON-RPC directly. Each session's process runs in its own
    /// workspace subdirectory under the agent's writable folder
    /// (`<writable-mount>/<session_id>`), which the runtime creates if absent.
    ///
    /// Default: [`RuntimeError::Unsupported`] — correct for a backend with no
    /// stdio-attach mechanism, and the signal for a caller to degrade to the
    /// hook transport. Decorators MUST forward it explicitly (see RUN-1 in
    /// `InstrumentedRuntime`).
    ///
    /// Returns [`RuntimeError::ContainerNotFound`] if no container exists for
    /// `container_id`.
    async fn attach_stdio(
        &self,
        _container_id: &ContainerId,
        _attach: SessionAttach,
    ) -> Result<StdioHandle> {
        Err(RuntimeError::Unsupported(
            "this runtime does not support stdio attach for coding agents".to_owned(),
        ))
    }

    /// Where a forward *to* this agent should actually be sent — distinct from
    /// [`endpoint`](ContainerRuntime::endpoint), which is the agent's real address and is also
    /// what gets persisted into `agents.url` at deploy time. Defaults to `endpoint()` with no
    /// extra headers, so every implementation and every caller gets identical behavior unless
    /// something explicitly overrides this method — only an EE decorator that installs an
    /// injection proxy does.
    ///
    /// The two must stay separate methods, not one parameterized call: a decorator overriding
    /// this to return its own address must never affect what `endpoint()` returns, because
    /// deploy-time persistence (`resolve_agent_url`) and the injection proxy's own address
    /// resolution both call `endpoint()` and would corrupt each other if the two purposes were
    /// conflated behind one method.
    async fn forwarding_endpoint(&self, container_id: &ContainerId) -> Result<ForwardTarget> {
        self.endpoint(container_id).await.map(Into::into)
    }

    /// [`forwarding_endpoint`](ContainerRuntime::forwarding_endpoint) for an agent with no
    /// workload here, reached at an address stored for it (`stored`: that address and the headers
    /// it is called with, such as an external agent's credential). Defaults to `stored` itself;
    /// a decorator that routes every forward through a hop of its own overrides both methods, and
    /// that hop then reaches the agent at its stored address. Decorators must forward it.
    async fn forwarding_endpoint_for_stored(
        &self,
        _container_id: &ContainerId,
        stored: ForwardTarget,
    ) -> ForwardTarget {
        stored
    }

    /// Return the last `tail` lines of stdout+stderr from the agent's container(s).
    ///
    /// `tail` is clamped to 10 000 to prevent OOM. For Kubernetes backends with
    /// multiple replicas, lines from each pod are prefixed with `[pod-name] ` so
    /// the caller can distinguish sources.
    ///
    /// Returns `RuntimeError::ContainerNotFound` if no container or pod exists for `container_id`.
    async fn logs(&self, container_id: &ContainerId, tail: u32) -> Result<Vec<String>>;

    /// Build a container image from a pre-assembled tar build context.
    ///
    /// `tar_context` is a standard Docker build context: a tar archive containing
    /// at least a `Dockerfile` at the root. The caller (control plane worker) is
    /// responsible for assembling this — including injecting any observability layer
    /// into the Dockerfile before calling this method.
    ///
    /// `image_tag` is a non-empty image reference
    /// (e.g. `harbor.nasiko.io/agents/my-agent:v1.0.0`).
    /// The image is built locally; **no push occurs**. The caller must push separately.
    ///
    /// # Important: this is a long-running operation
    ///
    /// Docker builds can take 2–30 minutes. **Never await this inline in an HTTP handler.**
    /// The control plane must spawn a detached task, persist a `build_id`, and return
    /// `202 Accepted` to the client immediately:
    ///
    /// ```rust,ignore
    /// let build_id = db.create_build_record(&image_tag, BuildStatus::Queued).await?;
    /// tokio::spawn(async move {
    ///     let result = runtime.build(&tar_bytes, &image_tag).await;
    ///     db.update_build_record(build_id, result).await;
    /// });
    /// return Response::new(StatusCode::ACCEPTED, json!({ "build_id": build_id }));
    /// ```
    ///
    /// Returns a [`BuildReport`] on success — `image_tag` verbatim (so the caller
    /// can pass it directly to `deploy()`) plus whatever build-time log output the
    /// runtime retained. The logs are best-effort: a backend that cannot capture
    /// its builder's output returns them empty rather than failing the build. On a
    /// failed build the diagnostic log travels the error channel (`RuntimeError`)
    /// instead, so the caller can record build output for success and failure alike.
    ///
    /// - Docker: streams tar to the Docker daemon via bollard, draining `BuildInfo`
    ///   output into the report's `logs`.
    ///   Timeout is `DockerRuntimeConfig::build_timeout` (default 30 min), separate from
    ///   `operation_timeout`.
    /// - K8s: uploads the tar context to object storage and runs a BuildKit build
    ///   Job (`buildctl` against a shared `buildkitd`), polling the Job to completion
    ///   and pushing the image to the registry. The build pod's log is returned in
    ///   `logs`. Timeout is `KubeRuntimeConfig::build_timeout` (default 30 min).
    async fn build(&self, tar_context: &[u8], image_tag: &str) -> Result<BuildReport>;

    /// [`build`](ContainerRuntime::build), with registry logins for pulling the
    /// context's base images — a `FROM` naming a private image.
    ///
    /// The logins serve this one build and are never stored. With none it is
    /// exactly `build()`. A backend that cannot hand logins to its builder
    /// refuses rather than building without them: a silently dropped login
    /// surfaces much later as an unexplained "access denied".
    ///
    /// Default: `build()` when `pull_auth` is empty, otherwise refused.
    /// Decorators MUST forward it explicitly (RUN-1).
    async fn build_with_pull_auth(
        &self,
        tar_context: &[u8],
        image_tag: &str,
        pull_auth: &[RegistryAuth],
    ) -> Result<BuildReport> {
        if pull_auth.is_empty() {
            return self.build(tar_context, image_tag).await;
        }
        Err(RuntimeError::Internal(
            "this runtime cannot use registry logins for a build".to_owned(),
        ))
    }

    /// Whether this runtime can scale an agent between replica bounds on its own.
    ///
    /// Async because a backend may have to ask its control plane whether the
    /// autoscaler is present. Default `false`: a runtime that cannot autoscale
    /// runs every agent at a fixed count. Decorators MUST forward it explicitly
    /// (see RUN-1 in `InstrumentedRuntime`).
    async fn supports_autoscaling(&self) -> bool {
        false
    }

    /// Re-applies the replica bounds of an already deployed agent without a
    /// redeploy. `min < max` hands the replica count to the autoscaler within
    /// those bounds; `min == max` removes the autoscaling and runs exactly `min`
    /// replicas. A stopped agent stays stopped either way. `target` is the
    /// per-replica capacity hint for the autoscaler, when the caller has one.
    ///
    /// Returns `RuntimeError::ContainerNotFound` if no deployment exists for
    /// this ID. Default: unsupported. Decorators MUST forward it explicitly (RUN-1).
    async fn apply_replica_bounds(
        &self,
        _id: &ContainerId,
        _min: u32,
        _max: u32,
        _target: Option<u32>,
    ) -> Result<()> {
        Err(RuntimeError::Internal(
            "autoscaling not supported by this runtime".to_owned(),
        ))
    }

    /// Whether [`restart`](ContainerRuntime::restart) replaces a running agent in place, one
    /// instance at a time and without dropping its capacity or its autoscaling settings, with
    /// the replacements reading the env last given to
    /// [`refresh_secrets`](ContainerRuntime::refresh_secrets).
    ///
    /// Default `false`: `restart` reuses the running container's own env, so a caller that
    /// changed the env has to redeploy to apply it. Decorators MUST forward it explicitly (RUN-1).
    async fn restarts_in_place(&self) -> bool {
        false
    }

    /// Re-apply the agent's current secrets before a scale-up restart.
    ///
    /// Default no-op — the Docker runtime picks up secrets at `deploy()` time.
    /// The Kubernetes runtime overrides this to re-apply the K8s Secret so that
    /// secrets rotated while an agent was stopped are picked up on next restart
    /// without requiring a full redeploy.
    ///
    /// `env_vars` is the agent's **complete** desired environment, not a delta:
    /// the Kubernetes backend server-side-applies it, so any key omitted here is
    /// removed from the live Secret. `name` is the agent's human-readable name
    /// (`DeploymentSpec::name`), which instrumentation decorators need to rebuild
    /// the same injected environment `deploy()` would have produced.
    async fn refresh_secrets(
        &self,
        _id: &ContainerId,
        _name: &str,
        _env_vars: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        Ok(())
    }

    /// List every file in a `--writable` agent's persistent directory, so a
    /// caller can offer them for download.
    ///
    /// Paths are relative to the agent's writable directory and are exactly
    /// what [`read_workspace_file`](ContainerRuntime::read_workspace_file)
    /// expects back. Reads the shared volume directly rather than the agent's
    /// container, so it works while the agent is stopped, scaled to zero or
    /// crash-looping — and needs no tooling in the agent image.
    ///
    /// Default: empty, correct for a runtime with no persistent storage.
    /// Decorators MUST forward it explicitly (see RUN-1 in `InstrumentedRuntime`).
    async fn list_workspace(&self, _workspace: &WorkspaceRef) -> Result<Vec<WorkspaceEntry>> {
        Ok(vec![])
    }

    /// Stream one file out of a `--writable` agent's persistent directory.
    ///
    /// `rel_path` is caller-supplied and MUST already have passed
    /// [`validate_workspace_relative_path`] — implementations join it onto the
    /// agent's own subdirectory and never interpret it through a shell.
    ///
    /// Default: unsupported. Decorators MUST forward it explicitly (RUN-1).
    async fn read_workspace_file(
        &self,
        _workspace: &WorkspaceRef,
        _rel_path: &str,
    ) -> Result<WorkspaceFile> {
        Err(RuntimeError::Internal(
            "this runtime has no persistent agent storage to read from".to_owned(),
        ))
    }

    /// Return one entry per currently-existing container instance (Docker
    /// container, Kubernetes pod) across all agents managed by this runtime.
    ///
    /// Used by the container-hours meter. Implementations SHOULD report the
    /// backend's true start time and MAY omit instances that no longer exist;
    /// callers must treat only `ready == true` instances as billable.
    ///
    /// Default: synthesized from [`list`](ContainerRuntime::list) — one entry
    /// per live replica with a positional key and no start time. Real backends
    /// override this with per-instance identity; decorators MUST forward it
    /// explicitly (see RUN-1 in `InstrumentedRuntime`).
    async fn list_instances(&self) -> Result<Vec<InstanceInfo>> {
        let statuses = self.list().await?;
        let mut instances = Vec::new();
        for status in statuses {
            for i in 0..status.replicas_live {
                instances.push(InstanceInfo {
                    instance_key: format!("{}/{}", status.container_id.as_str(), i),
                    container_id: status.container_id.clone(),
                    started_at: None,
                    ready: true,
                });
            }
        }
        Ok(instances)
    }

    /// The agents whose instances look crashed or failed right now (a container
    /// in back-off, an image that cannot be pulled), for a periodic sweep that
    /// should not call [`status`](ContainerRuntime::status) on every agent: the
    /// caller checks only these with `status()`, which stays the authority.
    ///
    /// Default: `None`, meaning the backend cannot tell cheaply and the caller
    /// checks every agent. Decorators MUST forward it, or every sweep silently
    /// falls back to checking every agent.
    async fn troubled(&self) -> Result<Option<Vec<ContainerId>>> {
        Ok(None)
    }

    /// Whether the agent has an instance that can take a request now, for a caller that asks on
    /// every request and so must not pay for a full [`status`](ContainerRuntime::status).
    ///
    /// Default: `status()` reports [`RuntimeState::Running`]. A backend that learns of its
    /// instances from events answers from them instead. Decorators MUST forward it, or every
    /// request falls back to `status()`.
    async fn is_serving(&self, container_id: &ContainerId) -> Result<bool> {
        Ok(self.status(container_id).await?.state == RuntimeState::Running)
    }

    /// Wait until the agent can be reached, then return its [`endpoint`](ContainerRuntime::endpoint).
    /// For a caller that needs the agent itself right after a deploy, which may take a long
    /// time when the backend queues it behind many others. Gives up with the last error after
    /// `timeout`.
    ///
    /// Default: asks [`endpoint`](ContainerRuntime::endpoint) every 3 seconds. A backend that
    /// learns of readiness from events should answer from them instead, without polling.
    /// Decorators MUST forward it, or every waiter falls back to polling.
    async fn wait_routable(
        &self,
        container_id: &ContainerId,
        timeout: std::time::Duration,
    ) -> Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match self.endpoint(container_id).await {
                Ok(endpoint) => return Ok(endpoint),
                Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
                Err(_) => tokio::time::sleep(std::time::Duration::from_secs(3)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Implements only what the trait requires, so every provided method is
    /// its default.
    struct Bare;

    #[async_trait]
    impl ContainerRuntime for Bare {
        async fn deploy(&self, _s: &DeploymentSpec) -> Result<DeploymentStatus> {
            unimplemented!()
        }
        async fn destroy(&self, _id: &ContainerId) -> Result<()> {
            unimplemented!()
        }
        async fn scale(&self, _id: &ContainerId, _r: u32) -> Result<()> {
            unimplemented!()
        }
        async fn restart(&self, _id: &ContainerId) -> Result<()> {
            unimplemented!()
        }
        async fn status(&self, _id: &ContainerId) -> Result<DeploymentStatus> {
            unimplemented!()
        }
        async fn list(&self) -> Result<Vec<DeploymentStatus>> {
            unimplemented!()
        }
        async fn endpoint(&self, _id: &ContainerId) -> Result<String> {
            unimplemented!()
        }
        async fn logs(&self, _id: &ContainerId, _t: u32) -> Result<Vec<String>> {
            unimplemented!()
        }
        async fn build(&self, _c: &[u8], tag: &str) -> Result<BuildReport> {
            Ok(BuildReport::image_only(tag))
        }
    }

    #[tokio::test]
    async fn a_build_without_logins_is_a_plain_build() {
        let built = Bare.build_with_pull_auth(b"ctx", "r/a:1", &[]).await;
        assert_eq!(built.unwrap().image_tag, "r/a:1");
    }

    #[tokio::test]
    async fn a_backend_that_cannot_use_logins_refuses_them() {
        let auth = RegistryAuth {
            host: "registry.example.com".to_owned(),
            username: "maya".to_owned(),
            password: "token".to_owned(),
        };
        let built = Bare.build_with_pull_auth(b"ctx", "r/a:1", &[auth]).await;
        assert!(built.is_err(), "must not build without the login");
    }
}

/// A [`BlobStore`] operation failure.
///
/// Deliberately two-variant: callers only ever branch on "the object isn't
/// there" versus "the backend failed" — the OCI registry turns the former into
/// a spec-required 404 and the latter into a 500 whose detail goes to the log,
/// never the wire. The `String` payloads carry the backend's full diagnosis
/// (error code + source chain), because a misconfigured managed store is only
/// debuggable through that text.
#[derive(Debug, thiserror::Error)]
pub enum BlobStoreError {
    /// The requested object does not exist. Not a fault of the backend.
    #[error("not found: {0}")]
    NotFound(String),
    /// Any other backend failure: rejected credentials, unreachable endpoint,
    /// missing bucket/container, transport errors.
    #[error("{0}")]
    Backend(String),
}

/// Keys of objects the platform keeps for itself in the blob store (`private:<what>:<id>`), such
/// as an upload's source kept until its owner decides what to do with it. They share the store's
/// key space with registry blobs but are never blobs: the registry refuses to claim, mount or
/// serve one, so no manifest can name it.
pub const PRIVATE_KEY_PREFIX: &str = "private:";

/// Content-addressed object storage for the platform's artifacts: OCI image
/// blobs, uploaded source archives, chat file attachments.
///
/// One implementation per storage protocol, selected once at the composition
/// root and handed to `AppState` — exactly as [`ContainerRuntime`] is. This
/// crate and `nasiko-oci` provide the S3-compatible one (RustFS/MinIO/AWS/any
/// S3 API); an edition that offers more wires its own. Keys are digests, plus
/// the OCI registry's staged upload chunks (`uploads:<upload>:<part>`) and the
/// platform's own objects ([`PRIVATE_KEY_PREFIX`]); the store never interprets
/// them beyond a shared prefix, so the same bucket layout is readable by either
/// backend and a migration is a plain object copy.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Stores `data` under `digest`, returning the stored size in bytes.
    async fn put_blob(
        &self,
        digest: &str,
        data: bytes::Bytes,
    ) -> std::result::Result<i64, BlobStoreError>;

    /// Fetches the full object. Absence is `BlobStoreError::NotFound`, never
    /// `Backend` — HEAD and GET on the same missing digest must agree.
    async fn get_blob(&self, digest: &str) -> std::result::Result<bytes::Bytes, BlobStoreError>;

    /// Removes the object. Deleting an absent object is backend-defined; the
    /// registry's delete path checks existence first.
    async fn delete_blob(&self, digest: &str) -> std::result::Result<(), BlobStoreError>;

    /// Existence probe. Failures read as `false` — callers treat this as a
    /// fast-path hint, not a source of truth.
    async fn blob_exists(&self, digest: &str) -> bool;

    /// Size in bytes of a stored object; absence is `NotFound`.
    async fn blob_size(&self, digest: &str) -> std::result::Result<i64, BlobStoreError>;

    /// A time-limited URL a client can GET the object from directly, without
    /// platform credentials (S3 presigned URL / Azure Service SAS). The URL's
    /// host is the backend's own endpoint — reachability from the *caller's*
    /// network is the deployment's concern, not this trait's.
    async fn presigned_get_url(
        &self,
        digest: &str,
        ttl_secs: u64,
    ) -> std::result::Result<String, BlobStoreError>;

    /// Ensures the backing bucket/container exists before first use.
    ///
    /// `skip_create` (and any backend where the platform holds no create
    /// rights, which is every external managed store) makes this verify-only:
    /// it must then fail with a message naming the resource and the command
    /// that creates it, rather than surfacing later as an undiagnosable write
    /// failure.
    async fn ensure_bucket(&self, skip_create: bool) -> anyhow::Result<()>;

    /// The object as a stream of pieces, so a caller can pass through an object
    /// larger than it may hold in memory. Absence is `NotFound`, as for
    /// [`get_blob`](Self::get_blob). The default reads the whole object first;
    /// a backend that can stream overrides it.
    async fn get_blob_stream(
        &self,
        digest: &str,
    ) -> std::result::Result<BlobStream, BlobStoreError> {
        let data = self.get_blob(digest).await?;
        Ok(Box::pin(futures_util::stream::once(
            async move { Ok(data) },
        )))
    }

    /// A writer for an object written in pieces. Nothing is visible under
    /// `digest` until [`BlobWriter::finish`]; [`BlobWriter::abort`] leaves the
    /// key as it was, so a caller can verify the bytes before it commits them.
    /// The default holds every piece and puts them at `finish`; a backend that
    /// supports multipart writes overrides it.
    async fn blob_writer<'a>(
        &'a self,
        digest: &str,
    ) -> std::result::Result<Box<dyn BlobWriter + 'a>, BlobStoreError> {
        Ok(Box::new(BufferedBlobWriter {
            store: self,
            digest: digest.to_owned(),
            data: bytes::BytesMut::new(),
        }))
    }
}

/// An object's bytes in pieces, from [`BlobStore::get_blob_stream`].
pub type BlobStream = std::pin::Pin<
    Box<dyn futures_util::Stream<Item = std::result::Result<bytes::Bytes, BlobStoreError>> + Send>,
>;

/// An object being written in pieces, from [`BlobStore::blob_writer`].
#[async_trait]
pub trait BlobWriter: Send {
    async fn write(&mut self, data: bytes::Bytes) -> std::result::Result<(), BlobStoreError>;

    /// Makes the object visible under its key; returns its size in bytes.
    async fn finish(self: Box<Self>) -> std::result::Result<i64, BlobStoreError>;

    /// Discards what was written. Best effort: a backend that keeps
    /// uncommitted pieces for a while expires them on its own.
    async fn abort(self: Box<Self>);
}

/// [`BlobStore::blob_writer`]'s default: one `put_blob` at `finish`.
struct BufferedBlobWriter<'a, S: ?Sized> {
    store: &'a S,
    digest: String,
    data: bytes::BytesMut,
}

#[async_trait]
impl<S: BlobStore + ?Sized> BlobWriter for BufferedBlobWriter<'_, S> {
    async fn write(&mut self, data: bytes::Bytes) -> std::result::Result<(), BlobStoreError> {
        self.data.extend_from_slice(&data);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> std::result::Result<i64, BlobStoreError> {
        self.store.put_blob(&self.digest, self.data.freeze()).await
    }

    async fn abort(self: Box<Self>) {}
}

/// Supplies image bytes for references the local container daemon doesn't have.
///
/// When a `DeploymentSpec` names an image missing from the daemon's cache, a
/// network pull needs a reachable registry host — configuration a single-node
/// deployment doesn't otherwise have. Through this seam the composition root
/// can instead hand the runtime a direct source of image bytes (the embedded
/// OCI registry in `nasiko-oci` implements it), so a cache miss is satisfied
/// by a `docker load` with zero registry configuration. Mirrors the
/// [`BlobStore`] extension pattern.
#[async_trait]
pub trait ImageSource: Send + Sync {
    /// The image as a docker-load–compatible tar archive, tagged exactly
    /// `image`, or `None` when this source has no such image (the caller
    /// then falls back to a registry pull).
    async fn docker_archive(&self, image: &str) -> anyhow::Result<Option<Vec<u8>>>;
}
