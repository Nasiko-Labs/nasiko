use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default)]
    pub clusters: std::collections::HashMap<String, ClusterEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_url: Option<String>,
    /// The account a registry publishing token belongs to. The registry checks
    /// it against the token, the way `docker login -u` is checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_username: Option<String>,
    /// A publishing token for the registry at `registry_url` — and only that
    /// one. Changing `registry_url` clears it, since a token issued by one
    /// registry must never be sent to another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterEntry {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

fn config_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".nasiko")
        .join("config.json")
}

pub fn load() -> Result<Config> {
    let path = config_path();
    if !path.exists() {
        return Ok(Config::default());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&content).map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid JSON ({e}) — fix or delete it, then run: {} connect <url>",
            path.display(),
            crate::commands::local_agents::cli_name()
        )
    })
}

pub fn save(config: &Config) -> Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        // Restrict the ~/.nasiko/ directory so other local users cannot list it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let content = serde_json::to_string_pretty(config)?;
    std::fs::write(&path, &content)?;
    // Restrict to owner-only: the file contains a raw JWT token.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// The control plane a fresh install talks to until another is connected, baked in at build
/// time from `NASIKO_CLOUD_URL`. The published release sets it to the hosted Free plane
/// (`just release-cli-oss`); a build from source leaves it unset, so that binary points at
/// nothing until `connect`. `NASIKO_CLOUD_URL` at run time overrides it either way.
const BUILT_IN_CLOUD_URL: Option<&str> = option_env!("NASIKO_CLOUD_URL");

/// The name the default control plane is saved under.
pub const DEFAULT_CLOUD_NAME: &str = "nasiko";

static DEFAULT_CLOUD_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Lets [`active_cluster`] fall back to the default control plane, when there is one. The
/// `nasiko` binary turns it on at startup; a CLI built on this library (an admin CLI, say)
/// leaves it off and keeps the "no active cluster" error.
pub fn enable_default_cloud() {
    DEFAULT_CLOUD_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `NASIKO_CLOUD_URL` from the environment, else the one built in; `None` when neither is set.
fn default_cloud_url() -> Option<String> {
    let runtime = std::env::var("NASIKO_CLOUD_URL").ok();
    [runtime.as_deref(), BUILT_IN_CLOUD_URL]
        .into_iter()
        .flatten()
        .map(|url| url.trim().trim_end_matches('/'))
        .find(|url| !url.is_empty())
        .map(str::to_string)
}

/// Get the active cluster entry.
///
/// With [`enable_default_cloud`] and a default control plane, a config with no control plane
/// at all — a fresh install — is pointed at the default and saved, so the first command works
/// without a `connect`. Once any control plane is saved, nothing is chosen on the user's behalf.
pub fn active_cluster() -> Result<(String, ClusterEntry)> {
    let mut config = load()?;
    if config.active.is_none()
        && config.clusters.is_empty()
        && DEFAULT_CLOUD_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
        && let Some(url) = default_cloud_url()
    {
        connect(DEFAULT_CLOUD_NAME, &url)?;
        config = load()?;
    }
    let name = config.active.ok_or_else(|| {
        // One plain line: callers wrap this error into their own messages and some print it to
        // stdout, so it must carry no line breaks or color codes. No `up` hint either: the error
        // is shared with `nasiko-ee`, which has no `up`.
        anyhow::anyhow!(
            "no active cluster; run: {} connect <url>",
            crate::commands::local_agents::cli_name()
        )
    })?;
    let entry = config
        .clusters
        .get(&name)
        .ok_or_else(|| missing_active_cluster(&name))?
        .clone();
    Ok((name, entry))
}

/// Get the active cluster's base URL.
pub fn active_url() -> Result<String> {
    let (_, entry) = active_cluster()?;
    Ok(entry.url)
}

/// Whether `endpoint` is on the active control plane, the only place its token may go: the same
/// scheme, host and port, at or under its path. A text-prefix test is not enough:
/// `https://cp.example.com.evil.tld/` and `https://cp.example.com@evil.tld/` both begin with
/// `https://cp.example.com`.
pub fn is_active_server(endpoint: &str) -> bool {
    active_url()
        .ok()
        .is_some_and(|base| same_server(endpoint, &base))
}

fn same_server(endpoint: &str, base: &str) -> bool {
    use ureq::http::Uri;
    // Scheme, host and port; none for a URL with credentials in it (`user@host`), whose real host
    // is easy to misread.
    fn origin(uri: &Uri) -> Option<(String, String, u16)> {
        let authority = uri.authority()?;
        if authority.as_str().contains('@') {
            return None;
        }
        let scheme = uri.scheme_str()?.to_ascii_lowercase();
        let port = match (uri.port_u16(), scheme.as_str()) {
            (Some(port), _) => port,
            (None, "https") => 443,
            (None, "http") => 80,
            _ => return None,
        };
        Some((scheme, authority.host().to_ascii_lowercase(), port))
    }
    let (Ok(endpoint), Ok(base)) = (endpoint.parse::<Uri>(), base.parse::<Uri>()) else {
        return false;
    };
    match (origin(&endpoint), origin(&base)) {
        (Some(e), Some(b)) if e == b => {}
        _ => return false,
    }
    let base_path = base.path().trim_end_matches('/');
    let path = endpoint.path();
    base_path.is_empty() || path == base_path || path.starts_with(&format!("{base_path}/"))
}

/// Get the active cluster's token (if logged in).
pub fn active_token() -> Result<Option<String>> {
    let (_, entry) = active_cluster()?;
    Ok(entry.token)
}

/// Decode the `exp` claim (unix seconds) from a JWT without verifying its
/// signature. Returns None for tokens that aren't parseable JWTs — callers
/// must treat that as "unknown", not "valid".
pub fn token_expiry(token: &str) -> Option<i64> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("exp")?.as_i64()
}

