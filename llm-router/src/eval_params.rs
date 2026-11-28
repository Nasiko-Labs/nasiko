//! Request parameters a replay eval sets on every call of one setup (reasoning effort,
//! temperature, output limit, top_p), carried in a header the CLI's eval gateway sets.
//!
//! Only the `eval` coding-agent identity, with a token that carries no eval scope (the laptop
//! path), may set them: the gateway overwrites the header on every request, so the agent in the
//! container cannot choose its own. A header that is honoured but malformed is refused, never
//! dropped: a dropped overlay would quietly turn a variant into its base model.

use axum::http::{HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::eval_tag::EVAL_INTEGRATION;
use crate::ir::chat::ChatRequest;
use crate::resolver::ResolvedConfig;

/// The request header carrying the overlay, e.g. `{"effort":"low","temperature":0.2}`.
pub const EVAL_PARAMS_HEADER: &str = "x-nasiko-eval-params";
/// The response header echoing the body keys the router set.
pub const EVAL_PARAMS_APPLIED_HEADER: &str = "x-nasiko-eval-params-applied";

/// The overlay. Mirrors `nasiko_evals::setup::Params`; the router does not depend on that crate,
/// and the header literal is the contract both sides test.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalParams {
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
}

/// What `apply` set: the body keys (echoed to the caller) and the wire names the repair loop
/// must leave alone.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Applied {
    pub body: Map<String, Value>,
    pub locked: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum EvalParamsError {
    #[error("malformed {EVAL_PARAMS_HEADER} header: {0}")]
    Malformed(String),
    #[error("eval parameter {key} is not supported on provider {provider}")]
    Unsupported { key: String, provider: String },
}

/// Reasoning efforts OpenRouter accepts.
const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
/// The one provider that maps `effort` and `top_p`.
const OPENROUTER: &str = "openrouter";

/// The overlay for this call, when the caller is the `eval` identity with an unscoped token and
/// sent a non-empty header. Every other caller's header is ignored.
pub fn eval_params(
    headers: &HeaderMap,
    integration: Option<&str>,
    token_scoped: bool,
) -> Result<Option<EvalParams>, EvalParamsError> {
    if integration != Some(EVAL_INTEGRATION) || token_scoped {
        return Ok(None);
    }
    let Some(raw) = headers.get(EVAL_PARAMS_HEADER) else {
        return Ok(None);
    };
    let text = raw
        .to_str()
        .map_err(|e| EvalParamsError::Malformed(e.to_string()))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let params: EvalParams =
        serde_json::from_str(text).map_err(|e| EvalParamsError::Malformed(e.to_string()))?;
    check(&params)?;
    Ok(Some(params))
}

fn check(p: &EvalParams) -> Result<(), EvalParamsError> {
    let bad = |what: String| Err(EvalParamsError::Malformed(what));
    if let Some(e) = &p.effort
        && !EFFORTS.contains(&e.as_str())
    {
        return bad(format!("effort {e:?} is not one of {}", EFFORTS.join(", ")));
    }
    if let Some(t) = p.temperature
        && !(0.0..=2.0).contains(&t)
    {
        return bad(format!("temperature {t} is outside 0 to 2"));
    }
    if p.max_tokens == Some(0) {
        return bad("max_tokens must be at least 1".into());
    }
    if let Some(top) = p.top_p
        && !(top > 0.0 && top <= 1.0)
    {
        return bad(format!("top_p {top} is outside (0, 1]"));
    }
    Ok(())
}

