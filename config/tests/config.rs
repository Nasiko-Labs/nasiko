/// Tests for nasiko-config `Config::from_env()`.
///
/// All tests manipulate environment variables and must be isolated. We use
/// `#[serial]` from the `serial_test` crate so tests never run in parallel
/// against each other (env vars are process-global state).
use nasiko_config::{Config, SandboxProviderSetting};
use serial_test::serial;

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Minimum set of environment variables required for `Config::from_env()` to
/// succeed. Returns a list of `(key, value)` pairs. Call `set_required_vars`
/// before the test and `unset_required_vars` after.
fn required_vars() -> Vec<(&'static str, &'static str)> {
    vec![
        ("DATABASE_URL", "postgres://test:test@localhost/testdb"),
        ("REDIS_URL", "redis://localhost:6379"),
        ("S3_SECRET_KEY", "test-s3-secret"),
        ("SECRETS_ENCRYPTION_KEY", "test-encryption-key"),
        ("ADMIN_PASSWORD", "test-admin-password"),
    ]
}

fn set_required_vars() {
    for (k, v) in required_vars() {
        // SAFETY: single-threaded due to #[serial]
        unsafe { std::env::set_var(k, v) };
    }
}

fn unset_required_vars() {
    for (k, _) in required_vars() {
        unsafe { std::env::remove_var(k) };
    }
}

/// Unset a list of optional env vars so defaults kick in.
fn unset_vars(keys: &[&str]) {
    for k in keys {
        unsafe { std::env::remove_var(k) };
    }
}

// ─── Basic construction ──────────────────────────────────────────────────────

#[test]
#[serial]
fn from_env_succeeds_with_required_vars() {
    set_required_vars();

    let cfg =
        Config::from_env().expect("Config::from_env() should succeed when required vars are set");

    assert_eq!(cfg.database_url, "postgres://test:test@localhost/testdb");
    assert_eq!(cfg.redis_url, "redis://localhost:6379");
    assert_eq!(cfg.s3_secret_key, "test-s3-secret");
    assert_eq!(cfg.secrets_encryption_key, "test-encryption-key");
    assert_eq!(cfg.admin_password, "test-admin-password");

    unset_required_vars();
}

// ─── Missing required vars return errors ────────────────────────────────────

#[test]
#[serial]
fn missing_database_url_returns_error() {
    set_required_vars();
    unsafe { std::env::remove_var("DATABASE_URL") };

    let result = Config::from_env();
    assert!(
        result.is_err(),
        "Expected error when DATABASE_URL is missing"
    );
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("DATABASE_URL"),
        "Error message should name the missing var: {msg}"
    );

    unset_required_vars();
}

#[test]
#[serial]
fn missing_redis_url_returns_error() {
    set_required_vars();
    unsafe { std::env::remove_var("REDIS_URL") };

    let result = Config::from_env();
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("REDIS_URL"));

    unset_required_vars();
}

#[test]
#[serial]
fn missing_s3_secret_key_returns_error() {
    set_required_vars();
    unsafe { std::env::remove_var("S3_SECRET_KEY") };

    let result = Config::from_env();
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("S3_SECRET_KEY"));

    unset_required_vars();
}

#[test]
#[serial]
fn missing_secrets_encryption_key_returns_error() {
    set_required_vars();
    unsafe { std::env::remove_var("SECRETS_ENCRYPTION_KEY") };

    let result = Config::from_env();
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("SECRETS_ENCRYPTION_KEY")
    );

    unset_required_vars();
}

#[test]
#[serial]
fn missing_admin_password_returns_error() {
    set_required_vars();
    unsafe { std::env::remove_var("ADMIN_PASSWORD") };

    let result = Config::from_env();
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("ADMIN_PASSWORD"));

    unset_required_vars();
}

// ─── Default values for optional fields ─────────────────────────────────────