/// The JWT's `sub` claim — the caller's own user id. Decoded locally (same
/// approach as `token_expiry`), so callers needing "is this mine?" (e.g.
/// `agents ps` splitting owned vs shared) don't need an extra round-trip.
pub fn token_subject(token: &str) -> Option<String> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("sub")?.as_str().map(str::to_string)
}

/// Whether a stored JWT is already expired. None when the token's expiry
/// can't be determined locally (not a JWT, or no `exp` claim).
pub fn token_expired(token: &str) -> Option<bool> {
    let exp = token_expiry(token)?;
    Some(exp <= chrono::Utc::now().timestamp())
}

/// The name `connect <url>` gives a control plane when none is passed: the URL's host up to
/// its first dot (`cp` for `https://cp.example.com`). Public so a CLI built on this one names
/// a control plane the same way.
pub fn cluster_name_from_url(url: &str) -> String {
    url.replace("https://", "")
        .replace("http://", "")
        .split('.')
        .next()
        .unwrap_or("cluster")
        .to_string()
}

/// Refuses a name derived from a URL when it is already saved for another control plane
/// (`cp.prod.example.com` and `cp.staging.example.com` both derive `cp`), so `connect <url>`
/// never silently replaces one. `existing` is what is saved under the name, as a URL or a
/// bare host; reconnecting to the same control plane is fine.
pub fn refuse_derived_name_clash(derived: &str, url: &str, existing: Option<&str>) -> Result<()> {
    match existing {
        Some(existing) if control_plane_key(existing) != control_plane_key(url) => bail!(
            "'{derived}' is already saved for {existing}; choose a name for {url}: {} connect {url} --name <name>",
            crate::commands::local_agents::cli_name()
        ),
        _ => Ok(()),
    }
}

/// A control-plane address compared the way a saved login is (exactly, but for a trailing
/// slash), except that `https://`, the default scheme, may be left out — as some CLIs built on
/// this one store it. `http://` is kept: it is a different address.
fn control_plane_key(address: &str) -> &str {
    let address = address.trim();
    address
        .strip_prefix("https://")
        .unwrap_or(address)
        .trim_end_matches('/')
}

