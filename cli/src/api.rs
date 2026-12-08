use anyhow::{Context, Result, bail};
use nasiko_types::{CodingAgentEventBatchRequest, CodingAgentEventBatchResponse};
use nasiko_utils::display::opt_dash;
use serde::{Deserialize, Serialize};
use tabled::Tabled;
use ureq::Agent;

use crate::config;

/// Bail with a diagnosable message (URL + status + body) on HTTP >= 400.
/// A bare status code is useless for debugging — always say what was hit
/// and what came back.
fn check_status(resp: &mut ureq::http::Response<ureq::Body>, url: &str) -> Result<()> {
    let status = resp.status().as_u16();
    if status < 400 {
        return Ok(());
    }
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    Err(ApiFailure::new(status, url, body).into_error())
}

/// Parse a successful response's body as JSON. A body that is not JSON at all usually means the
/// cluster URL points at something other than the control plane API (its web UI, a proxy page),
/// which a bare serde error ("expected value at line 1 column 1") does not say.
pub fn read_json_body<T: for<'de> Deserialize<'de>>(
    resp: &mut ureq::http::Response<ureq::Body>,
    url: &str,
) -> Result<T> {
    let raw = resp.body_mut().read_to_string()?;
    serde_json::from_str(&raw).map_err(|e| {
        if serde_json::from_str::<serde_json::Value>(&raw).is_err() {
            anyhow::anyhow!(
                "unexpected (non-JSON) response from {url} — is the cluster URL correct? \
                 (nasiko connect <url>)"
            )
        } else {
            anyhow::anyhow!("unexpected response shape from {url}: {e}")
        }
    })
}

/// Build output made safe to print: control characters (an ANSI or OSC escape a build echoed)
/// are dropped, so they cannot recolour or rewrite the terminal; lines and tabs stay.
fn printable_log(output: &str) -> String {
    output
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// The message for a request that never got an HTTP answer (DNS, refused, TLS, timeout).
fn unreachable(base_url: &str) -> String {
    format!("cannot reach control plane at {base_url}")
}

/// A non-2xx response, kept as data so a caller can branch on the status and the body
/// instead of only printing them.
///
/// [`check_status`] flattens every failure into one message, which is right for the
/// ~50 call sites that can only report it. It is wrong for a status the CLI is expected
/// to *handle* — the `428` that asks the user to confirm an embedding-model change is
/// only useful if the command can read the code and the `from`/`to` it carries. Anything
/// the caller chooses not to handle goes back through [`Self::into_error`] and produces
/// the identical message it would have had.
pub struct ApiFailure {
    pub status: u16,
    /// Parsed response body, when it was JSON.
    pub body: Option<serde_json::Value>,
    detail: String,
    url: String,
    /// The `Retry-After` header, as sent: delay-seconds or an HTTP-date.
    retry_after: Option<String>,
}

impl ApiFailure {
    fn new(status: u16, url: &str, raw: String) -> Self {
        Self {
            status,
            body: serde_json::from_str(&raw).ok(),
            detail: extract_error_detail(&raw),
            url: url.to_string(),
            retry_after: None,
        }
    }

    /// The `Retry-After` header the server sent with this failure (a `429` or `503`), as sent.
    pub fn retry_after(&self) -> Option<&str> {
        self.retry_after.as_deref()
    }

    /// The machine-readable `code` slug (`API_CONVENTIONS` §2), when the body carries one.
    pub fn code(&self) -> Option<&str> {
        self.body.as_ref()?.get("code")?.as_str()
    }

    /// The `details` object clients switch on for structured context.
    pub fn details(&self) -> Option<&serde_json::Value> {
        self.body.as_ref()?.get("details")
    }

    /// The human-readable message from the body.
    pub fn message(&self) -> &str {
        &self.detail
    }

    /// The error this failure would have produced had the caller not handled it.
    pub fn into_error(self) -> anyhow::Error {
        let hint = status_hint(self.status);
        anyhow::anyhow!(
            "HTTP {} from {}: {}{hint}",
            self.status,
            self.url,
            self.detail
        )
    }
}

/// A request whose non-2xx outcome the caller handles itself.
pub enum Attempt<T> {
    Ok(T),
    Rejected(ApiFailure),
}

/// Pull a human-readable message out of a server error body.
/// Tries the standard `{"message":"..."}` and `{"error":"..."}` shapes first;
/// falls back to the raw body when neither is present.
pub fn extract_error_detail(body: &str) -> String {
    if body.trim().is_empty() {
        return "(empty response)".to_string();
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        // Try {"data": {"message": "..."}} (MCP envelope)
        if let Some(s) = v
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(|m| m.as_str())
            && !s.is_empty()
        {
            return s.to_string();
        }
        // Try {"message": "..."} and {"error": "..."}
        for key in ["message", "error"] {
            if let Some(s) = v.get(key).and_then(|m| m.as_str())
                && !s.is_empty()
            {
                return s.to_string();
            }
        }
    }
    body.trim().to_string()
}

/// A one-line next step for an HTTP failure status, starting with a newline; empty when there
/// is nothing general to add. Public so another CLI built on this crate words its hints the same way.
pub fn status_hint(status: u16) -> &'static str {
    match status {
        401 => "\nhint: session expired or invalid — run: nasiko auth login",
        403 => "\nhint: you don't have permission to do this",
        // A 402 refuses a change, not the service. The server's message above
        // says why and what to do; this only names the category, which is easy
        // to miss behind a bare status code.
        402 => "\nhint: the server refused this change - reads and running agents are unaffected",
        404 => "\nhint: resource not found — check the ID or name",
        // No blanket hint for 409: the server's detail message (already shown)
        // covers several distinct conflicts — name collision, version-not-greater,
        // rollback-not-eligible, etc. — and a fixed "resource already exists" hint
        // is actively misleading for the non-name-collision cases.
        422 => "\nhint: request was rejected due to invalid input",
        429 => "\nhint: rate limit exceeded — wait a moment and retry",
        500..=599 => "\nhint: server error — check server logs or try again",
        _ => "",
    }
}

/// Every MCP management endpoint replies with the shared
/// `{data, status_code, message}` envelope (`oss/server/src/mcp/mod.rs::ApiResponse`)
/// instead of a bare body. Unwraps `data` and deserializes it into `T`.
pub(crate) fn unwrap_data<T: for<'de> Deserialize<'de>>(value: serde_json::Value) -> Result<T> {
    let data = value
        .get("data")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Ok(serde_json::from_value(data)?)
}

/// Client for the control plane API + its OCI registry.
pub struct Client {
    agent: Agent,
    base_url: String,
    token: Option<String>,
}

impl Client {
    pub fn from_active_cluster() -> Result<Self> {
        let (_, entry) = config::active_cluster()?;
        Ok(Self::from_cluster_entry(&entry))
    }

    pub(crate) fn from_cluster_entry(entry: &config::ClusterEntry) -> Self {
        Self::from_cluster_entry_with_timeout(entry, None)
    }

    pub(crate) fn from_cluster_entry_with_timeout(
        entry: &config::ClusterEntry,
        timeout: Option<std::time::Duration>,
    ) -> Self {
        let agent = Agent::new_with_config(
            ureq::config::Config::builder()
                .timeout_global(timeout)
                .http_status_as_error(false)
                .build(),
        );
        Self {
            agent,
            base_url: entry.url.clone(),
            token: entry.token.clone(),
        }
    }