#[test]
#[serial]
fn optional_fields_use_defaults_when_not_set() {
    set_required_vars();
    // Ensure none of the optional vars are set
    unset_vars(&[
        "CP_BIND",
        "CP_DOMAIN",
        "AGENT_RUNTIME",
        "K8S_NAMESPACE",
        "KUBECONFIG",
        "S3_ENDPOINT",
        "S3_BUCKET",
        "S3_ACCESS_KEY",
        "S3_REGION",
        "OCI_STORAGE_BUCKET",
        "AGENT_IMAGE_REGISTRY",
        "SEED_AGENTS",
        "AGENT_REGISTRY_HOST",
        "SEED_IMAGE_PLATFORM",
        "AGENT_IMAGE_REGISTRY_PLACEHOLDER",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_MODEL",
        "ROUTER_MODEL",
        "CAPABILITY_GENERATOR_MODEL",
        "A2A_DISCOVERY_URL",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_SERVICE_NAME",
        "OTEL_TRACES_SAMPLER_ARG",
        "OTEL_COLLECTOR_ENDPOINT",
        "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT",
        "TEMPO_URL",
        "LOKI_URL",
        "NASIKO_FLOW_MAX_DEPTH",
        "NASIKO_FLOW_MAX_FAN_OUT",
        "NASIKO_FLOW_MAX_TOKENS",
        "NASIKO_FLOW_TIMEOUT_SECS",
        "GITHUB_CLIENT_ID",
        "GITHUB_CLIENT_SECRET",
        "ROUTER_SHORTLIST_THRESHOLD",
        "ROUTER_SHORTLIST_SIZE",
        "EMBEDDING_MODEL",
        "ROUTER_AGENT_TIMEOUT_SECS",
        "AGENT_CALL_TIMEOUT_SECS",
        "GITHUB_CALLBACK_URL",
        "DOCKER_AGENT_NETWORK",
        "OCI_REGISTRY_HOST",
        "CONTAINER_HOURS_POLL_SECS",
        "GIT_CLONE_ALLOWED_HOSTS",
        "REGISTRY_IMPORT_ALLOWED_HOSTS",
        "ADMIN_USERNAME",
        "BUILD_CONCURRENCY",
        "MAF_WORKER_CONCURRENCY",
        "MAF_HEARTBEAT_SECS",
    ]);

    let cfg = Config::from_env().expect("Config::from_env() should succeed with all defaults");

    assert_eq!(cfg.bind, "0.0.0.0:8080");
    assert_eq!(cfg.domain, None);
    assert_eq!(cfg.agent_runtime, "local");
    assert_eq!(cfg.k8s_namespace, "nasiko-agents");
    assert_eq!(cfg.kubeconfig, None);
    assert_eq!(cfg.s3_endpoint, "http://localhost:9000");
    assert_eq!(cfg.s3_bucket, "nasiko");
    assert_eq!(cfg.s3_access_key, "nasiko");
    assert_eq!(cfg.s3_region, "us-east-1");
    assert_eq!(cfg.oci_storage_bucket, "nasiko-artifacts");
    assert_eq!(cfg.agent_image_registry, "");
    assert_eq!(cfg.seed_agents, None);
    assert_eq!(cfg.openai_api_key, None);
    assert_eq!(cfg.openai_base_url, None);
    // Blank task models let the LLM router pick its provider's default.
    assert_eq!(cfg.openai_model, "");
    assert_eq!(cfg.router_model, "");
    assert_eq!(cfg.capability_generator_model, "");
    assert_eq!(cfg.a2a_discovery_url, None);
    assert_eq!(cfg.otel_endpoint, None);
    assert_eq!(cfg.otel_protocol, "grpc");
    assert_eq!(cfg.otel_headers, None);
    assert_eq!(cfg.otel_service_name, "nasiko-cp");
    assert_eq!(cfg.otel_sample_ratio, "1.0");
    // Must stay on the gRPC port while `otel_protocol` defaults to grpc — the two
    // are injected into agents as a pair.
    assert_eq!(cfg.otel_collector_endpoint, "http://otel-collector:4317");
    assert_eq!(cfg.otel_protocol, "grpc");
    assert!(cfg.otel_capture_content);
    // Both default to empty, and that emptiness is load-bearing: `observability_enabled`
    // is derived from `TEMPO_URL` being set and non-empty, so an in-cluster DNS default
    // here would make every deployment claim a Tempo it may not have. The old
    // svc.cluster.local defaults were dropped in 9022f1d3; this assertion had not
    // caught up.
    assert_eq!(cfg.tempo_url, "");
    assert_eq!(cfg.loki_url, "");
    assert!(!cfg.observability_enabled);
    assert_eq!(cfg.flow_max_depth, 5);
    assert_eq!(cfg.flow_max_fan_out, 20);
    assert_eq!(cfg.flow_max_tokens, 100_000);
    assert_eq!(cfg.flow_timeout_secs, 600);
    assert_eq!(cfg.github_client_id, None);
    assert_eq!(cfg.github_client_secret, None);
    assert_eq!(cfg.router_shortlist_threshold, 15);
    assert_eq!(cfg.router_shortlist_size, 10);
    assert_eq!(cfg.embedding_model, "text-embedding-3-small");
    assert_eq!(cfg.agent_call_timeout_secs, 600);
    assert_eq!(cfg.github_callback_url, None);
    assert_eq!(cfg.docker_agent_network, None);
    assert_eq!(cfg.oci_registry_host, None);
    assert_eq!(cfg.container_hours_poll_secs, 60);
    assert_eq!(cfg.admin_username, "admin");
    // Concurrent by default: shipping 1 here would mean every deployment keeps
    // queuing builds serially until someone discovers the env var.
    assert_eq!(cfg.build_concurrency, 4);
    // Same reasoning for MAF runs.
    assert_eq!(cfg.maf_worker_concurrency, 4);
    assert_eq!(cfg.maf_heartbeat_secs, 20);

    // git_clone_allowed_hosts has a hardcoded default
    assert!(
        cfg.git_clone_allowed_hosts
            .contains(&"github.com".to_string())
    );
    assert!(
        cfg.git_clone_allowed_hosts
            .contains(&"gitlab.com".to_string())
    );
    assert!(
        cfg.git_clone_allowed_hosts
            .contains(&"bitbucket.org".to_string())
    );

    // registry_import_allowed_hosts defaults to empty
    assert!(cfg.registry_import_allowed_hosts.is_empty());

    unset_required_vars();
}

