//! Builds a `nasiko_config::Config` for the bench harness, pointed at the
//! in-process mock LLM and carrying a dummy (non-empty) `openai_api_key` —
//! the enterprise server's `build_ee_app` panics at startup without one (the MAF worker
//! requires it), even though the worker itself sits idle unless flows are
//! explicitly queued.

use nasiko_config::Config;

/// Shared with `seed::seed()` so both the env var `build_bench_config` sets
/// and the JWTs `seed()` mints are signed with the same secret.
pub const BENCH_JWT_SECRET: &str = "bench-secret-for-nasiko-benches";

pub fn pg_admin_url() -> String {
    std::env::var("BENCH_PG_URL")
        .unwrap_or_else(|_| "postgres://nasiko:nasiko@localhost:5432/nasiko_dev".into())
}

pub fn redis_url() -> String {
    std::env::var("BENCH_REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into())
}

pub fn s3_endpoint() -> String {
    std::env::var("BENCH_S3_ENDPOINT").unwrap_or_else(|_| "http://localhost:9000".into())
}

/// Sets the handful of env vars some components read directly instead of via
/// `Config` (JWT_SECRET, S3_*, SECRETS_ENCRYPTION_KEY) — mirrors
/// `oss/server/tests/common::test_config`. Criterion benches run as a single
/// process, so mutating process env here is safe (no concurrent test threads).
pub fn build_bench_config(database_url: String, mock_llm_base_url: &str) -> Config {
    let s3_ep = s3_endpoint();
    unsafe {
        std::env::set_var("JWT_SECRET", BENCH_JWT_SECRET);
        std::env::set_var("S3_ENDPOINT", &s3_ep);
        std::env::set_var("S3_ACCESS_KEY", "nasiko");
        std::env::set_var("S3_SECRET_KEY", "nasiko123");
        std::env::set_var("S3_REGION", "us-east-1");
        std::env::set_var(
            "SECRETS_ENCRYPTION_KEY",
            "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=",
        );
        // `oss/server/src/router/a2a_dispatch.rs::orchestrator_stream` builds
        // its `OrchestratorConfig` by reading `OPENAI_API_KEY`/`OPENAI_BASE_URL`
        // straight from process env — NOT from `Config.openai_api_key`/
        // `openai_base_url` (those only reach `nasiko_react_agent::Orchestrator`
        // when a caller wires them through explicitly, which this handler
        // doesn't). Without this, `run_stream_inner` `?`-returns silently on
        // the missing key with no event sent — the SSE stream just ends after
        // its two bookkeeping frames, no error visible anywhere.
        std::env::set_var("OPENAI_API_KEY", "bench-dummy-key");
        std::env::set_var("OPENAI_BASE_URL", mock_llm_base_url);
    }

    Config {
        bind: "127.0.0.1:0".into(),
        bootstrap_token: None,
        shutdown_drain_delay_secs: 0,
        shutdown_grace_secs: 0,
        domain: None,
        delegation_audience: "nasiko-cp-test".to_string(),
        delegation_enabled: true,
        database_url,
        redis_url: redis_url(),
        agent_runtime: "simulated".into(),
        observability_enabled: false,
        tenant_id: None,
        app_base_url: String::new(),
        // Bench is single-tenant: multi-tenant mode off, so the admission gate
        // and headless redirect are both inert.
        multi_tenant_mode: false,
        allow_personal_emails: false,
        nasiko_bff_url: None,
        composio_api_key: None,
        composio_base_url: "https://backend.composio.dev".into(),
        composio_webhook_secret: None,
        mcp_gateway_public_url: None,
        mcp_oauth_redirect_base_url: None,
        composio_callback_base_url: None,
        mcp_session_ttl_seconds: 300,
        mcp_perm_cache_ttl_seconds: 30,
        mcp_manifest_ttl_seconds: 300,
        mcp_toolcount_ttl_seconds: 3600,
        mcp_list_changed_max_streams: 0,
        seed_toolkits: vec![],
        seed_connectors: String::new(),
        builtin_mcp_catalog: false,
        mcp_tool_search_mode: "none".into(),
        mcp_tool_search_tool_limit: 15,
        mcp_tool_search_meta_limit: 10,
        mcp_gateway_instructions: String::new(),
        // This literal is built directly, not through `Config::from_env` — so
        // it bypasses that function's JWT_SECRET-derived fallback (which
        // domain-separates with an `mcp-identity::` prefix; see
        // `Config::from_env`'s own derivation in `nasiko-config`). Set directly to
        // `BENCH_JWT_SECRET`'s own value, unprefixed.
        mcp_identity_signing_key: BENCH_JWT_SECRET.to_string(),
        mcp_upload_max_bytes: 50 * 1024 * 1024,
        mcp_gateway_max_body_bytes: 8 * 1024 * 1024,
        mcp_upload_default_port: 8080,
        mcp_servers_network: "nasiko-mcp-servers-net".into(),
        mcp_upload_max_replicas: 1,
        agent_max_replicas: 1,
        // The bench never builds images; keep the worker serial so it can't
        // compete with the benchmarked request path for runtime threads.
        database_max_connections: 10,
        dashboard_max_concurrent: 10,
        build_concurrency: 1,
        build_push_rate_limit_per_minute: 600,
        // Same reasoning: no MAF runs compete with the benchmarked request path.
        maf_worker_concurrency: 1,
        maf_heartbeat_secs: 20,
        agent_default_memory: "512Mi".into(),
        agent_memory_volume: "nasiko-agent-memory".into(),
        agent_memory_init_image: "alpine:3.21".into(),
        k8s_namespace: "nasiko-bench".into(),
        kubeconfig: None,
        storage_provider: "s3".into(),
        s3_endpoint: s3_ep,
        s3_bucket: "nasiko-bench".into(),
        s3_access_key: "nasiko".into(),
        s3_secret_key: "nasiko123".into(),
        s3_region: "us-east-1".into(),
        assessment_intake_url: None,
        server_proof_key: None,
        secrets_encryption_key: "12345678901234567890123456789012".into(),
        oci_storage_bucket: "nasiko-bench-artifacts".into(),
        agent_image_registry: String::new(),
        agent_registry_username: None,
        agent_registry_password: None,
        agent_registry_host: None,
        seed_image_platform: "linux/amd64".into(),
        agent_image_registry_placeholder: None,
        agent_image_registry_aliases: Vec::new(),
        build_push_token: String::new(),
        agent_jwt_secret: String::new(),
        agent_jwt_algorithm: "HS256".into(),
        injection_proxy_token: String::new(),
        seed_agents: None,
        seed_agent_settings: Default::default(),
        seed_workflows: String::new(),
        tiering_enabled: false,
        tiering_interval_secs: 86400,
        cold_path: String::new(),
        // Dummy but non-empty — ee build_ee_app requires Some(), and a
        // non-empty api_key is also what lets Stage 1 (VectorStore) attempt
        // real calls; Stage 1 is instead kept skipped by seeding fewer agents
        // than `router_shortlist_threshold` below.
        openai_api_key: Some("bench-dummy-key".into()),
        openai_base_url: Some(mock_llm_base_url.to_string()),
        openai_model: "mock-model".into(),
        agent_platform_key_fallback: true,
        decomposer_api_url: None,
        decomposer_api_key: None,
        router_model: "mock-model".into(),
        capability_generator_model: "mock-model".into(),
        mcp_description_model: "mock-model".into(),
        a2a_discovery_url: None,
        otel_endpoint: None,
        otel_protocol: "grpc".into(),
        otel_headers: None,
        otel_service_name: "nasiko-bench".into(),
        otel_sample_ratio: "0.0".into(),
        otel_collector_endpoint: "http://localhost:4318".into(),
        otel_capture_content: false,
        coding_agent_otlp_endpoint: None,
        coding_agent_ingest: Default::default(),
        evals: Default::default(),
        embedding_fallback: Default::default(),
        tempo_url: "http://localhost:3200".into(),
        loki_url: "http://localhost:3100".into(),
        // Off for benches so they never reach out to a provider or to Portkey.
        model_catalog_sync_enabled: false,
        model_pricing_sync_enabled: false,
        flow_max_depth: 5,
        flow_max_fan_out: 20,
        flow_max_tokens: 1_000_000,
        flow_timeout_secs: 120,
        hitl_request_ttl_days: 7,
        device_token_ttl_days: 30,
        device_pairing_ttl_secs: 300,
        device_pairing_max_session_age_secs: 600,
        device_signature_skew_secs: 300,
        push_content: nasiko_config::PushContent::Full,
        hitl_resume_poll_interval_secs: 5,
        hitl_resume_recovery_interval_secs: 10 * 60,
        hitl_resume_lease_minutes: 2,
        hitl_resume_max_attempts: 3,
        hitl_resume_retry_delay_secs: 2,
        coding_agent_idle_ttl_secs: 0,
        coding_agent_turn_lease_secs: 60,
        coding_agent_lease_heartbeat_secs: 20,
        harness_runs: Default::default(),
        sandbox_provider: nasiko_config::SandboxProviderSetting::Docker,
        harness_sessions_enabled: true,
        build_sandbox_smoke: nasiko_config::BuildSandboxSmoke::Off,
        session_idle_grace_secs: 120,
        session_cpu_quiescent_millicores: 20,
        session_reaper_interval_secs: 30,
        agent_open_task_max_age_secs: 3600,
        agent_park_idle_secs: 3600,
        harness_image_prefix: "nasiko/harness-".to_string(),
        hitl_lost_task_retries: 3,
        agent_state_ttl_days: 7,
        agent_state_max_body_bytes: 1_048_576,
        agent_state_rate_limit_per_minute: 600,
        agent_peer_call_rate_limit_per_minute: 300,
        otlp_ingest_rate_limit_per_minute: 6000,
        otlp_ingest_max_body_bytes: 8 * 1024 * 1024,
        agent_state_list_bytes_budget: 8 * 1024 * 1024,
        github_client_id: None,
        github_client_secret: None,
        router_shortlist_threshold: 15,
        router_shortlist_size: 10,
        pacms_history_pool_size: 150,
        savings_factor_refresh_secs: 86_400,
        savings_factor_min_samples: 1_600,
        savings_factor_window_days: 30,
        minimal_code_holdout_pct: 5,
        react_compress_enabled: false,
        react_compress_min_bytes: 2048,
        history_compress_enabled: false,
        history_compress_min_bytes: 2048,
        pacms_budget_low: 500,
        pacms_budget_medium: 1000,
        pacms_budget_high: 5000,
        pacms_history_mandatory_recent: 3,
        context_k_low: 1,
        context_k_medium: 5,
        context_k_high: 20,
        embedding_model: "mock-embedding".into(),
        agent_call_timeout_secs: 600,
        agent_startup_budget_secs: 120,
        github_callback_url: None,
        github_central_callback_url: None,
        docker_agent_network: None,
        oci_registry_host: None,
        git_clone_allowed_hosts: vec![],
        registry_import_allowed_hosts: vec![],
        cors_allowed_origins: vec![],
        preview_base_domain: None,
        // Bench agents are loopback mock servers.
        agent_allow_private_urls: true,
        mcp_private_networks: Vec::new(),
        mcp_extra_ca_bundle: None,
        agent_current_time: true,
        xray_enabled: true,
        oidc_issuer_url: None,
        oidc_client_id: None,
        oidc_client_secret: None,
        oidc_redirect_uri: None,
        oidc_allowed_redirect_origins: vec![],
        oidc_scopes: "openid profile email".into(),
        oidc_provider_label: String::new(),
        oidc_central_callback_url: None,
        admin_username: "admin".into(),
        admin_password: "bench-admin-password".into(),
        container_hours_poll_secs: 60,
        trace_usage_sync_secs: 0,
        trace_usage_overlap_secs: 180,
        trace_usage_max_window_secs: 600,
        trace_usage_batch_size: 8,
    }
}
