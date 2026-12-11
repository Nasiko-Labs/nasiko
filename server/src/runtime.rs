use nasiko_config::Config;
use nasiko_mcp_gateway::McpInjector;
use nasiko_observability::{
    AgentContext, InstrumentationInjector, InstrumentedRuntime, OtelInjector,
};
use nasiko_runtime::{ContainerRuntime, DockerRuntime, DockerRuntimeConfig, Result};

/// The names of the variables [`instrument`]'s injectors set on every deploy, found by running
/// the same injectors on an empty map: they only fill a map, so this has no effect anywhere.
/// `MCP_GATEWAY_CONNECT_URL` needs the gateway token, which `deploy_env` mints before the
/// injectors run, so a placeholder stands in for it here and is not returned.
pub fn injected_env_names(config: &Config) -> Vec<String> {
    const MINTED_BEFORE_INJECTION: &str = "MCP_GATEWAY_TOKEN";
    let mut scratch =
        std::collections::HashMap::from([(MINTED_BEFORE_INJECTION.to_string(), String::new())]);
    let ctx = AgentContext {
        agent_id: String::new(),
        agent_uuid: None,
        tenant_id: config.tenant_id.clone(),
        version: None,
        capture_content: config.otel_capture_content,
        otel_collector_endpoint: config.otel_collector_endpoint.clone(),
        otel_protocol: config.otel_protocol.clone(),
    };
    OtelInjector.inject(&mut scratch, &ctx);
    McpInjector {
        gateway_public_url: config.mcp_gateway_public_url.clone(),
    }
    .inject(&mut scratch, &ctx);
    scratch.remove(MINTED_BEFORE_INJECTION);
    scratch.into_keys().collect()
}

/// Wrap any base `ContainerRuntime` in the platform's standard deploy-time
/// instrumentation stack: two nested `InstrumentedRuntime` layers so every
/// `deploy()` injects both the 7 `OTEL_*` env vars AND `MCP_GATEWAY_URL` (when
/// configured). `InstrumentedRuntime<R, I>` composes over one injector at a
/// time, so a second env var set means a second wrapping layer, not a field.
///
/// Generic over the base runtime so OSS (`DockerRuntime`) and EE (`KubeRuntime`)
/// share ONE definition of the injector stack — add/change an injector here and
/// both editions pick it up, instead of the two paths drifting.
pub fn instrument<R: ContainerRuntime>(
    base: R,
    config: &Config,
) -> InstrumentedRuntime<InstrumentedRuntime<R, OtelInjector>, McpInjector> {
    // Loud warning for a silent footgun: with no public gateway URL configured,
    // McpInjector is a no-op, so every deployed agent silently gets zero MCP
    // tools. Better to surface it once at startup than debug empty tool lists.
    if config.mcp_gateway_public_url.is_none() {
        tracing::warn!(
            "MCP_GATEWAY_PUBLIC_URL is unset — deployed agents will NOT receive MCP_GATEWAY_URL \
             and cannot reach the MCP gateway (tools will be silently unavailable). Set it to the \
             server's externally-reachable /api/mcp URL to enable agent tool access."
        );
    }

    let otel_instrumented = InstrumentedRuntime::new(
        base,
        OtelInjector,
        config.otel_collector_endpoint.clone(),
        config.otel_protocol.clone(),
        config.otel_capture_content,
        config.tenant_id.clone(),
    );
    InstrumentedRuntime::new(
        otel_instrumented,
        McpInjector {
            gateway_public_url: config.mcp_gateway_public_url.clone(),
        },
        config.otel_collector_endpoint.clone(),
        config.otel_protocol.clone(),
        config.otel_capture_content,
        config.tenant_id.clone(),
    )
}

/// The Docker settings every Docker-backed component shares (the deployment runtime and the
/// sandbox provider), so one config decides how both reach the daemon and its registries.
pub fn docker_runtime_config(config: &Config) -> DockerRuntimeConfig {
    DockerRuntimeConfig {
        network: config.docker_agent_network.clone(),
        registry_host: config.oci_registry_host.clone(),
        registry_username: config.agent_registry_username.clone(),
        registry_password: config.agent_registry_password.clone(),
        registry_credentials_host: config.agent_registry_host.clone(),
        agent_memory_volume: config.agent_memory_volume.clone(),
        agent_memory_init_image: config.agent_memory_init_image.clone(),
        ..DockerRuntimeConfig::default()
    }
}

/// Build a `DockerRuntime` wrapped with the standard instrumentation stack (see
/// [`instrument`]). The returned runtime implements `ContainerRuntime`
/// transparently — callers never import bollard, observability, or mcp-gateway.
///
/// The embedded OCI registry is wired in as the runtime's `ImageSource`: an
/// image the daemon doesn't have locally is `docker load`ed straight from
/// registry storage, so `nasiko deploy` works against a single-node server
/// with no `OCI_REGISTRY_HOST` (which stays supported as the pull fallback).
///
/// `storage` is the same `BlobStore` the composition root hands `AppState`,
/// passed in rather than built here so both read the backend the operator
/// actually selected - an edition that offers more than one must not have this
/// path quietly resolve to a different store than the registry uses.
pub async fn build_docker_runtime(
    config: &Config,
    db: sqlx::PgPool,
    storage: std::sync::Arc<dyn nasiko_runtime::BlobStore>,
) -> Result<InstrumentedRuntime<InstrumentedRuntime<DockerRuntime, OtelInjector>, McpInjector>> {
    let image_source = std::sync::Arc::new(nasiko_oci::OciState::new(
        db,
        storage,
        config.agent_image_registry.clone(),
    ));

    let docker = DockerRuntime::new(docker_runtime_config(config))
        .await?
        .with_image_source(image_source);
    // Created once here, never per-deploy, to avoid a create/create race between
    // concurrent MCP-server-upload builds. Isolates uploaded MCP servers from
    // Postgres/Redis/agents — see docs/MCP_UPLOAD_PLAN_OSS.md §4.3.
    if let Err(e) = docker.ensure_network(&config.mcp_servers_network).await {
        tracing::warn!(
            error = %e,
            network = %config.mcp_servers_network,
            "failed to ensure MCP servers network exists at startup"
        );
    }

    // When the server itself runs inside Docker (e.g. docker compose), it must
    // also be on the MCP servers network so it can reach MCP connector containers
    // for readiness checks. The hostname inside a container is the short
    // container ID by default.
    if let Ok(hostname) = std::env::var("HOSTNAME") {
        match docker
            .connect_container_to_network(&hostname, &config.mcp_servers_network)
            .await
        {
            Ok(()) => {
                tracing::info!(
                    network = %config.mcp_servers_network,
                    "attached server container to MCP servers network"
                );
            }
            Err(e) => {
                // "already connected" or not running in Docker — both fine.
                tracing::debug!(
                    error = %e,
                    network = %config.mcp_servers_network,
                    "could not attach server to MCP servers network (expected when not running in Docker)"
                );
            }
        }
    }
    Ok(instrument(docker, config))
}