// ─── Boolean env var parsing ─────────────────────────────────────────────────

#[test]
#[serial]
fn otel_capture_content_true_when_set_to_true() {
    set_required_vars();
    unsafe { std::env::set_var("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT", "true") };

    let cfg = Config::from_env().unwrap();
    assert!(cfg.otel_capture_content);

    unsafe { std::env::remove_var("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT") };
    unset_required_vars();
}

#[test]
#[serial]
fn otel_capture_content_false_when_set_to_false() {
    set_required_vars();
    unsafe {
        std::env::set_var(
            "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT",
            "false",
        )
    };

    let cfg = Config::from_env().unwrap();
    assert!(!cfg.otel_capture_content);

    unsafe { std::env::remove_var("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT") };
    unset_required_vars();
}

#[test]
#[serial]
fn otel_capture_content_false_when_set_to_1() {
    // The config only checks `v == "true"` — "1" does NOT enable it.
    set_required_vars();
    unsafe { std::env::set_var("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT", "1") };

    let cfg = Config::from_env().unwrap();
    assert!(
        !cfg.otel_capture_content,
        "\"1\" should not be treated as true by Config"
    );

    unsafe { std::env::remove_var("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT") };
    unset_required_vars();
}

// ─── Numeric field parsing ────────────────────────────────────────────────────

#[test]
#[serial]
fn router_shortlist_threshold_is_parsed_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("ROUTER_SHORTLIST_THRESHOLD", "42") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.router_shortlist_threshold, 42);

    unsafe { std::env::remove_var("ROUTER_SHORTLIST_THRESHOLD") };
    unset_required_vars();
}

#[test]
#[serial]
fn router_shortlist_size_is_parsed_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("ROUTER_SHORTLIST_SIZE", "5") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.router_shortlist_size, 5);

    unsafe { std::env::remove_var("ROUTER_SHORTLIST_SIZE") };
    unset_required_vars();
}

#[test]
#[serial]
fn build_concurrency_is_parsed_and_clamped() {
    set_required_vars();

    for (env_value, expected) in [("2", 2), ("1", 1), ("0", 1), ("64", 64), ("1000", 256)] {
        unsafe { std::env::set_var("BUILD_CONCURRENCY", env_value) };
        let cfg = Config::from_env().unwrap();
        assert_eq!(
            cfg.build_concurrency, expected,
            "BUILD_CONCURRENCY={env_value} should resolve to {expected}"
        );
    }

    unsafe { std::env::remove_var("BUILD_CONCURRENCY") };
    unset_required_vars();
}

const AGENT_STATE_KEYS: [&str; 4] = [
    "AGENT_STATE_TTL_DAYS",
    "AGENT_STATE_MAX_BODY_BYTES",
    "AGENT_STATE_RATE_LIMIT_PER_MINUTE",
    "AGENT_STATE_LIST_BYTES_BUDGET",
];

#[test]
#[serial]
fn agent_state_limits_default_when_unset() {
    set_required_vars();
    unset_vars(&AGENT_STATE_KEYS);

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.agent_state_ttl_days, 7);
    assert_eq!(cfg.agent_state_max_body_bytes, 1_048_576);
    assert_eq!(cfg.agent_state_rate_limit_per_minute, 1200);
    assert_eq!(cfg.agent_state_list_bytes_budget, 8 * 1024 * 1024);

    unset_required_vars();
}