    /// Build a client against an arbitrary base URL (mock server in tests),
    /// bypassing `~/.nasiko/config.json`.
    #[cfg(test)]
    pub(crate) fn for_test(base_url: &str, token: Option<&str>) -> Self {
        Self {
            agent: Agent::new_with_config(
                ureq::config::Config::builder()
                    .http_status_as_error(false)
                    .build(),
            ),
            base_url: base_url.to_string(),
            token: token.map(str::to_string),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// [`check_status`], except that a `401` on a request sent with no token at all says the user
    /// never signed in to this cluster, instead of calling a session that never existed expired.
    fn check_response(&self, resp: &mut ureq::http::Response<ureq::Body>, url: &str) -> Result<()> {
        if self.token.is_none() && resp.status().as_u16() == 401 {
            bail!(
                "not logged in to {} — run: {} auth login",
                self.base_url,
                crate::commands::local_agents::cli_name()
            );
        }
        check_status(resp, url)
    }

    /// The caller's own user id, decoded locally from the stored JWT's `sub`
    /// claim. `None` if there's no token, or it's not a JWT this can decode.
    pub fn current_user_id(&self) -> Option<String> {
        crate::config::token_subject(self.token.as_deref()?)
    }

    /// Get the caller's image namespace from the server capability endpoint.
    /// Returns `Ok(Some(namespace))` on success, `Ok(None)` if the server
    /// doesn't support per-owner namespaces (404), or `Err` on other failures.
    pub fn image_namespace(&self) -> Result<Option<String>> {
        let data: serde_json::Value = match self.get_json_optional("/agents/image-namespace")? {
            Some(d) => d,
            None => return Ok(None), // 404 from old server
        };
        let namespace = data
            .get("namespace")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Ok(namespace)
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}/api{}", self.base_url, path)
    }

    fn raw_url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn auth_get(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        let mut r = self.agent.get(url);
        if let Some(ref t) = self.token {
            r = r.header("Authorization", &format!("Bearer {t}"));
        }
        r
    }

    fn auth_post(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let mut r = self.agent.post(url);
        if let Some(ref t) = self.token {
            r = r.header("Authorization", &format!("Bearer {t}"));
        }
        r
    }

    fn auth_put(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let mut r = self.agent.put(url);
        if let Some(ref t) = self.token {
            r = r.header("Authorization", &format!("Bearer {t}"));
        }
        r
    }

    fn auth_patch(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let mut r = self.agent.patch(url);
        if let Some(ref t) = self.token {
            r = r.header("Authorization", &format!("Bearer {t}"));
        }
        r
    }

    // ─── Authenticated CP API calls (/api/*) ────────────────────────────────

    pub fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("GET {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_get(&url)
            .call()
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// GET that answers `Ok(Err(status))` instead of failing when the response status is one of
    /// `expected` — for callers that treat, say, a 404 as an answer rather than an error. Every
    /// other failure still fails.
    pub fn get_json_or_status<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        expected: &[u16],
    ) -> Result<std::result::Result<T, u16>> {
        let _spin = nasiko_utils::term::start_status(format!("GET {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_get(&url)
            .call()
            .with_context(|| unreachable(&self.base_url))?;
        let status = resp.status().as_u16();
        if expected.contains(&status) {
            return Ok(Err(status));
        }
        self.check_response(&mut resp, &url)?;
        Ok(Ok(read_json_body(&mut resp, &url)?))
    }

    /// GET returning `Ok(None)` on 404 instead of erroring, while still bailing
    /// on other failures. Lets callers tell "resource is gone" (e.g. a stale
    /// local agent binding after a server-side delete / DB reset) apart from a
    /// real error, so they can recover rather than fail.
    pub fn get_json_optional<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<Option<T>> {
        Ok(self.get_json_or_status(path, &[404])?.ok())
    }

    /// GET returning `Ok(None)` on 403 instead of erroring. For endpoints where
    /// a 403 means "not entitled yet" rather than a real error — e.g. GitHub
    /// repositories before the account is connected — so callers can show a
    /// friendly "not connected" message instead of a raw HTTP error.
    pub fn get_json_optional_on_forbidden<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<Option<T>> {
        Ok(self.get_json_or_status(path, &[403])?.ok())
    }

    pub fn get_text(&self, path: &str) -> Result<String> {
        let _spin = nasiko_utils::term::start_status(format!("GET {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_get(&url)
            .call()
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        Ok(resp.body_mut().read_to_string()?)
    }

    pub fn post_json<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("POST {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_post(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// Authenticated JSON POST without terminal status output. Credential helpers
    /// must write only the credential itself to stdout.
    pub(crate) fn post_json_quiet<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let url = self.api_url(path);
        let mut resp = self
            .auth_post(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    pub fn put_json<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("PUT {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_put(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// Authenticated JSON PUT without terminal status output, for calls made while a progress line
    /// owns the terminal.
    pub(crate) fn put_json_quiet<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let url = self.api_url(path);
        let mut resp = self
            .auth_put(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    pub fn patch_json<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("PATCH {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_patch(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// POST that hands a non-2xx back as [`ApiFailure`] rather than bailing, so the
    /// caller can act on it (see [`ApiFailure`]). Transport faults still error.
    pub fn post_json_attempt<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<Attempt<T>> {
        let _spin = nasiko_utils::term::start_status(format!("POST {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_post(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        Self::into_attempt(&mut resp, &url)
    }

    /// PATCH counterpart of [`Self::post_json_attempt`].
    pub fn patch_json_attempt<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<Attempt<T>> {
        let _spin = nasiko_utils::term::start_status(format!("PATCH {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_patch(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        Self::into_attempt(&mut resp, &url)
    }

    fn into_attempt<T: for<'de> Deserialize<'de>>(
        resp: &mut ureq::http::Response<ureq::Body>,
        url: &str,
    ) -> Result<Attempt<T>> {
        let status = resp.status().as_u16();
        if status >= 400 {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let raw = resp.body_mut().read_to_string().unwrap_or_default();
            return Ok(Attempt::Rejected(ApiFailure {
                retry_after,
                ..ApiFailure::new(status, url, raw)
            }));
        }
        Ok(Attempt::Ok(read_json_body(resp, url)?))
    }

    /// POST with no body and ignore the response body (for endpoints that return 200/204 with no JSON).
    pub fn post_void(&self, path: &str) -> Result<()> {
        self.post_void_or_status(path, &[]).map(|_| ())
    }

    /// [`Self::post_void`] that answers `Ok(Err(status))` when the status is one of `expected`,
    /// for callers that give a particular failure (say a 404) its own message.
    pub fn post_void_or_status(
        &self,
        path: &str,
        expected: &[u16],
    ) -> Result<std::result::Result<(), u16>> {
        let _spin = nasiko_utils::term::start_status(format!("POST {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_post(&url)
            .send(&[] as &[u8])
            .with_context(|| unreachable(&self.base_url))?;
        let status = resp.status().as_u16();
        if expected.contains(&status) {
            return Ok(Err(status));
        }
        self.check_response(&mut resp, &url)?;
        Ok(Ok(()))
    }

    /// POST a JSON body and ignore the response body (for endpoints that return 200/204 with no JSON).
    pub fn post_json_void<B: Serialize>(&self, path: &str, body: &B) -> Result<()> {
        let _spin = nasiko_utils::term::start_status(format!("POST {path}"));
        let url = self.api_url(path);
        let mut resp = self
            .auth_post(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        Ok(())
    }

    /// Delivers a batch of coding-agent events. A non-2xx comes back as [`Attempt::Rejected`], so
    /// delivery can tell a refusal it should give up on from one worth retrying; a transport fault or a
    /// response it can't read is an error.
    pub(crate) fn post_coding_agent_batch(
        &self,
        body: &CodingAgentEventBatchRequest,
    ) -> Result<Attempt<CodingAgentEventBatchResponse>> {
        let path = "/telemetry/coding-agent/events/batch";
        let url = self.api_url(path);
        let mut resp = self
            .auth_post(&url)
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        let envelope = match Self::into_attempt::<serde_json::Value>(&mut resp, &url)
            .with_context(|| format!("invalid coding-agent batch response from {url}"))?
        {
            Attempt::Ok(envelope) => envelope,
            Attempt::Rejected(failure) => return Ok(Attempt::Rejected(failure)),
        };
        unwrap_data(envelope)
            .map(Attempt::Ok)
            .with_context(|| format!("invalid coding-agent batch response from {url}"))
    }

    pub fn delete(&self, path: &str) -> Result<()> {
        let _spin = nasiko_utils::term::start_status(format!("DELETE {path}"));
        let url = self.api_url(path);
        let mut req = self.agent.delete(&url);
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        Ok(())
    }

    /// DELETE that answers `Ok(Err(status))` instead of failing when the response status is one
    /// of `expected`; every other failure still fails.
    pub fn delete_or_status(
        &self,
        path: &str,
        expected: &[u16],
    ) -> Result<std::result::Result<(), u16>> {
        let _spin = nasiko_utils::term::start_status(format!("DELETE {path}"));
        let url = self.api_url(path);
        let mut req = self.agent.delete(&url);
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| unreachable(&self.base_url))?;
        let status = resp.status().as_u16();
        if expected.contains(&status) {
            return Ok(Err(status));
        }
        self.check_response(&mut resp, &url)?;
        Ok(Ok(()))
    }

    /// DELETE and parse the JSON response body (for endpoints that return
    /// details about what was torn down, e.g. `DELETE /agents/{id}`).
    pub fn delete_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("DELETE {path}"));
        let url = self.api_url(path);
        let mut req = self.agent.delete(&url);
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// DELETE and parse a JSON response body (for routes that return a
    /// descriptive body — e.g. a disconnect confirmation message — instead
    /// of a bare 204).
    pub fn delete_and_read<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("DELETE {path}"));
        let url = self.api_url(path);
        let mut req = self.agent.delete(&url);
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// DELETE with a JSON body, ignoring the response body. Off-spec (DELETE
    /// shouldn't carry a body) but some routes need it to name a target
    /// (e.g. revoking a specific share grant) — `force_send_body()` is ureq's
    /// documented escape hatch for exactly this.
    pub fn delete_json_void<B: Serialize>(&self, path: &str, body: &B) -> Result<()> {
        let _spin = nasiko_utils::term::start_status(format!("DELETE {path}"));
        let url = self.api_url(path);
        let mut req = self.agent.delete(&url).force_send_body();
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        Ok(())
    }

    // ─── Public endpoints (no /api prefix, no auth) ─────────────────────────

    pub fn get_public_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("GET {path}"));
        let url = self.raw_url(path);
        let mut resp = self
            .agent
            .get(&url)
            .call()
            .with_context(|| unreachable(&self.base_url))?;
        self.check_response(&mut resp, &url)?;
        read_json_body(&mut resp, &url)
    }

    /// Like `get_public_json`, but parses and returns the body regardless of
    /// HTTP status — for endpoints that intentionally signal degraded state
    /// via a non-2xx code (e.g. `/readiness` returns 503 exactly when the
    /// caller most needs to see the per-subsystem breakdown in the body,
    /// not have it discarded in favor of a raw HTTP-error message).
    pub fn get_public_json_any_status<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T> {
        let _spin = nasiko_utils::term::start_status(format!("GET {path}"));
        let url = self.raw_url(path);
        let mut resp = self
            .agent
            .get(&url)
            .call()
            .with_context(|| unreachable(&self.base_url))?;
        read_json_body(&mut resp, &url)
    }

    // ─── LLM router surface (no /api prefix, agent-scoped credential) ───────

    /// POST a JSON body to a non-`/api` path with an explicit bearer token, returning the
    /// HTTP status and the raw body without treating a non-2xx as an error. The LLM
    /// router's `/v1/*` routes authenticate an agent's own routing credential rather than
    /// the user session (`server/src/lib.rs:388`), and the only caller — the coding-agent
    /// connect preflight — needs the status itself to tell a rejected configuration apart
    /// from an unreachable upstream.
    pub(crate) fn post_raw_with_token<B: Serialize>(
        &self,
        path: &str,
        token: &str,
        body: &B,
    ) -> Result<(u16, String)> {
        let url = self.raw_url(path);
        let mut resp = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .send_json(body)
            .with_context(|| unreachable(&self.base_url))?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .with_context(|| format!("unreadable response body from {url}"))?;
        Ok((status, body))
    }

    pub fn health_check(url: &str) -> Result<()> {
        Self::health_check_with_timeout(url, None)
    }

    /// [`Self::health_check`] bounded by `timeout`, so a probe against an address that never
    /// answers fails instead of hanging.
    pub(crate) fn health_check_with_timeout(
        url: &str,
        timeout: Option<std::time::Duration>,
    ) -> Result<()> {
        let agent = Agent::new_with_config(
            ureq::config::Config::builder()
                .timeout_global(timeout)
                .http_status_as_error(false)
                .build(),
        );
        let url = format!("{}/health", url.trim_end_matches('/'));
        let mut resp = agent
            .get(&url)
            .call()
            .with_context(|| format!("cannot reach control plane at {url}"))?;
        check_status(&mut resp, &url)?;
        Ok(())
    }
}

/// Client for OCI Distribution operations.
/// Used against CP's OCI registry (image push) and artifact registry (template pull).
pub struct OciClient {
    agent: Agent,
    base_url: String,
    auth_header: Option<String>,
    /// Whether a 401 should point at `nasiko registry login`. True for the
    /// artifact registry; the control plane's registry signs in differently.
    registry_login_hint: bool,
}

impl OciClient {
    pub fn for_cp() -> Result<Self> {
        let (_, entry) = config::active_cluster()?;
        Ok(Self {
            agent: Agent::new_with_config(
                ureq::config::Config::builder()
                    .http_status_as_error(false)
                    .build(),
            ),
            base_url: entry.url.clone(),
            auth_header: entry.token.map(|t| format!("Bearer {t}")),
            registry_login_hint: false,
        })
    }

    /// The artifact registry, carrying whatever credential `nasiko registry
    /// login` (or the `NASIKO_REGISTRY_USER`/`PASS` pair) provides — without
    /// one, only public artifacts can be pulled.
    pub fn for_artifact_registry() -> Result<Option<Self>> {
        Ok(config::artifact_registry_url().map(|url| Self {
            agent: Agent::new_with_config(
                ureq::config::Config::builder()
                    .http_status_as_error(false)
                    .build(),
            ),
            base_url: url.trim_end_matches('/').to_string(),
            auth_header: config::registry_auth_header(),
            registry_login_hint: true,
        }))
    }

    /// A pull failure, with the fix when there is one to offer.
    ///
    /// A 401 from the artifact registry means it wants a credential. With one
    /// presented, the stored token was refused. Without one, the artifact is
    /// private — or does not exist, since the registry answers a missing name
    /// exactly as a private one so that private names cannot be guessed. The
    /// remedy is the same command either way, so say it.
    fn pull_error(&self, what: &str, status: u16) -> anyhow::Error {
        if self.registry_login_hint && status == 401 {
            let why = if self.auth_header.is_some() {
                "the stored registry login was refused (the token was revoked or expired, or \
                 the account's username changed since it was saved)"
            } else {
                "it does not exist, or it is private and no registry credential is stored"
            };
            return anyhow::anyhow!(
                "{what}: HTTP 401 — {why}. Sign in with `nasiko registry login`."
            );
        }
        anyhow::anyhow!("{what}: HTTP {status}")
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn get(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        let mut r = self.agent.get(url);
        if let Some(ref auth) = self.auth_header {
            r = r.header("Authorization", auth);
        }
        r
    }

    fn post(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let mut r = self.agent.post(url);
        if let Some(ref auth) = self.auth_header {
            r = r.header("Authorization", auth);
        }
        r
    }

    fn put(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let mut r = self.agent.put(url);
        if let Some(ref auth) = self.auth_header {
            r = r.header("Authorization", auth);
        }
        r
    }

    fn head(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        let mut r = self.agent.head(url);
        if let Some(ref auth) = self.auth_header {
            r = r.header("Authorization", auth);
        }
        r
    }

    pub fn blob_exists(&self, repo: &str, digest: &str) -> bool {
        let url = self.url(&format!("/v2/{repo}/blobs/{digest}"));
        self.head(&url)
            .call()
            .map(|r| r.status().as_u16() == 200)
            .unwrap_or(false)
    }

    pub fn push_blob(&self, repo: &str, digest: &str, data: &[u8]) -> Result<()> {
        if self.blob_exists(repo, digest) {
            return Ok(());
        }

        // POST to initiate
        let url = self.url(&format!("/v2/{repo}/blobs/uploads/"));
        let mut resp = self
            .post(&url)
            .send(&[] as &[u8])
            .context("initiate upload failed")?;
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("initiate upload: {e}"))?;

        let location = resp
            .headers()
            .get("Location")
            .and_then(|v| v.to_str().ok())
            .context("no Location header")?
            .to_string();

        // PUT with full body + digest
        let put_url = blob_put_url(&self.base_url, &location, digest);

        let mut resp = self
            .put(&put_url)
            .header("Content-Type", "application/octet-stream")
            .send(data)
            .context("blob upload failed")?;
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("blob upload: {e}"))?;
        Ok(())
    }

    pub fn push_manifest(
        &self,
        repo: &str,
        reference: &str,
        content_type: &str,
        manifest: &[u8],
    ) -> Result<String> {
        let url = self.url(&format!("/v2/{repo}/manifests/{reference}"));
        let mut resp = self
            .put(&url)
            .header("Content-Type", content_type)
            .send(manifest)
            .context("manifest push failed")?;
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("manifest push: {e}"))?;
        let digest = resp
            .headers()
            .get("Docker-Content-Digest")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        Ok(digest)
    }

    pub fn list_tags(&self, repo: &str) -> Result<String> {
        let url = self.url(&format!("/v2/{repo}/tags/list"));
        let mut resp = self.get(&url).call().context("tags list failed")?;
        if resp.status().as_u16() == 401 {
            return Err(self.pull_error("tags list", 401));
        }
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("tags list: {e}"))?;
        Ok(resp.body_mut().read_to_string()?)
    }

    pub fn pull_manifest(&self, repo: &str, reference: &str) -> Result<String> {
        let url = self.url(&format!("/v2/{repo}/manifests/{reference}"));
        let mut resp = self.get(&url).call().context("manifest pull failed")?;
        if resp.status().as_u16() == 401 {
            return Err(self.pull_error("manifest pull", 401));
        }
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("manifest pull: {e}"))?;
        Ok(resp.body_mut().read_to_string()?)
    }

    pub fn pull_blob(&self, repo: &str, digest: &str) -> Result<Vec<u8>> {
        let url = self.url(&format!("/v2/{repo}/blobs/{digest}"));
        let mut resp = self.get(&url).call().context("blob pull failed")?;
        if resp.status().as_u16() == 401 {
            return Err(self.pull_error("blob pull", 401));
        }
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("blob pull: {e}"))?;
        Ok(resp.body_mut().read_to_vec()?)
    }
}

/// Build the blob-upload PUT URL from the initiate-upload response's `Location` header.
/// Handles both absolute `Location` values (used as-is) and relative ones (joined to
/// `base_url`), and appends `digest=` with the correct separator depending on whether
/// `location` already carries a query string (e.g. `?_state=...` from some registries) —
/// blindly appending `?digest=...` would otherwise produce an invalid `...?_state=x?digest=y`.
fn blob_put_url(base_url: &str, location: &str, digest: &str) -> String {
    let sep = if location.contains('?') { "&" } else { "?" };
    if location.starts_with("http") {
        format!("{location}{sep}digest={digest}")
    } else {
        format!("{base_url}{location}{sep}digest={digest}")
    }
}

/// Minimal percent-encoding for query-string values (RFC 3986 unreserved kept as-is).
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build the `/v1/search` request path (incl. query string) for a discovery request.
/// Pure function — separated from the HTTP call so it can be unit-tested.
fn search_query(
    query: Option<&str>,
    artifact_type: Option<&str>,
    framework: Option<&str>,
    limit: u32,
    min_score: Option<f32>,
) -> String {
    let mut params = Vec::new();
    if let Some(q) = query {
        params.push(format!("q={}", urlencode(q)));
    }
    if let Some(t) = artifact_type {
        params.push(format!("type={}", urlencode(t)));
    }
    if let Some(fw) = framework {
        params.push(format!("framework={}", urlencode(fw)));
    }
    if let Some(ms) = min_score {
        params.push(format!("min_score={ms}"));
    }
    params.push(format!("limit={limit}"));
    format!("/v1/search?{}", params.join("&"))
}

// ─── Artifact Registry V1 Client ───────────────────────────────────────────

pub use nasiko_types::registry::{Artifact, SearchResponse};

pub struct RegistryClient {
    agent: Agent,
    base_url: String,
    /// Sent on every request. Without it the registry answers as it does for
    /// anyone: public artifacts only, so a private one simply isn't listed.
    auth_header: Option<String>,
}

/// Who the artifact registry says a credential belongs to (`GET /v1/auth/me`).
#[derive(Debug, Deserialize)]
pub struct RegistryAccount {
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub is_superuser: bool,
}

impl RegistryClient {
    pub fn new() -> Option<Self> {
        let url = config::artifact_registry_url()?;
        Some(Self::with_auth(&url, config::registry_auth_header()))
    }

    /// A client for `url` presenting `auth_header` — for checking a credential
    /// before it is stored.
    pub fn with_auth(url: &str, auth_header: Option<String>) -> Self {
        Self {
            agent: Agent::new_with_config(
                ureq::config::Config::builder()
                    .http_status_as_error(false)
                    .build(),
            ),
            base_url: url.trim_end_matches('/').to_string(),
            auth_header,
        }
    }

    fn get(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        let mut r = self.agent.get(url);
        if let Some(ref auth) = self.auth_header {
            r = r.header("Authorization", auth);
        }
        r
    }

    /// The account this client's credential belongs to, or `None` when the
    /// registry treats it as anonymous — no credential, or one it refused.
    pub fn whoami(&self) -> Result<Option<RegistryAccount>> {
        #[derive(Deserialize)]
        struct Me {
            data: Option<RegistryAccount>,
        }
        let url = format!("{}/v1/auth/me", self.base_url);
        let mut resp = self.get(&url).call().context("cannot reach registry")?;
        if resp.status().as_u16() >= 400 {
            bail!("registry returned HTTP {}", resp.status().as_u16());
        }
        let me: Me = resp.body_mut().read_json()?;
        Ok(me.data)
    }

    pub fn search(
        &self,
        query: Option<&str>,
        artifact_type: Option<&str>,
        framework: Option<&str>,
    ) -> Result<Vec<Artifact>> {
        self.search_opts(query, artifact_type, framework, 100, None)
    }

    pub fn search_opts(
        &self,
        query: Option<&str>,
        artifact_type: Option<&str>,
        framework: Option<&str>,
        limit: u32,
        min_score: Option<f32>,
    ) -> Result<Vec<Artifact>> {
        let path = search_query(query, artifact_type, framework, limit, min_score);
        let url = format!("{}{path}", self.base_url);
        let mut resp = self.get(&url).call().context("registry search failed")?;
        check_status(&mut resp, &url).map_err(|e| anyhow::anyhow!("registry search: {e}"))?;
        let sr: SearchResponse = read_json_body(&mut resp, &url)?;
        Ok(sr.data)
    }

    pub fn list_templates(&self) -> Result<Vec<Artifact>> {
        self.search(None, Some("agent"), None)
    }

    pub fn list_skills(&self, framework: Option<&str>) -> Result<Vec<Artifact>> {
        self.search(None, Some("skill"), framework)
    }
}

impl Client {
    /// Upload a zip file to `POST /api/agents/upload` and return the queued build info.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_agent(
        &self,
        zip_path: &std::path::Path,
        name: &str,
        version_tag: &str,
        ports: &[u16],
        env: &std::collections::HashMap<String, String>,
        writable: bool,
        writable_path: Option<&str>,
        workload_kind: Option<&str>,
        hitl: Option<bool>,
    ) -> anyhow::Result<UploadQueued> {
        let file_bytes = std::fs::read(zip_path)
            .with_context(|| format!("cannot read {}", zip_path.display()))?;

        let boundary = "NasikoCloudBoundary1234567890";
        let mut body: Vec<u8> = Vec::new();

        // agent_name (required)
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{name}\r\n"
            )
            .as_bytes(),
        );
        // version_tag
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"version_tag\"\r\n\r\n{version_tag}\r\n").as_bytes(),
        );
        // ports (comma-separated)
        if !ports.is_empty() {
            let ports_str = ports
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"ports\"\r\n\r\n{ports_str}\r\n").as_bytes(),
            );
        }
        // env (JSON)
        if !env.is_empty() {
            let env_json = serde_json::to_string(env).unwrap_or_else(|_| "{}".into());
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"env\"\r\n\r\n{env_json}\r\n").as_bytes(),
            );
        }
        // writable
        if writable {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"writable\"\r\n\r\ntrue\r\n").as_bytes(),
            );
        }
        // writable_path (implies writable server-side)
        if let Some(path) = writable_path {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"writable_path\"\r\n\r\n{path}\r\n").as_bytes(),
            );
        }
        // workload_kind (acp_coding_agent marks an ACP coding agent)
        if let Some(kind) = workload_kind {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"workload_kind\"\r\n\r\n{kind}\r\n").as_bytes(),
            );
        }
        // hitl (only when explicitly set via --hitl/--no-hitl; otherwise the
        // server applies the kind's default — ON for a coding agent)
        if let Some(hitl) = hitl {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"hitl\"\r\n\r\n{hitl}\r\n").as_bytes(),
            );
        }
        // file (the zip file)
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"upload.zip\"\r\nContent-Type: application/zip\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&file_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let url = self.api_url("/agents/upload");
        let mut req = self.agent.post(&url).header(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let _spin = nasiko_utils::term::start_status(format!(
            "uploading {name} ({} KB)",
            body.len() / 1024
        ));
        let mut resp = req
            .send(&body)
            .with_context(|| unreachable(&self.base_url))?;
        drop(_spin);
        if resp.status().as_u16() >= 400 {
            let b = resp.body_mut().read_to_string().unwrap_or_default();
            bail!(
                "upload failed (HTTP {}): {}",
                resp.status().as_u16(),
                extract_error_detail(&b)
            );
        }
        read_json_body(&mut resp, &url)
    }

    /// Upload a zip to `PUT /api/agents/{id}/update` (re-upload / server-side rebuild).
    pub fn update_agent(
        &self,
        agent_id: &str,
        zip_path: &std::path::Path,
        version: Option<&str>,
        changelog: Option<&str>,
    ) -> anyhow::Result<UpdateQueued> {
        let file_bytes = std::fs::read(zip_path)
            .with_context(|| format!("cannot read {}", zip_path.display()))?;

        let boundary = "NasikoCloudBoundary1234567890";
        let mut body: Vec<u8> = Vec::new();

        // `version` field: explicit semver or strategy keyword (auto/patch/minor/major).
        // Omit entirely to let the server default to auto-patch.
        if let Some(v) = version {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"version\"\r\n\r\n{v}\r\n").as_bytes(),
            );
        }
        if let Some(c) = changelog {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"changelog\"\r\n\r\n{c}\r\n").as_bytes(),
            );
        }
        // Field name on the update route is "source" (not "file" as on the upload route).
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"source\"; filename=\"upload.zip\"\r\nContent-Type: application/zip\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&file_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let url = self.api_url(&format!("/agents/{agent_id}/update"));
        let mut req = self.agent.put(&url).header(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let _spin = nasiko_utils::term::start_status(format!(
            "uploading update ({} KB)",
            body.len() / 1024
        ));
        let mut resp = req
            .send(&body)
            .with_context(|| unreachable(&self.base_url))?;
        drop(_spin);
        if resp.status().as_u16() >= 400 {
            let b = resp.body_mut().read_to_string().unwrap_or_default();
            bail!(
                "update failed (HTTP {}): {}",
                resp.status().as_u16(),
                extract_error_detail(&b)
            );
        }
        read_json_body(&mut resp, &url)
    }

    /// Poll `GET /api/agents/deploys/{build_id}/stream` (SSE) until the build finishes.
    /// Streams status transitions as they arrive, with a live spinner in between.
    /// Returns Ok(()) on success, Err on failure.
    pub fn poll_build_status(&self, build_id: &str) -> anyhow::Result<()> {
        use std::io::BufRead;

        let url = self.api_url(&format!("/agents/deploys/{build_id}/stream"));
        let mut resp = self.auth_get(&url).call().context("status stream failed")?;
        self.check_response(&mut resp, &url)
            .map_err(|e| anyhow::anyhow!("status stream: {e}"))?;

        let (_parts, body) = resp.into_parts();
        let reader = std::io::BufReader::new(body.into_reader());
        let mut last_status = String::new();
        let mut succeeded = false;
        let mut failed = false;
        let mut spin = Some(nasiko_utils::term::start_status("waiting for build"));

        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            let status = val
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("unknown");
            if status == last_status {
                continue;
            }
            last_status = status.to_string();
            // Drop first so the spinner line is cleared before the transition prints.
            spin = None;
            match status {
                "queued" => spin = Some(nasiko_utils::term::start_status("queued")),
                "building" => spin = Some(nasiko_utils::term::start_status("building image")),
                "success" => {
                    println!("  build succeeded");
                    succeeded = true;
                }
                "failed" => {
                    println!("  build failed");
                    failed = true;
                }
                other => println!("  {other}"),
            }
        }
        drop(spin);

        if failed {
            bail!("{}", self.build_failure_message(build_id));
        }
        if !succeeded {
            bail!("build did not complete successfully");
        }
        Ok(())
    }

    /// Why a build failed, from the first of the server's `error_details` on
    /// `/agents/uploads/{build_id}`: a version clash is explained with the next version to use,
    /// any other detail is shown as the server wrote it, and no detail says so. The last lines of
    /// the build's output follow when the server kept them (`build_log_tail`): the compiler or
    /// Docker error the one-line detail only summarises.
    fn build_failure_message(&self, build_id: &str) -> String {
        let item = self
            .get_json::<serde_json::Value>(&format!("/agents/uploads/{build_id}"))
            .ok();
        let detail = item.as_ref().and_then(|item| {
            item.get("error_details")?
                .get(0)?
                .as_str()
                .map(str::to_owned)
        });
        let message = match detail {
            Some(detail) => match Self::version_conflict_message(&detail) {
                // A version clash never ran a build: there is no output to show.
                Some(conflict) => return conflict,
                None => format!("build {build_id} failed: {detail}"),
            },
            None => format!(
                "build {build_id} failed (no detail from server) — check the build's logs on the \
                 server, or the agent's with: nasiko logs <agent>"
            ),
        };
        let log_tail = item
            .as_ref()
            .and_then(|item| item.get("build_log_tail")?.as_str())
            .filter(|tail| !tail.trim().is_empty());
        match log_tail {
            Some(tail) => format!(
                "{message}\n\nlast lines of the build output:\n{}",
                printable_log(tail)
            ),
            None => message,
        }
    }

    /// A `VERSION_CONFLICT:` build detail as a helpful message, or `None` for any other detail.
    ///
    /// Wire format: `VERSION_CONFLICT:<version>:<suggested>:<message>`.
    fn version_conflict_message(detail: &str) -> Option<String> {
        let rest = detail.strip_prefix("VERSION_CONFLICT:")?;
        let mut parts = rest.splitn(3, ':');
        let _version = parts.next()?;
        let suggested = parts.next()?;
        let message = parts.next().unwrap_or("").trim();
        Some(format!(
            "Import failed: {message}.\n\nSuggested next version: {suggested}\n\n\
             Update the version and import again."
        ))
    }

    /// Upload a zip file to `POST /api/mcp/connectors/upload` and return the
    /// queued connector/build ids. Mirrors [`upload_agent`](Client::upload_agent)'s
    /// multipart body construction exactly (same boundary style, same manual
    /// `Content-Disposition` framing) — the MCP-server-upload endpoint takes a
    /// different, smaller field set (`name`/`version_tag`/`env`/`source`, no
    /// `ports`) but is otherwise the same shape.
    pub fn upload_mcp_connector_zip(
        &self,
        zip_path: &std::path::Path,
        name: &str,
        version_tag: &str,
        env: &std::collections::HashMap<String, String>,
    ) -> anyhow::Result<McpUploadQueued> {
        let file_bytes = std::fs::read(zip_path)
            .with_context(|| format!("cannot read {}", zip_path.display()))?;

        let boundary = "NasikoCloudBoundary1234567890";
        let mut body: Vec<u8> = Vec::new();

        // name (required)
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{name}\r\n"
            )
            .as_bytes(),
        );
        // version_tag
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"version_tag\"\r\n\r\n{version_tag}\r\n").as_bytes(),
        );
        // env (JSON) — decrypted server-side and injected as container env vars
        // only at deploy time, per the uploaded server's own secrets (never the
        // gateway's connector credentials — see build.rs's own doc comment on
        // `build_secrets_env` for that distinction).
        if !env.is_empty() {
            let env_json = serde_json::to_string(env).unwrap_or_else(|_| "{}".into());
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"env\"\r\n\r\n{env_json}\r\n").as_bytes(),
            );
        }
        // source (the zip file) — field name must be "source" or "file", both
        // accepted by the handler (oss/server/src/mcp/handlers/upload.rs).
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"source\"; filename=\"upload.zip\"\r\nContent-Type: application/zip\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&file_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let url = self.api_url("/mcp/connectors/upload");
        let mut req = self.agent.post(&url).header(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(ref t) = self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let _spin = nasiko_utils::term::start_status(format!(
            "uploading {name} ({} KB)",
            body.len() / 1024
        ));
        let mut resp = req
            .send(&body)
            .with_context(|| unreachable(&self.base_url))?;
        drop(_spin);
        if resp.status().as_u16() >= 400 {
            let b = resp.body_mut().read_to_string().unwrap_or_default();
            bail!(
                "upload failed (HTTP {}): {}",
                resp.status().as_u16(),
                extract_error_detail(&b)
            );
        }
        unwrap_data(read_json_body(&mut resp, &url)?)
    }

    /// Polls `GET /api/mcp/connectors/{id}/build-status` every 2s until the
    /// build reaches a terminal state (`running` = success, `failed` =
    /// failure). Unlike [`poll_build_status`](Client::poll_build_status) (SSE),
    /// the MCP upload route is deliberately plain polling JSON in v1 — no
    /// streaming (see `docs/MCP_UPLOAD_ITERATION_PLAN.md` Step 10's "Deferred"
    /// note) — so this polls on a fixed interval instead of reading a stream.
    /// Polls `/mcp/connectors/uploads/{upload_id}` — not the connector-scoped
    /// `/mcp/connectors/{id}/build-status` — because a first-time build
    /// failure deletes the connector entirely
    /// (`delete_mcp_connector_or_mark_failed`); the upload-status row is the
    /// durable one that survives that (`oss/migrations/0101_mcp_upload_status.sql`),
    /// so `upload_id` (the build's own id, exactly what `upload_mcp_connector_zip`
    /// returned as `build_id`) keeps answering either way. The explicit 404
    /// branch below is defense in depth, not the expected path: with this
    /// table in place, this id should never 404 once the upload was queued.
    pub fn poll_mcp_build_status(&self, upload_id: &str) -> anyhow::Result<()> {
        let mut last_status = String::new();
        let mut spin = Some(nasiko_utils::term::start_status("waiting for build"));
        let mut succeeded = false;
        let mut fail_msg = String::new();

        loop {
            let path = format!("/mcp/connectors/uploads/{upload_id}");
            let raw: serde_json::Value = match self.get_json_or_status(&path, &[404])? {
                Ok(raw) => raw,
                Err(_) => {
                    drop(spin);
                    bail!(
                        "build status for upload '{upload_id}' could not be found — \
                         this shouldn't happen; please report it"
                    );
                }
            };
            let status: McpUploadStatus = unwrap_data(raw)?;
            if status.status != last_status {
                last_status = status.status.clone();
                spin = None; // Drop first so the spinner line clears before the transition prints.
                match status.status.as_str() {
                    "pending" => spin = Some(nasiko_utils::term::start_status("queued")),
                    "building" => spin = Some(nasiko_utils::term::start_status("building image")),
                    "success" => {
                        println!("  build succeeded — connector is live");
                        succeeded = true;
                    }
                    "failed" => {
                        fail_msg = status
                            .error_message
                            .unwrap_or_else(|| "(no error message)".to_string());
                    }
                    other => println!("  {other}"),
                }
            }
            if succeeded || status.status == "failed" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        drop(spin);

        if !succeeded {
            bail!("build failed: {fail_msg}");
        }
        Ok(())
    }
}