/// Merges the overlay into the outbound request and the resolved config (the adapters prefer
/// the config), after routing. `effort` and `top_p` are mapped for OpenRouter only; elsewhere
/// they are refused. On OpenRouter, `provider.require_parameters` makes a provider that cannot
/// honour a parameter an error instead of a silent drop.
pub fn apply(
    params: &EvalParams,
    provider: &str,
    req: &mut ChatRequest,
    cfg: &mut ResolvedConfig,
) -> Result<Applied, EvalParamsError> {
    let openrouter = provider == OPENROUTER;
    let unsupported = |key: &str| EvalParamsError::Unsupported {
        key: key.to_string(),
        provider: provider.to_string(),
    };
    if !openrouter {
        if params.effort.is_some() {
            return Err(unsupported("effort"));
        }
        if params.top_p.is_some() {
            return Err(unsupported("top_p"));
        }
    }
    let mut applied = Applied::default();
    if let Some(t) = params.temperature {
        req.temperature = Some(t);
        cfg.temperature = Some(t);
        applied.set("temperature", json!(t), &["temperature"]);
    }
    if let Some(n) = params.max_tokens {
        req.max_tokens = Some(i64::from(n));
        cfg.max_tokens = Some(i64::from(n));
        applied.set(
            "max_tokens",
            json!(n),
            &["max_tokens", "max_completion_tokens"],
        );
    }
    if let Some(effort) = &params.effort {
        req.extra.remove("reasoning_effort");
        let reasoning = json!({ "effort": effort });
        req.extra.insert("reasoning".into(), reasoning.clone());
        applied.set("reasoning", reasoning, &["reasoning", "reasoning_effort"]);
    }
    if let Some(top) = params.top_p {
        req.extra.insert("top_p".into(), json!(top));
        applied.set("top_p", json!(top), &["top_p"]);
    }
    if openrouter && !applied.body.is_empty() {
        let mut provider_prefs = match req.extra.remove("provider") {
            Some(Value::Object(prefs)) => prefs,
            _ => Map::new(),
        };
        provider_prefs.insert("require_parameters".into(), Value::Bool(true));
        req.extra
            .insert("provider".into(), Value::Object(provider_prefs));
        applied.set(
            "provider",
            json!({ "require_parameters": true }),
            &["provider"],
        );
    }
    applied.locked.sort();
    Ok(applied)
}

impl Applied {
    fn set(&mut self, key: &str, value: Value, wire_names: &[&str]) {
        self.body.insert(key.to_string(), value);
        self.locked
            .extend(wire_names.iter().map(|name| name.to_string()));
    }
}