#[test]
#[serial]
fn agent_state_limits_are_parsed_and_clamped() {
    set_required_vars();
    unset_vars(&AGENT_STATE_KEYS);

    // A zero TTL would expire every row as it is written, and a zero limit would
    // refuse every request, so both resolve to the smallest usable value.
    for (env_value, expected_ttl_days) in [("30", 30), ("1", 1), ("0", 1), ("-3", 1), ("9999", 365)]
    {
        unsafe { std::env::set_var("AGENT_STATE_TTL_DAYS", env_value) };
        let cfg = Config::from_env().unwrap();
        assert_eq!(
            cfg.agent_state_ttl_days, expected_ttl_days,
            "AGENT_STATE_TTL_DAYS={env_value} should resolve to {expected_ttl_days}"
        );
    }

    unsafe {
        std::env::set_var("AGENT_STATE_MAX_BODY_BYTES", "0");
        std::env::set_var("AGENT_STATE_RATE_LIMIT_PER_MINUTE", "0");
        std::env::set_var("AGENT_STATE_LIST_BYTES_BUDGET", "0");
    }
    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.agent_state_max_body_bytes, 1);
    assert_eq!(cfg.agent_state_rate_limit_per_minute, 1);
    assert_eq!(cfg.agent_state_list_bytes_budget, 1);

    unsafe {
        std::env::set_var("AGENT_STATE_MAX_BODY_BYTES", "2048");
        std::env::set_var("AGENT_STATE_RATE_LIMIT_PER_MINUTE", "5");
        std::env::set_var("AGENT_STATE_LIST_BYTES_BUDGET", "4096");
    }
    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.agent_state_max_body_bytes, 2048);
    assert_eq!(cfg.agent_state_rate_limit_per_minute, 5);
    assert_eq!(cfg.agent_state_list_bytes_budget, 4096);

    unset_vars(&AGENT_STATE_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn maf_worker_concurrency_is_parsed_and_clamped() {
    set_required_vars();

    for (env_value, expected) in [("8", 8), ("1", 1), ("0", 1), ("1000", 32)] {
        unsafe { std::env::set_var("MAF_WORKER_CONCURRENCY", env_value) };
        let cfg = Config::from_env().unwrap();
        assert_eq!(
            cfg.maf_worker_concurrency, expected,
            "MAF_WORKER_CONCURRENCY={env_value} should resolve to {expected}"
        );
    }

    unsafe { std::env::remove_var("MAF_WORKER_CONCURRENCY") };
    unset_required_vars();
}

#[test]
#[serial]
fn maf_heartbeat_secs_is_parsed_and_clamped() {
    set_required_vars();

    for (env_value, expected) in [("30", 30), ("5", 5), ("1", 5), ("1000", 120)] {
        unsafe { std::env::set_var("MAF_HEARTBEAT_SECS", env_value) };
        let cfg = Config::from_env().unwrap();
        assert_eq!(
            cfg.maf_heartbeat_secs, expected,
            "MAF_HEARTBEAT_SECS={env_value} should resolve to {expected}"
        );
    }

    unsafe { std::env::remove_var("MAF_HEARTBEAT_SECS") };
    unset_required_vars();
}

#[test]
#[serial]
fn flow_max_depth_is_parsed_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("NASIKO_FLOW_MAX_DEPTH", "10") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.flow_max_depth, 10);

    unsafe { std::env::remove_var("NASIKO_FLOW_MAX_DEPTH") };
    unset_required_vars();
}

#[test]
#[serial]
fn flow_max_tokens_is_parsed_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("NASIKO_FLOW_MAX_TOKENS", "999999") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.flow_max_tokens, 999_999);

    unsafe { std::env::remove_var("NASIKO_FLOW_MAX_TOKENS") };
    unset_required_vars();
}

#[test]
#[serial]
fn agent_call_timeout_secs_is_parsed_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("AGENT_CALL_TIMEOUT_SECS", "120") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.agent_call_timeout_secs, 120);

    unsafe { std::env::remove_var("AGENT_CALL_TIMEOUT_SECS") };
    unset_required_vars();
}