// ─── MCP-server-upload API types ────────────────────────────────────────────

/// Response body of both `POST /api/mcp/connectors/upload` and
/// `POST /api/mcp/connectors/upload-github` (`oss/server/src/mcp/handlers/upload.rs`).
#[derive(Debug, Deserialize)]
pub struct McpUploadQueued {
    pub connector_id: String,
    pub build_id: String,
}

/// Response body of `GET /api/mcp/connectors/{id}/build-status`.
#[derive(Debug, Deserialize, Serialize)]
pub struct McpBuildStatus {
    #[serde(default)]
    pub build_status: Option<String>,
    #[serde(default)]
    pub error_msg: Option<String>,
    #[serde(default)]
    pub image_tag: Option<String>,
}

/// Response body of `GET /api/mcp/connectors/uploads/{upload_id}` — the
/// durable counterpart to `McpBuildStatus` above (see `poll_mcp_build_status`'s
/// doc comment). `status` is `pending`/`building`/`success`/`failed`, the same
/// vocabulary `mcp_connector_builds.status` uses — not `McpBuildStatus`'s
/// `running`, which is the connector row's own, separate vocabulary.
#[derive(Debug, Deserialize, Serialize)]
pub struct McpUploadStatus {
    pub upload_id: String,
    #[serde(default)]
    pub connector_id: Option<String>,
    pub connector_name: String,
    pub status: String,
    #[serde(default)]
    pub error_message: Option<String>,
}