/// Whether two user ids name the same user. Ids are UUIDs, written as the token has them or in
/// canonical form, so they are compared as UUIDs; anything else is compared as written.
pub fn same_principal(left: &str, right: &str) -> bool {
    match (uuid::Uuid::parse_str(left), uuid::Uuid::parse_str(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Add or update a cluster and set it as active.
///
/// Preserves the existing username/token when reconnecting to the same name
/// *and* URL — otherwise a re-run of `nasiko connect` against an
/// already-authenticated cluster would silently log the user out. A new URL
/// under an existing name clears credentials, since a token minted for one
/// cluster is meaningless against another.
pub fn connect(name: &str, url: &str) -> Result<()> {
    let mut config = load()?;
    let url = url.trim_end_matches('/').to_string();
    let (username, token) = match config.clusters.get(name) {
        Some(existing) if existing.url == url => {
            (existing.username.clone(), existing.token.clone())
        }
        _ => (None, None),
    };
    config.clusters.insert(
        name.to_string(),
        ClusterEntry {
            url,
            username,
            token,
        },
    );
    config.active = Some(name.to_string());
    save(&config)
}

/// The active cluster names an entry the config file does not have (hand-edited, or removed).
/// One plain line, like the other active-cluster errors.
fn missing_active_cluster(name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "active cluster '{name}' is not in {} — run: {} connect <url>, or {} use <name>",
        config_path().display(),
        crate::commands::local_agents::cli_name(),
        crate::commands::local_agents::cli_name()
    )
}

/// Save username + token for the active cluster after login. Fails rather than reporting a
/// sign-in that saved nothing when the active cluster has no entry.
pub fn save_login(username: &str, token: &str) -> Result<()> {
    let mut config = load()?;
    let name = config
        .active
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no active cluster"))?;
    let entry = config
        .clusters
        .get_mut(&name)
        .ok_or_else(|| missing_active_cluster(&name))?;
    entry.username = Some(username.to_string());
    entry.token = Some(token.to_string());
    save(&config)
}

/// Clear the token for the active cluster.
pub fn clear_token() -> Result<()> {
    let mut config = load()?;
    let name = config
        .active
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no active cluster"))?;
    if let Some(entry) = config.clusters.get_mut(&name) {
        entry.token = None;
    }
    save(&config)
}

/// Switch active cluster.
pub fn use_cluster(name: &str) -> Result<()> {
    let mut config = load()?;
    if !config.clusters.contains_key(name) {
        anyhow::bail!(
            "cluster '{}' not found. Available: {:?}",
            name,
            config.clusters.keys().collect::<Vec<_>>()
        );
    }
    config.active = Some(name.to_string());
    save(&config)
}

/// Returns the artifact registry URL.
/// Priority: NASIKO_REGISTRY_URL env var > config.json registry_url field.
pub fn artifact_registry_url() -> Option<String> {
    std::env::var("NASIKO_REGISTRY_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| load().ok().and_then(|c| c.registry_url))
}

/// Set the registry URL in config.
///
/// Connecting to a *different* registry signs out of the old one: its token
/// was issued by that registry and would be meaningless — and a leaked
/// credential — anywhere else. Reconnecting to the same URL keeps the login,
/// for the same reason `connect` keeps a cluster's.
pub fn set_registry_url(url: &str) -> Result<()> {
    let mut config = load()?;
    let url = url.trim_end_matches('/').to_string();
    if config.registry_url.as_deref() != Some(url.as_str()) {
        config.registry_username = None;
        config.registry_token = None;
    }
    config.registry_url = Some(url);
    save(&config)
}

/// Clear the registry URL from config, and the login that belonged to it.
pub fn clear_registry_url() -> Result<()> {
    let mut config = load()?;
    config.registry_url = None;
    config.registry_username = None;
    config.registry_token = None;
    save(&config)
}

/// Remember a publishing token for the registry at `url`, which becomes the
/// connected registry: a stored login is only ever sent to the registry it is
/// saved with (see [`registry_credentials`]), so saving it under any other URL
/// would leave it unusable — or, worse, attached to a registry that never
/// issued it.
pub fn save_registry_login(url: &str, username: &str, token: &str) -> Result<()> {
    let mut config = load()?;
    bind_registry_login(&mut config, url, username, token);
    save(&config)
}

fn bind_registry_login(config: &mut Config, url: &str, username: &str, token: &str) {
    config.registry_url = Some(url.trim_end_matches('/').to_string());
    config.registry_username = Some(username.to_string());
    config.registry_token = Some(token.to_string());
}

/// Forget the stored registry token. The token itself stays valid until it is
/// revoked in the registry — this only removes this machine's copy.
pub fn clear_registry_login() -> Result<()> {
    let mut config = load()?;
    config.registry_username = None;
    config.registry_token = None;
    save(&config)
}

/// The credential to present to the artifact registry, as `(username, token)`.
///
/// `NASIKO_REGISTRY_USER` + `NASIKO_REGISTRY_PASS` win when both are set, so CI
/// can supply a token without a config file. Otherwise the stored login — but
/// only while the registry in use is the one it was issued by: pointing
/// `NASIKO_REGISTRY_URL` somewhere else must not carry this machine's token
/// there with it.
pub fn registry_credentials() -> Option<(String, String)> {
    if let (Ok(user), Ok(pass)) = (
        std::env::var("NASIKO_REGISTRY_USER"),
        std::env::var("NASIKO_REGISTRY_PASS"),
    ) && !pass.is_empty()
    {
        return Some((user, pass));
    }
    let config = load().ok()?;
    let issued_by = config.registry_url.as_deref()?;
    let in_use = artifact_registry_url()?;
    stored_login_applies(issued_by, &in_use)
        .then(|| Some((config.registry_username?, config.registry_token?)))
        .flatten()
}

/// Whether a login stored for `issued_by` may be sent to `in_use`.
fn stored_login_applies(issued_by: &str, in_use: &str) -> bool {
    issued_by.trim_end_matches('/') == in_use.trim_end_matches('/')
}

/// `Authorization` header for the artifact registry, when there is a credential.
///
/// Basic with the token as the password — exactly what `docker login` sends,
/// so the CLI and Docker reach the same verification.
pub fn registry_auth_header() -> Option<String> {
    use base64::Engine as _;
    let (user, token) = registry_credentials()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{token}"));
    Some(format!("Basic {encoded}"))
}

/// `Authorization` header for the registry at `url`, but only when that is the
/// registry in use. A project names the registry it came from, and this
/// machine's credential must not follow that name anywhere else — any other
/// registry is asked anonymously.
pub fn registry_auth_header_for(url: &str) -> Option<String> {
    let in_use = artifact_registry_url()?;
    stored_login_applies(&in_use, url)
        .then(registry_auth_header)
        .flatten()
}

/// The registry credential, but only for `host` — the one the credential was
/// issued by. For handing a credential to something that will contact a host
/// named by the user (the control plane, during `nasiko import`): a reference
/// to any other registry gets nothing.
pub fn registry_credentials_for_host(host: &str) -> Option<(String, String)> {
    let url = artifact_registry_url()?;
    (host_of(&url) == host).then(registry_credentials).flatten()
}

/// `https://registry.example.com:8443/` → `registry.example.com:8443`.
pub fn host_of(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
}

#[cfg(test)]
mod registry_login_tests {
    use super::{Config, bind_registry_login, host_of, stored_login_applies};

    #[test]
    fn a_login_is_saved_with_the_registry_it_was_issued_by() {
        let mut config = Config {
            registry_url: Some("https://registry-a.example".into()),
            ..Default::default()
        };
        bind_registry_login(&mut config, "https://registry-b.example/", "maya", "tok");
        let saved = config.registry_url.as_deref().unwrap();
        assert_eq!(saved, "https://registry-b.example");
        assert!(stored_login_applies(saved, "https://registry-b.example"));
        assert!(!stored_login_applies(saved, "https://registry-a.example"));
        assert_eq!(config.registry_username.as_deref(), Some("maya"));
        assert_eq!(config.registry_token.as_deref(), Some("tok"));
    }

    #[test]
    fn a_stored_login_is_sent_only_to_the_registry_that_issued_it() {
        assert!(stored_login_applies(
            "https://registry.nasiko.dev",
            "https://registry.nasiko.dev/"
        ));
        assert!(
            !stored_login_applies("https://registry.nasiko.dev", "https://evil.example"),
            "NASIKO_REGISTRY_URL pointing elsewhere must not take the token with it"
        );
        assert!(!stored_login_applies(
            "https://registry.nasiko.dev",
            "http://registry.nasiko.dev"
        ));
    }

    #[test]
    fn a_host_is_the_authority_without_scheme_or_path() {
        assert_eq!(
            host_of("https://registry.nasiko.dev/"),
            "registry.nasiko.dev"
        );
        assert_eq!(host_of("http://localhost:3000"), "localhost:3000");
        assert_eq!(host_of("https://r.example:8443/x/y"), "r.example:8443");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_goes_only_to_the_active_server() {
        let base = "https://free.app.nasiko.com";
        for same in [
            "https://free.app.nasiko.com",
            "https://free.app.nasiko.com/",
            "https://free.app.nasiko.com/api/orchestrator/a2a",
            "https://FREE.app.nasiko.com:443/api/orchestrator/a2a",
        ] {
            assert!(same_server(same, base), "{same}");
        }
        for other in [
            "https://free.app.nasiko.com.evil.tld/api/orchestrator/a2a",
            "https://free.app.nasiko.com@evil.tld/api/orchestrator/a2a",
            "https://user@free.app.nasiko.com/api/orchestrator/a2a",
            "http://free.app.nasiko.com/api/orchestrator/a2a",
            "https://free.app.nasiko.com:8443/api/orchestrator/a2a",
            "https://evil.tld/https://free.app.nasiko.com",
            "not a url",
        ] {
            assert!(!same_server(other, base), "{other}");
        }
    }

    #[test]
    fn a_server_under_a_path_keeps_its_token_under_that_path() {
        let base = "http://127.0.0.1:8080/nasiko/";
        assert!(same_server("http://127.0.0.1:8080/nasiko", base));
        assert!(same_server("http://127.0.0.1:8080/nasiko/api/x", base));
        assert!(!same_server(
            "http://127.0.0.1:8080/nasiko-other/api/x",
            base
        ));
        assert!(!same_server("http://127.0.0.1:8080/api/x", base));
    }

    #[test]
    fn a_derived_name_never_replaces_another_control_plane() {
        let url = "https://cp.prod.example.com";
        assert!(refuse_derived_name_clash("cp", url, None).is_ok());
        // The same control plane, with or without the default scheme, is a reconnect.
        for same in ["https://cp.prod.example.com/", "cp.prod.example.com"] {
            assert!(
                refuse_derived_name_clash("cp", url, Some(same)).is_ok(),
                "{same}"
            );
        }
        // Anything a saved login would not match is another control plane.
        for other in [
            "https://cp.staging.example.com",
            "http://cp.prod.example.com",
            "HTTPS://CP.PROD.EXAMPLE.COM",
        ] {
            let error = refuse_derived_name_clash("cp", url, Some(other))
                .unwrap_err()
                .to_string();
            assert!(error.contains("--name"), "{other}: {error}");
        }
    }

    #[test]
    fn a_derived_name_is_the_hosts_first_label() {
        assert_eq!(cluster_name_from_url("https://cp.example.com"), "cp");
        assert_eq!(
            cluster_name_from_url("http://localhost:8080"),
            "localhost:8080"
        );
    }
}