/// The pre-rename name still works: deployments that set it keep their value
/// rather than silently reverting to the default.
#[test]
#[serial]
fn agent_call_timeout_secs_falls_back_to_the_legacy_env_name() {
    set_required_vars();
    unsafe { std::env::set_var("ROUTER_AGENT_TIMEOUT_SECS", "90") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.agent_call_timeout_secs, 90);

    unsafe { std::env::remove_var("ROUTER_AGENT_TIMEOUT_SECS") };
    unset_required_vars();
}

/// The new name wins when both are set.
#[test]
#[serial]
fn agent_call_timeout_secs_prefers_the_current_env_name() {
    set_required_vars();
    unsafe { std::env::set_var("AGENT_CALL_TIMEOUT_SECS", "120") };
    unsafe { std::env::set_var("ROUTER_AGENT_TIMEOUT_SECS", "90") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.agent_call_timeout_secs, 120);

    unsafe { std::env::remove_var("AGENT_CALL_TIMEOUT_SECS") };
    unsafe { std::env::remove_var("ROUTER_AGENT_TIMEOUT_SECS") };
    unset_required_vars();
}

#[test]
#[serial]
fn invalid_numeric_env_var_falls_back_to_default() {
    set_required_vars();
    unsafe { std::env::set_var("ROUTER_SHORTLIST_THRESHOLD", "not-a-number") };

    let cfg = Config::from_env().unwrap();
    // Falls back to default of 15
    assert_eq!(cfg.router_shortlist_threshold, 15);

    unsafe { std::env::remove_var("ROUTER_SHORTLIST_THRESHOLD") };
    unset_required_vars();
}

// ─── Optional string fields ───────────────────────────────────────────────────

#[test]
#[serial]
fn seed_agents_is_read_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("SEED_AGENTS", "agent1:latest agent2:latest") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(
        cfg.seed_agents,
        Some("agent1:latest agent2:latest".to_string())
    );

    unsafe { std::env::remove_var("SEED_AGENTS") };
    unset_required_vars();
}

#[test]
#[serial]
fn agent_registry_host_is_trimmed_and_blank_means_docker_hub() {
    set_required_vars();
    unsafe { std::env::set_var("AGENT_REGISTRY_HOST", " ghcr.io ") };
    assert_eq!(
        Config::from_env().unwrap().agent_registry_host,
        Some("ghcr.io".to_string())
    );

    unsafe { std::env::set_var("AGENT_REGISTRY_HOST", "  ") };
    assert_eq!(Config::from_env().unwrap().agent_registry_host, None);

    unsafe { std::env::remove_var("AGENT_REGISTRY_HOST") };
    unset_required_vars();
}

#[test]
#[serial]
fn agent_image_registry_placeholder_is_trimmed_and_blank_means_unset() {
    set_required_vars();
    assert_eq!(
        Config::from_env().unwrap().agent_image_registry_placeholder,
        None
    );

    unsafe {
        std::env::set_var(
            "AGENT_IMAGE_REGISTRY_PLACEHOLDER",
            " nasiko.pending.nip.io ",
        )
    };
    assert_eq!(
        Config::from_env().unwrap().agent_image_registry_placeholder,
        Some("nasiko.pending.nip.io".to_string())
    );

    unsafe { std::env::set_var("AGENT_IMAGE_REGISTRY_PLACEHOLDER", "  ") };
    assert_eq!(
        Config::from_env().unwrap().agent_image_registry_placeholder,
        None
    );

    unsafe { std::env::remove_var("AGENT_IMAGE_REGISTRY_PLACEHOLDER") };
    unset_required_vars();
}

#[test]
#[serial]
fn seed_image_platform_defaults_to_linux_amd64() {
    set_required_vars();
    assert_eq!(
        Config::from_env().unwrap().seed_image_platform,
        "linux/amd64"
    );

    unsafe { std::env::set_var("SEED_IMAGE_PLATFORM", "linux/arm64") };
    assert_eq!(
        Config::from_env().unwrap().seed_image_platform,
        "linux/arm64"
    );

    unsafe { std::env::remove_var("SEED_IMAGE_PLATFORM") };
    unset_required_vars();
}

#[test]
#[serial]
fn openai_api_key_is_read_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("OPENAI_API_KEY", "sk-test-key") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.openai_api_key, Some("sk-test-key".to_string()));

    unsafe { std::env::remove_var("OPENAI_API_KEY") };
    unset_required_vars();
}