// ─── API types ──────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Tabled)]
pub struct AgentRecord {
    #[tabled(rename = "ID")]
    #[serde(alias = "agent_id")]
    pub id: String,
    #[tabled(rename = "NAME")]
    pub name: String,
    /// The server's human-facing label (e.g. "Claude Code (dev@example.com)")
    /// — same string the web UI shows. `None` for agents registered before
    /// the server started returning it. `name` above stays the real
    /// identifier used everywhere else (chat targeting, resolution); this is
    /// display-only, rendered by `cmd_ls` in place of `name` when present.
    #[tabled(skip)]
    #[serde(default)]
    pub display_name: Option<String>,
    #[tabled(rename = "STATUS", display = "opt_dash")]
    #[serde(default)]
    pub status: Option<String>,
    #[tabled(rename = "VERSION", display = "opt_dash")]
    #[serde(default)]
    pub version: Option<String>,
    #[tabled(rename = "URL", display = "opt_dash")]
    #[serde(default)]
    pub url: Option<String>,
    /// JSON-RPC path from the agent's card (e.g. "/jsonrpc"), set by the server.
    #[tabled(skip)]
    #[serde(default)]
    pub transport_path: Option<String>,
    /// `agent` (default) | `mcp_connector` | `acp_coding_agent`. Lets `chat` label
    /// the agent's kind and `--coding-agent` assert on it. `None` from an older
    /// server that doesn't return it.
    #[tabled(skip)]
    #[serde(default)]
    pub workload_kind: Option<String>,
    #[tabled(skip)]
    #[serde(default)]
    pub framework: Option<String>,
    #[tabled(skip)]
    #[serde(default)]
    pub created_at: Option<String>,
    #[tabled(skip)]
    #[serde(default)]
    pub description: Option<String>,
    /// Consumed by `agents ps` to split "Created by you" vs "Shared with
    /// you" (mirrors `nasiko mcp connector list`) — not shown as a column
    /// itself, since the section header already conveys it.
    #[tabled(skip)]
    #[serde(default)]
    pub owner_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UploadQueuedData {
    pub agent_name: String,
    pub status: String,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UploadQueued {
    pub data: UploadQueuedData,
    #[serde(default)]
    pub status_code: u16,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct DeploymentRecord {
    pub id: String,
    pub agent_id: String,
    #[serde(default)]
    pub agent_name: Option<String>,
    pub status: String,
    #[serde(default)]
    pub replicas: i32,
    #[serde(default)]
    pub service_url: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub crash_reason: Option<String>,
    #[serde(default)]
    pub crashed_at: Option<String>,
    #[serde(default)]
    pub restart_count: i32,
}

#[derive(Debug, Deserialize, Tabled, Default)]
pub struct UploadInfo {
    #[tabled(rename = "STATUS", display = "opt_dash")]
    #[serde(default)]
    pub upload_status: Option<String>,
    #[tabled(rename = "TYPE", display = "opt_dash")]
    #[serde(default)]
    pub upload_type: Option<String>,
}

#[derive(Debug, Deserialize, Tabled)]
pub struct UploadedAgent {
    #[tabled(rename = "AGENT ID", display = "opt_dash")]
    #[serde(default)]
    pub agent_id: Option<String>,
    #[tabled(rename = "NAME", display = "opt_dash")]
    #[serde(default)]
    pub agent_name: Option<String>,
    #[tabled(inline)]
    #[serde(default)]
    pub upload_info: Option<UploadInfo>,
    #[tabled(rename = "URL", display = "opt_dash")]
    #[serde(default)]
    pub url: Option<String>,
}

/// Response from `DELETE /agents/{id}` — full teardown: every container for
/// the agent is destroyed and the catalog row itself is deleted.
#[derive(Debug, Deserialize)]
pub struct DeletedAgent {
    #[serde(default)]
    pub containers_stopped: usize,
    #[serde(default)]
    pub runtime_errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ContainerStatus {
    pub container_id: String,
    pub state: String,
    #[serde(default)]
    pub replicas_live: u32,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateQueued {
    pub build_id: String,
    pub agent_id: String,
    pub new_version: String,
    pub previous_version: String,
    pub status: String,
}

#[derive(Debug, Deserialize, Tabled)]
pub struct AgentVersion {
    #[tabled(rename = "VERSION")]
    pub version: String,
    #[tabled(rename = "STATUS")]
    pub status: String,
    #[tabled(rename = "ACTIVE")]
    pub is_active: bool,
    #[tabled(rename = "CAN ROLLBACK")]
    pub can_rollback: bool,
    #[tabled(rename = "PREV VERSION", display = "opt_dash")]
    #[serde(default)]
    pub previous_version: Option<String>,
    #[tabled(rename = "CHANGELOG", display = "opt_dash")]
    #[serde(default)]
    pub changelog: Option<String>,
    #[tabled(rename = "CREATED")]
    pub created_at: String,
}

impl Client {
    /// Fetches every version ever recorded for an agent — active and
    /// archived. Used to check a chosen version against the full history,
    /// not just what's currently live.
    pub fn version_history(&self, agent_id: &str) -> Result<Vec<AgentVersion>> {
        let raw: serde_json::Value = self.get_json(&format!("/agents/{agent_id}/versions"))?;
        unwrap_data(raw)
    }

    /// Like [`Client::version_history`], but just the version strings that
    /// were actually deployed at some point (excludes `status = "pushed"` —
    /// an image `nasiko push` made available but never deployed isn't a real
    /// reuse yet, so `deploy`/`push` must still be able to claim it as a
    /// first deploy without needing `--overwrite`).
    ///
    /// Propagates a fetch failure rather than falling back to an empty list —
    /// callers use this to reject reusing an already-used version, so failing
    /// open here would treat every version as unused and let a duplicate
    /// slip through (see `push`/`deploy`'s `used_version_context`).
    pub fn used_versions(&self, agent_id: &str) -> Result<Vec<String>> {
        Ok(self
            .version_history(agent_id)?
            .into_iter()
            .filter(|v| v.status != "pushed")
            .map(|v| v.version)
            .collect())
    }

    /// The exact history status of one specific version ("pushed", "active",
    /// "archived"), or `None` if this version has never been recorded at
    /// all. Unlike [`Client::used_versions`], this does NOT exclude
    /// `"pushed"` rows — `push` needs to see them to reject re-pushing an
    /// already-pushed version instead of silently repointing its registry
    /// tag.
    pub fn version_status(&self, agent_id: &str, version: &str) -> Result<Option<String>> {
        Ok(self
            .version_history(agent_id)?
            .into_iter()
            .find(|v| v.version == version)
            .map(|v| v.status))
    }

    /// Looks up an agent by UUID or name. `None` if it doesn't exist yet.
    pub fn get_agent(&self, id_or_name: &str) -> Result<Option<serde_json::Value>> {
        Ok(self.get_agent_or_status(id_or_name, &[404])?.ok())
    }

    /// [`Client::get_agent`], answering `Ok(Err(status))` for each of `expected`.
    pub fn get_agent_or_status(
        &self,
        id_or_name: &str,
        expected: &[u16],
    ) -> Result<std::result::Result<serde_json::Value, u16>> {
        Ok(self
            .get_json_or_status::<serde_json::Value>(&format!("/agents/{id_or_name}"), expected)?
            .map(|raw| raw.get("data").cloned().unwrap_or(raw)))
    }
}

#[derive(Debug, Serialize)]
pub struct DeploySpec {
    pub image: String,
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub env: std::collections::HashMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub writable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_path: Option<String>,
    /// Workload kind (`acp_coding_agent` for an ACP coding agent). Omitted for an
    /// ordinary HTTP agent, so the server defaults to `agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_kind: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_change_is_named_as_one() {
        // A bare `HTTP 402` reads as a bug.
        let hint = status_hint(402);
        assert!(hint.contains("refused this change"), "got: {hint}");
        // ...and says what still works, so nobody assumes the fleet is down.
        assert!(hint.contains("running agents are unaffected"));
    }

    #[test]
    fn urlencode_escapes_query_text() {
        assert_eq!(urlencode("nutrition planning"), "nutrition%20planning");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencode("safe-_.~"), "safe-_.~");
    }

    // ─── get_json_optional: 404 → None (stale-binding recovery), else normal ────

    #[test]
    fn get_json_optional_none_on_404() {
        // A deleted/never-existed resource (e.g. a stale local agent binding after
        // a DB reset) must come back as None so callers can recover, not error.
        let mut srv = mockito::Server::new();
        let m = srv
            .mock("GET", "/api/agents/ghost")
            .with_status(404)
            .with_body("not found")
            .create();
        let client = Client::for_test(&srv.url(), None);
        let out: Option<serde_json::Value> = client.get_json_optional("/agents/ghost").unwrap();
        assert!(out.is_none());
        m.assert();
    }

    #[test]
    fn get_json_or_status_answers_expected_statuses_and_fails_on_others() {
        let mut srv = mockito::Server::new();
        for (path, status) in [("/api/agents/gone", 404), ("/api/agents/theirs", 403)] {
            srv.mock("GET", path).with_status(status).create();
        }
        srv.mock("GET", "/api/agents/broken")
            .with_status(500)
            .create();
        let client = Client::for_test(&srv.url(), None);
        for (path, status) in [("/agents/gone", 404), ("/agents/theirs", 403)] {
            let out = client
                .get_json_or_status::<serde_json::Value>(path, &[403, 404])
                .unwrap();
            assert_eq!(out.unwrap_err(), status, "{path}");
        }
        assert!(
            client
                .get_json_or_status::<serde_json::Value>("/agents/broken", &[403, 404])
                .is_err()
        );
    }

    #[test]
    fn post_void_or_status_answers_expected_statuses_and_fails_on_others() {
        let mut srv = mockito::Server::new();
        srv.mock("POST", "/api/ok").with_status(204).create();
        srv.mock("POST", "/api/gone").with_status(404).create();
        srv.mock("POST", "/api/broken").with_status(500).create();
        let client = Client::for_test(&srv.url(), None);
        assert!(client.post_void_or_status("/ok", &[404]).unwrap().is_ok());
        assert_eq!(
            client.post_void_or_status("/gone", &[404]).unwrap(),
            Err(404)
        );
        assert!(client.post_void_or_status("/broken", &[404]).is_err());
    }

    #[test]
    fn get_json_optional_some_on_200() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/live")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"live","version":"1.0.0"}"#)
            .create();
        let client = Client::for_test(&srv.url(), None);
        let out: Option<serde_json::Value> = client.get_json_optional("/agents/live").unwrap();
        assert_eq!(out.unwrap()["version"], "1.0.0");
    }

    #[test]
    fn get_json_optional_errors_on_500() {
        // Real failures must still surface — only 404 is treated as "absent".
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/boom")
            .with_status(500)
            .with_body("boom")
            .create();
        let client = Client::for_test(&srv.url(), None);
        let out: Result<Option<serde_json::Value>> = client.get_json_optional("/agents/boom");
        assert!(out.is_err());
    }

    // ─── used_versions: excludes "pushed" rows, propagates fetch failures ───────

    #[test]
    fn used_versions_excludes_pushed_status_rows() {
        // A version `nasiko push` registered but never deployed (`status:
        // "pushed"`) isn't a real reuse yet — `deploy`/`push` must be able to
        // claim it as a first deploy without needing `--overwrite`.
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/a1/versions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data": [
                    {"version": "1.0.0", "status": "active", "is_active": true,
                     "can_rollback": false, "created_at": "2024-01-01T00:00:00Z"},
                    {"version": "2.0.0", "status": "pushed", "is_active": false,
                     "can_rollback": false, "created_at": "2024-01-02T00:00:00Z"}
                ]}"#,
            )
            .create();
        let client = Client::for_test(&srv.url(), None);
        let used = client.used_versions("a1").unwrap();
        assert_eq!(used, vec!["1.0.0".to_string()]);
    }

    #[test]
    fn used_versions_propagates_fetch_failure_instead_of_failing_open() {
        // A network/auth failure must abort the caller, not silently report
        // "no history" — that would let a duplicate version slip through the
        // check in `resolve_deploy_version`.
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/a1/versions")
            .with_status(500)
            .with_body("boom")
            .create();
        let client = Client::for_test(&srv.url(), None);
        assert!(client.used_versions("a1").is_err());
    }

    // ─── version_status: sees "pushed" rows that used_versions hides ───────────

    #[test]
    fn version_status_finds_a_pushed_row() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/a1/versions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data": [
                    {"version": "1.0.0", "status": "active", "is_active": true,
                     "can_rollback": false, "created_at": "2024-01-01T00:00:00Z"},
                    {"version": "2.0.0", "status": "pushed", "is_active": false,
                     "can_rollback": false, "created_at": "2024-01-02T00:00:00Z"}
                ]}"#,
            )
            .create();
        let client = Client::for_test(&srv.url(), None);
        assert_eq!(
            client.version_status("a1", "2.0.0").unwrap(),
            Some("pushed".to_string())
        );
    }

    #[test]
    fn version_status_is_none_for_an_unrecorded_version() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/a1/versions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data": [
                    {"version": "1.0.0", "status": "active", "is_active": true,
                     "can_rollback": false, "created_at": "2024-01-01T00:00:00Z"}
                ]}"#,
            )
            .create();
        let client = Client::for_test(&srv.url(), None);
        assert_eq!(client.version_status("a1", "9.9.9").unwrap(), None);
    }

    #[test]
    fn artifact_parses_relevance_score() {
        let json = r#"{
            "id": "1", "owner": "acme", "name": "nutrition", "version": "1.0.0",
            "artifact_type": "skill", "status": "stable", "score": 0.873
        }"#;
        let a: Artifact = serde_json::from_str(json).unwrap();
        assert_eq!(a.score, Some(0.873));
    }

    #[test]
    fn artifact_score_absent_is_none() {
        let json = r#"{
            "id": "1", "owner": "acme", "name": "nutrition", "version": "1.0.0",
            "artifact_type": "skill", "status": "stable"
        }"#;
        let a: Artifact = serde_json::from_str(json).unwrap();
        assert_eq!(a.score, None);
    }

    #[test]
    fn search_query_encodes_and_orders_params() {
        let p = search_query(
            Some("healthy eating"),
            Some("skill"),
            Some("a2a"),
            10,
            Some(0.3),
        );
        assert_eq!(
            p,
            "/v1/search?q=healthy%20eating&type=skill&framework=a2a&min_score=0.3&limit=10"
        );
    }

    #[test]
    fn search_query_omits_absent_filters() {
        let p = search_query(Some("taxes"), None, None, 100, None);
        assert_eq!(p, "/v1/search?q=taxes&limit=100");
    }

    #[test]
    fn search_query_browse_has_no_query_param() {
        // `nasiko registry list` path: no query, no score.
        let p = search_query(None, Some("agent"), None, 100, None);
        assert_eq!(p, "/v1/search?type=agent&limit=100");
    }

    #[test]
    fn search_query_escapes_special_chars() {
        let p = search_query(Some("a & b?c"), None, None, 5, None);
        assert_eq!(p, "/v1/search?q=a%20%26%20b%3Fc&limit=5");
    }

    #[test]
    fn blob_put_url_absolute_location_no_query() {
        let url = blob_put_url(
            "https://cp.example.com",
            "https://cp.example.com/v2/repo/blobs/uploads/abc",
            "sha256:deadbeef",
        );
        assert_eq!(
            url,
            "https://cp.example.com/v2/repo/blobs/uploads/abc?digest=sha256:deadbeef"
        );
    }

    #[test]
    fn blob_put_url_absolute_location_with_existing_query() {
        // Regression: registries that return a Location already carrying a query string
        // (e.g. `?_state=xyz`) must get `&digest=...`, not a second `?digest=...`.
        let url = blob_put_url(
            "https://cp.example.com",
            "https://cp.example.com/v2/repo/blobs/uploads/abc?_state=xyz",
            "sha256:deadbeef",
        );
        assert_eq!(
            url,
            "https://cp.example.com/v2/repo/blobs/uploads/abc?_state=xyz&digest=sha256:deadbeef"
        );
    }

    #[test]
    fn blob_put_url_relative_location_no_query() {
        let url = blob_put_url(
            "https://cp.example.com",
            "/v2/repo/blobs/uploads/abc",
            "sha256:deadbeef",
        );
        assert_eq!(
            url,
            "https://cp.example.com/v2/repo/blobs/uploads/abc?digest=sha256:deadbeef"
        );
    }

    #[test]
    fn blob_put_url_relative_location_with_existing_query() {
        let url = blob_put_url(
            "https://cp.example.com",
            "/v2/repo/blobs/uploads/abc?_state=xyz",
            "sha256:deadbeef",
        );
        assert_eq!(
            url,
            "https://cp.example.com/v2/repo/blobs/uploads/abc?_state=xyz&digest=sha256:deadbeef"
        );
    }

    // ─── upload_mcp_connector_zip / poll_mcp_build_status (Step 14) ────────────

    fn write_temp_zip(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, b"not a real zip, just bytes for the multipart body").unwrap();
        path
    }

    #[test]
    fn upload_mcp_connector_zip_sends_multipart_and_returns_ids() {
        let zip_path = write_temp_zip("nasiko-cli-test-upload.zip");
        let mut srv = mockito::Server::new();
        srv.mock("POST", "/api/mcp/connectors/upload")
            .match_header("content-type", mockito::Matcher::Regex("multipart/form-data.*".into()))
            .with_status(202)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"connector_id":"c-1","build_id":"b-1"},"status_code":202,"message":"MCP server build queued"}"#)
            .create();
        let client = Client::for_test(&srv.url(), None);
        let env =
            std::collections::HashMap::from([("STRIPE_KEY".to_string(), "sk_test".to_string())]);
        let queued = client
            .upload_mcp_connector_zip(&zip_path, "my-server", "v1", &env)
            .unwrap();
        assert_eq!(queued.connector_id, "c-1");
        assert_eq!(queued.build_id, "b-1");
        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn upload_mcp_connector_zip_errors_when_zip_path_missing() {
        let client = Client::for_test("http://127.0.0.1:1", None);
        let missing = std::env::temp_dir().join("nasiko-cli-test-does-not-exist.zip");
        let err = client
            .upload_mcp_connector_zip(
                &missing,
                "my-server",
                "v1",
                &std::collections::HashMap::new(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("cannot read"), "got: {err}");
    }

    #[test]
    fn poll_mcp_build_status_returns_ok_once_running() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/mcp/connectors/uploads/b-1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"upload_id":"b-1","connector_id":"c-1","connector_name":"my-server","status":"success"},"status_code":200,"message":"upload status retrieved successfully"}"#)
            .create();
        let client = Client::for_test(&srv.url(), None);
        client.poll_mcp_build_status("b-1").unwrap();
    }

    #[test]
    fn poll_mcp_build_status_errors_with_message_on_failed() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/mcp/connectors/uploads/b-1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"upload_id":"b-1","connector_id":null,"connector_name":"my-server","status":"failed","error_message":"no Dockerfile found"},"status_code":200,"message":"upload status retrieved successfully"}"#)
            .create();
        let client = Client::for_test(&srv.url(), None);
        let err = client.poll_mcp_build_status("b-1").unwrap_err();
        assert!(
            err.to_string().contains("no Dockerfile found"),
            "got: {err}"
        );
    }

    #[test]
    fn image_namespace_returns_namespace_on_200() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/image-namespace")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"namespace":"u-a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4"}"#)
            .create();
        let client = Client::for_test(&srv.url(), Some("token"));
        let namespace = client.image_namespace().unwrap();
        assert_eq!(
            namespace,
            Some("u-a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4".to_string())
        );
    }

    #[test]
    fn image_namespace_returns_none_on_404() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/image-namespace")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        let client = Client::for_test(&srv.url(), Some("token"));
        let namespace = client.image_namespace().unwrap();
        assert_eq!(namespace, None);
    }

    /// A failed upload used to say only "upload and deploy failed"; the end of the build's own
    /// output, which the server keeps with the upload, now follows it.
    #[test]
    fn a_failed_build_shows_the_tail_of_its_build_output() {
        let mut srv = mockito::Server::new();
        let status = srv
            .mock("GET", "/api/agents/uploads/b-1")
            .with_body(
                serde_json::json!({
                    "error_details": ["upload and deploy failed"],
                    "build_log_tail": "step 40\nerror[E0425]: cannot find value `x`",
                })
                .to_string(),
            )
            .create();
        let client = Client::for_test(&srv.url(), None);

        let message = client.build_failure_message("b-1");

        assert_eq!(
            message,
            "build b-1 failed: upload and deploy failed\n\nlast lines of the build output:\n\
             step 40\nerror[E0425]: cannot find value `x`"
        );
        status.assert();
    }

    #[test]
    fn build_output_is_printed_without_terminal_escapes() {
        assert_eq!(
            printable_log("\u{1b}[31merror\u{1b}[0m\n\tat x\u{1b}]0;title\u{7}"),
            "[31merror[0m\n\tat x]0;title"
        );
    }

    #[test]
    fn a_failed_build_without_stored_output_shows_the_detail_alone() {
        let mut srv = mockito::Server::new();
        srv.mock("GET", "/api/agents/uploads/b-2")
            .with_body(serde_json::json!({"error_details": ["no Dockerfile found"]}).to_string())
            .create();
        let client = Client::for_test(&srv.url(), None);

        assert_eq!(
            client.build_failure_message("b-2"),
            "build b-2 failed: no Dockerfile found"
        );
    }
}