/// Sets the echo header: the compact JSON of the body keys the router set, keys sorted so the
/// text does not depend on how `serde_json` orders a map in this build.
pub fn stamp(headers: &mut HeaderMap, applied: &Applied) {
    let sorted: std::collections::BTreeMap<&String, &Value> = applied.body.iter().collect();
    let echo = serde_json::to_string(&sorted).unwrap_or_default();
    if let Ok(value) = HeaderValue::from_str(&echo) {
        headers.insert(EVAL_PARAMS_APPLIED_HEADER, value);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn headers(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            EVAL_PARAMS_HEADER,
            HeaderValue::from_str(value).expect("ascii"),
        );
        h
    }

    fn parse(value: &str) -> Result<Option<EvalParams>, EvalParamsError> {
        eval_params(&headers(value), Some("eval"), false)
    }

    pub(crate) fn config(provider: &str) -> ResolvedConfig {
        ResolvedConfig {
            agent_id: String::new(),
            compress_enabled: false,
            provider: provider.into(),
            model: "m".into(),
            litellm_model: format!("{provider}/m"),
            api_key: "k".into(),
            fallback_models: vec![],
            temperature: Some(0.7),
            max_tokens: Some(1000),
            has_llm_config: true,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: true,
            coding_integration: Some("eval".into()),
            is_discovered_agent: false,
        }
    }

    pub(crate) fn request(extra: Value) -> ChatRequest {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "temperature": 1.0,
            "max_tokens": 2000
        });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        serde_json::from_value(body).expect("valid request")
    }

    fn params(json: &str) -> EvalParams {
        parse(json).expect("valid").expect("present")
    }

    #[test]
    fn only_the_unscoped_eval_identity_may_set_params() {
        let h = headers(r#"{"effort":"low"}"#);
        assert!(
            eval_params(&h, Some("claude"), false)
                .expect("ignored")
                .is_none()
        );
        assert!(eval_params(&h, None, false).expect("ignored").is_none());
        assert!(
            eval_params(&h, Some("eval"), true)
                .expect("ignored")
                .is_none()
        );
        assert!(
            eval_params(&HeaderMap::new(), Some("eval"), false)
                .expect("absent")
                .is_none()
        );
        assert!(parse("").expect("empty").is_none());
    }

    #[test]
    fn a_malformed_header_is_an_error() {
        for bad in [
            "not json",
            r#"{"foo":1}"#,
            r#"{"effort":"turbo"}"#,
            r#"{"top_p":0}"#,
            r#"{"temperature":2.5}"#,
            r#"{"max_tokens":0}"#,
        ] {
            assert!(
                matches!(parse(bad), Err(EvalParamsError::Malformed(_))),
                "{bad}"
            );
        }
        let p = params(r#"{"effort":"low","temperature":0.2}"#);
        assert_eq!(p.effort.as_deref(), Some("low"));
        assert_eq!(p.temperature, Some(0.2));
    }

    #[test]
    fn openrouter_gets_reasoning_and_requires_parameters() {
        let mut req = request(json!({"reasoning_effort": "low", "provider": {"order": ["x"]}}));
        let mut cfg = config("openrouter");
        apply(
            &params(r#"{"effort":"high"}"#),
            "openrouter",
            &mut req,
            &mut cfg,
        )
        .expect("applies");
        assert_eq!(req.extra.get("reasoning"), Some(&json!({"effort": "high"})));
        assert!(!req.extra.contains_key("reasoning_effort"));
        assert_eq!(
            req.extra.get("provider"),
            Some(&json!({"order": ["x"], "require_parameters": true}))
        );
    }

    #[test]
    fn the_overlay_beats_request_and_config() {
        let mut req = request(json!({}));
        let mut cfg = config("openrouter");
        apply(
            &params(r#"{"temperature":0.2,"max_tokens":500}"#),
            "openrouter",
            &mut req,
            &mut cfg,
        )
        .expect("applies");
        assert_eq!((req.temperature, cfg.temperature), (Some(0.2), Some(0.2)));
        assert_eq!((req.max_tokens, cfg.max_tokens), (Some(500), Some(500)));
    }

    #[test]
    fn effort_on_another_provider_is_refused() {
        let mut cfg = config("anthropic");
        let refused = |json: &str, cfg: &mut ResolvedConfig| {
            apply(&params(json), "anthropic", &mut request(json!({})), cfg)
        };
        assert!(matches!(refused(r#"{"effort":"low"}"#, &mut cfg),
            Err(EvalParamsError::Unsupported { key, .. }) if key == "effort"));
        assert!(matches!(refused(r#"{"top_p":0.5}"#, &mut cfg),
            Err(EvalParamsError::Unsupported { key, .. }) if key == "top_p"));
        let ok = refused(r#"{"temperature":0.2}"#, &mut cfg).expect("temperature works anywhere");
        assert_eq!(ok.body.get("temperature"), Some(&json!(0.2)));
        assert!(!ok.body.contains_key("provider"));
    }

    #[test]
    fn applied_lists_the_locked_wire_names() {
        let applied = apply(
            &params(r#"{"effort":"low","max_tokens":4000}"#),
            "openrouter",
            &mut request(json!({})),
            &mut config("openrouter"),
        )
        .expect("applies");
        assert_eq!(
            applied.locked,
            [
                "max_completion_tokens",
                "max_tokens",
                "provider",
                "reasoning",
                "reasoning_effort"
            ]
        );
        let mut h = HeaderMap::new();
        stamp(&mut h, &applied);
        assert_eq!(
            h.get(EVAL_PARAMS_APPLIED_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(
                r#"{"max_tokens":4000,"provider":{"require_parameters":true},"reasoning":{"effort":"low"}}"#
            )
        );
    }
}