/// An install with no platform key writes `OPENAI_API_KEY: ""` over the Secret's
/// earlier value; blank must read as no key, not as a key to send.
#[test]
#[serial]
fn a_blank_openai_api_key_is_no_key() {
    set_required_vars();
    for blank in ["", "  "] {
        unsafe { std::env::set_var("OPENAI_API_KEY", blank) };
        assert_eq!(
            Config::from_env().unwrap().openai_api_key,
            None,
            "{blank:?}"
        );
    }

    unsafe { std::env::remove_var("OPENAI_API_KEY") };
    unset_required_vars();
}

#[test]
#[serial]
fn cp_domain_is_read_from_env() {
    set_required_vars();
    unsafe { std::env::set_var("CP_DOMAIN", "example.app.nasiko.com") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.domain, Some("example.app.nasiko.com".to_string()));

    unsafe { std::env::remove_var("CP_DOMAIN") };
    unset_required_vars();
}

// ─── Vec<String> fields ──────────────────────────────────────────────────────

#[test]
#[serial]
fn git_clone_allowed_hosts_parses_comma_separated_list() {
    set_required_vars();
    unsafe {
        std::env::set_var(
            "GIT_CLONE_ALLOWED_HOSTS",
            "github.com, internal.corp.dev , bitbucket.org",
        )
    };

    let cfg = Config::from_env().unwrap();
    assert_eq!(
        cfg.git_clone_allowed_hosts,
        vec![
            "github.com".to_string(),
            "internal.corp.dev".to_string(),
            "bitbucket.org".to_string(),
        ]
    );

    unsafe { std::env::remove_var("GIT_CLONE_ALLOWED_HOSTS") };
    unset_required_vars();
}

#[test]
#[serial]
fn registry_import_allowed_hosts_parses_comma_separated_list() {
    set_required_vars();
    unsafe {
        std::env::set_var(
            "REGISTRY_IMPORT_ALLOWED_HOSTS",
            "ghcr.io,quay.io,registry.nasiko.com",
        )
    };

    let cfg = Config::from_env().unwrap();
    assert_eq!(
        cfg.registry_import_allowed_hosts,
        vec![
            "ghcr.io".to_string(),
            "quay.io".to_string(),
            "registry.nasiko.com".to_string(),
        ]
    );

    unsafe { std::env::remove_var("REGISTRY_IMPORT_ALLOWED_HOSTS") };
    unset_required_vars();
}

#[test]
#[serial]
fn registry_import_allowed_hosts_empty_when_not_set() {
    set_required_vars();
    unsafe { std::env::remove_var("REGISTRY_IMPORT_ALLOWED_HOSTS") };

    let cfg = Config::from_env().unwrap();
    assert!(cfg.registry_import_allowed_hosts.is_empty());

    unset_required_vars();
}

// ─── Empty-string filtering for optional fields ──────────────────────────────

#[test]
#[serial]
fn docker_agent_network_is_none_when_set_to_empty_string() {
    set_required_vars();
    unsafe { std::env::set_var("DOCKER_AGENT_NETWORK", "") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(
        cfg.docker_agent_network, None,
        "Empty DOCKER_AGENT_NETWORK should be treated as None"
    );

    unsafe { std::env::remove_var("DOCKER_AGENT_NETWORK") };
    unset_required_vars();
}

#[test]
#[serial]
fn docker_agent_network_is_some_when_set_to_nonempty_string() {
    set_required_vars();
    unsafe { std::env::set_var("DOCKER_AGENT_NETWORK", "nasiko-cloud-rs_default") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(
        cfg.docker_agent_network,
        Some("nasiko-cloud-rs_default".to_string())
    );

    unsafe { std::env::remove_var("DOCKER_AGENT_NETWORK") };
    unset_required_vars();
}

#[test]
#[serial]
fn kubeconfig_is_none_when_set_to_empty_string() {
    set_required_vars();
    unsafe { std::env::set_var("KUBECONFIG", "") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(
        cfg.kubeconfig, None,
        "Empty KUBECONFIG should be treated as None"
    );

    unsafe { std::env::remove_var("KUBECONFIG") };
    unset_required_vars();
}

#[test]
#[serial]
fn oci_registry_host_is_none_when_set_to_empty_string() {
    set_required_vars();
    unsafe { std::env::set_var("OCI_REGISTRY_HOST", "") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.oci_registry_host, None);

    unsafe { std::env::remove_var("OCI_REGISTRY_HOST") };
    unset_required_vars();
}

#[test]
#[serial]
fn oci_registry_host_is_some_when_set() {
    set_required_vars();
    unsafe { std::env::set_var("OCI_REGISTRY_HOST", "localhost:8443") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.oci_registry_host, Some("localhost:8443".to_string()));

    unsafe { std::env::remove_var("OCI_REGISTRY_HOST") };
    unset_required_vars();
}

// ─── Override defaults ───────────────────────────────────────────────────────

#[test]
#[serial]
fn bind_address_can_be_overridden() {
    set_required_vars();
    unsafe { std::env::set_var("CP_BIND", "127.0.0.1:9090") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.bind, "127.0.0.1:9090");

    unsafe { std::env::remove_var("CP_BIND") };
    unset_required_vars();
}

#[test]
#[serial]
fn admin_username_default_is_admin() {
    set_required_vars();
    unsafe { std::env::remove_var("ADMIN_USERNAME") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.admin_username, "admin");

    unset_required_vars();
}

#[test]
#[serial]
fn admin_username_can_be_overridden() {
    set_required_vars();
    unsafe { std::env::set_var("ADMIN_USERNAME", "superadmin") };

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.admin_username, "superadmin");

    unsafe { std::env::remove_var("ADMIN_USERNAME") };
    unset_required_vars();
}

const SESSION_KEYS: [&str; 7] = [
    "SANDBOX_PROVIDER",
    "SESSION_IDLE_GRACE_SECS",
    "SESSION_CPU_QUIESCENT_MILLICORES",
    "SESSION_REAPER_INTERVAL_SECS",
    "HARNESS_IMAGE_PREFIX",
    "CODING_AGENT_IDLE_TTL_SECS",
    "AGENT_PARK_IDLE_SECS",
];

#[test]
#[serial]
fn sandbox_and_reaper_keys_default_when_unset() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);

    let cfg = Config::from_env().unwrap();
    assert_eq!(cfg.sandbox_provider, SandboxProviderSetting::Docker);
    assert_eq!(cfg.session_idle_grace_secs, 120);
    assert_eq!(cfg.session_cpu_quiescent_millicores, 20);
    assert_eq!(cfg.session_reaper_interval_secs, 30);
    assert_eq!(cfg.harness_image_prefix, "nasiko/harness-");
    assert_eq!(cfg.coding_agent_idle_ttl_secs, 900);

    unset_required_vars();
}

#[test]
#[serial]
fn sandbox_provider_is_read_from_env_and_unknown_fails_startup() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);

    unsafe { std::env::set_var("SANDBOX_PROVIDER", " Harness-Agent ") };
    assert_eq!(
        Config::from_env().unwrap().sandbox_provider,
        SandboxProviderSetting::HarnessAgent
    );

    unsafe { std::env::set_var("SANDBOX_PROVIDER", "firecracker") };
    let err = Config::from_env().unwrap_err().to_string();
    assert!(err.contains("SANDBOX_PROVIDER") && err.contains("docker, pod, harness-agent"));

    unsafe { std::env::set_var("SANDBOX_PROVIDER", "shared-pod") };
    let err = Config::from_env().unwrap_err().to_string();
    assert!(err.contains("SANDBOX_PROVIDER") && err.contains("was retired"));

    unset_vars(&SESSION_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn session_reaper_interval_is_clamped() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);

    for (env_value, expected) in [("45", 45), ("1", 5), ("0", 5), ("100000", 600)] {
        unsafe { std::env::set_var("SESSION_REAPER_INTERVAL_SECS", env_value) };
        assert_eq!(
            Config::from_env().unwrap().session_reaper_interval_secs,
            expected,
            "SESSION_REAPER_INTERVAL_SECS={env_value}"
        );
    }

    unset_vars(&SESSION_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn idle_ttl_below_grace_fails_startup_but_zero_or_larger_passes() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);
    unsafe { std::env::set_var("SESSION_IDLE_GRACE_SECS", "120") };

    unsafe { std::env::set_var("CODING_AGENT_IDLE_TTL_SECS", "60") };
    let err = Config::from_env().unwrap_err().to_string();
    assert!(err.contains("CODING_AGENT_IDLE_TTL_SECS") && err.contains("SESSION_IDLE_GRACE_SECS"));

    for ok in ["0", "120", "900"] {
        unsafe { std::env::set_var("CODING_AGENT_IDLE_TTL_SECS", ok) };
        assert!(Config::from_env().is_ok(), "TTL={ok} should pass");
    }

    unset_vars(&SESSION_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn lease_heartbeat_must_fit_twice_in_the_lease() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);
    unsafe { std::env::set_var("CODING_AGENT_TURN_LEASE_SECS", "60") };

    for bad in ["0", "31", "60"] {
        unsafe { std::env::set_var("CODING_AGENT_LEASE_HEARTBEAT_SECS", bad) };
        let err = Config::from_env().unwrap_err().to_string();
        assert!(
            err.contains("CODING_AGENT_LEASE_HEARTBEAT_SECS")
                && err.contains("CODING_AGENT_TURN_LEASE_SECS"),
            "heartbeat={bad}: {err}"
        );
    }
    for ok in ["1", "20", "30"] {
        unsafe { std::env::set_var("CODING_AGENT_LEASE_HEARTBEAT_SECS", ok) };
        assert!(Config::from_env().is_ok(), "heartbeat={ok} should pass");
    }

    unsafe {
        std::env::remove_var("CODING_AGENT_TURN_LEASE_SECS");
        std::env::remove_var("CODING_AGENT_LEASE_HEARTBEAT_SECS");
    }
    unset_vars(&SESSION_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn the_agent_park_window_defaults_to_an_hour_is_off_at_zero_and_must_cover_one_call() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);

    assert_eq!(Config::from_env().unwrap().agent_park_idle_secs, 3600);

    // Unset, it rises with a long call timeout instead of failing startup: 3600 s of call, 60 s
    // of stamp throttle and one 30 s reaper interval.
    unsafe { std::env::set_var("AGENT_CALL_TIMEOUT_SECS", "3600") };
    assert_eq!(Config::from_env().unwrap().agent_park_idle_secs, 3690);
    unsafe { std::env::remove_var("AGENT_CALL_TIMEOUT_SECS") };

    // 600 s of call + 60 s of throttle + 30 s of interval.
    unsafe { std::env::set_var("AGENT_PARK_IDLE_SECS", "689") };
    let err = Config::from_env().unwrap_err().to_string();
    assert!(err.contains("AGENT_PARK_IDLE_SECS") && err.contains("AGENT_CALL_TIMEOUT_SECS"));

    unsafe { std::env::set_var("AGENT_PARK_IDLE_SECS", "690") };
    assert_eq!(Config::from_env().unwrap().agent_park_idle_secs, 690);

    // 0 is the one switch that turns agent parking off; the floor does not apply to it.
    unsafe { std::env::set_var("AGENT_PARK_IDLE_SECS", "0") };
    let off = Config::from_env().unwrap();
    assert_eq!(off.agent_park_idle_secs, 0);
    assert!(!off.parks_agents());
    // Session suspension is a separate switch: off here, agent parking stays on.
    unsafe {
        std::env::remove_var("AGENT_PARK_IDLE_SECS");
        std::env::set_var("CODING_AGENT_IDLE_TTL_SECS", "0");
    }
    assert!(Config::from_env().unwrap().parks_agents());

    unset_vars(&SESSION_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn agent_call_timeout_must_not_outlive_the_session_token() {
    set_required_vars();
    unset_vars(&SESSION_KEYS);

    unsafe { std::env::set_var("AGENT_CALL_TIMEOUT_SECS", "3601") };
    let err = Config::from_env().unwrap_err().to_string();
    assert!(err.contains("AGENT_CALL_TIMEOUT_SECS") && err.contains("SESSION_TOKEN_TTL_SECS"));

    for ok in ["600", "3600"] {
        unsafe { std::env::set_var("AGENT_CALL_TIMEOUT_SECS", ok) };
        assert!(Config::from_env().is_ok(), "timeout={ok} should pass");
    }

    unsafe { std::env::remove_var("AGENT_CALL_TIMEOUT_SECS") };
    unset_vars(&SESSION_KEYS);
    unset_required_vars();
}

#[test]
#[serial]
fn agent_peer_call_rate_limit_defaults_and_clamps() {
    set_required_vars();
    unset_vars(&["AGENT_PEER_CALL_RATE_LIMIT_PER_MINUTE"]);
    assert_eq!(
        Config::from_env()
            .unwrap()
            .agent_peer_call_rate_limit_per_minute,
        300
    );

    for (env_value, expected) in [("5", 5), ("0", 1), ("-2", 300), ("99999", 10_000)] {
        unsafe { std::env::set_var("AGENT_PEER_CALL_RATE_LIMIT_PER_MINUTE", env_value) };
        assert_eq!(
            Config::from_env()
                .unwrap()
                .agent_peer_call_rate_limit_per_minute,
            expected,
            "AGENT_PEER_CALL_RATE_LIMIT_PER_MINUTE={env_value}"
        );
    }

    unset_vars(&["AGENT_PEER_CALL_RATE_LIMIT_PER_MINUTE"]);
    unset_required_vars();
}
