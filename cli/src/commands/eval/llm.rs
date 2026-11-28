//! Chat calls for prompts P1 and P3, through the Nasiko router as the `eval` identity, each
//! tagged with an attempt tag so the router counts what building the dataset cost.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use nasiko_evals::prompt::ChatPrompt;
use serde_json::{Value, json};

use super::router::{ATTEMPT_HEADER, RouterClient};
use super::store::ModelEntry;

/// Longest wait for one completion (local models can be slow).
const CALL_TIMEOUT: Duration = Duration::from_secs(900);
/// The request header carrying a setup's parameters (the router's `eval_params`).
pub const PARAMS_HEADER: &str = "x-nasiko-eval-params";
/// The response header in which the router echoes the parameters it applied.
pub const PARAMS_APPLIED_HEADER: &str = "x-nasiko-eval-params-applied";

/// Calls one pinned model through the router.
pub struct LlmClient<'a> {
    router: &'a RouterClient,
    agent_id: String,
    http: ureq::Agent,
    params: Option<String>,
}

/// A completion's text and the router's echo of the parameters it applied.
pub struct Reply {
    pub text: String,
    pub params_applied: Option<String>,
}

/// What the router sent for the parameters `asked`: `None` when none were asked; an error
/// when asked and not echoed (a router older than the CLI), so a variant never silently runs
/// as its base model.
pub fn check_echo(asked: Option<&str>, reply: &Reply) -> Result<Option<Value>> {
    let Some(asked) = asked else {
        return Ok(None);
    };
    let echo = reply.params_applied.as_deref().with_context(|| {
        format!(
            "the router did not apply the eval parameters {asked} (it may be older than this CLI)"
        )
    })?;
    let sent = serde_json::from_str(echo)
        .with_context(|| format!("the router's {PARAMS_APPLIED_HEADER} header is not JSON"))?;
    Ok(Some(sent))
}

impl<'a> LlmClient<'a> {
    /// Pins the eval identity to `model` and gets ready to call it.
    pub fn pinned(router: &'a RouterClient, short: &str, model: &ModelEntry) -> Result<Self> {
        let agent_id = router.ensure_eval_agent()?;
        router.pin_model(&agent_id, short, model)?;
        Ok(Self {
            router,
            agent_id,
            http: ureq::Agent::new_with_config(
                ureq::config::Config::builder()
                    .timeout_global(Some(CALL_TIMEOUT))
                    .http_status_as_error(false)
                    .build(),
            ),
            params: None,
        })
    }

    /// Sends `params` (the `x-nasiko-eval-params` value) with every call.
    pub fn with_params(self, params: Option<String>) -> Self {
        Self { params, ..self }
    }

    /// One chat completion's text; `tag` is the attempt tag the router stores with the call.
    pub fn complete(&self, prompt: &ChatPrompt, tag: &str) -> Result<String> {
        Ok(self.call(prompt, tag)?.text)
    }

    /// One chat completion, with the router's echo of the parameters it applied.
    pub fn call(&self, prompt: &ChatPrompt, tag: &str) -> Result<Reply> {
        let token = self.router.mint_token(&self.agent_id)?;
        let url = format!("{}/chat/completions", self.router.router_base());
        let body = request_body(prompt, self.params.as_deref());
        let mut request = self
            .http
            .post(&url)
            .header("Authorization", &format!("Bearer {}", token.token))
            .header(ATTEMPT_HEADER, tag);
        if let Some(params) = &self.params {
            request = request.header(PARAMS_HEADER, params);
        }
        let mut resp = request
            .send_json(&body)
            .with_context(|| format!("could not reach the Nasiko router at {url}"))?;
        let params_applied = resp
            .headers()
            .get(PARAMS_APPLIED_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string()?;
        if status >= 400 {
            bail!(
                "router answered {status}: {}",
                text.chars().take(400).collect::<String>()
            );
        }
        Ok(Reply {
            text: reply_text(&text)?,
            params_applied,
        })
    }
}

/// A chat request for `prompt`. With eval parameters the call carries no temperature of its
/// own: the setup's parameters are the only ones the router applies, and a provider that must
/// honour every parameter may refuse a temperature alongside reasoning effort.
fn request_body(prompt: &ChatPrompt, params: Option<&str>) -> Value {
    let mut body = json!({
        "model": "router",
        "messages": [
            {"role": "system", "content": prompt.system},
            {"role": "user", "content": prompt.user},
        ],
    });
    if params.is_none() {
        body["temperature"] = json!(0);
    }
    body
}

/// The assistant text of an OpenAI-style chat completion.
fn reply_text(body: &str) -> Result<String> {
    let v: Value = serde_json::from_str(body).context("the router's reply is not JSON")?;
    v["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_string)
        .context("the router's reply has no message content")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_first_choice() {
        let body =
            r#"{"choices":[{"message":{"role":"assistant","content":"{\"status\":\"OK\"}"}}]}"#;
        assert_eq!(reply_text(body).expect("text"), "{\"status\":\"OK\"}");
        assert!(reply_text("{}").is_err());
    }

    #[test]
    fn a_call_with_eval_params_sets_no_temperature_of_its_own() {
        let prompt = ChatPrompt {
            system: "s".into(),
            user: "u".into(),
        };
        assert_eq!(request_body(&prompt, None)["temperature"], 0);
        assert!(
            request_body(&prompt, Some(r#"{"effort":"low"}"#))
                .get("temperature")
                .is_none()
        );
    }

    #[test]
    fn a_reply_without_the_echo_fails_a_variant_preflight() {
        let reply = |applied: Option<&str>| Reply {
            text: "ok".into(),
            params_applied: applied.map(str::to_string),
        };
        let asked = Some(r#"{"effort":"low"}"#);
        assert!(check_echo(asked, &reply(None)).is_err());
        let echoed = r#"{"reasoning":{"effort":"low"}}"#;
        assert_eq!(
            check_echo(asked, &reply(Some(echoed))).expect("applied"),
            Some(json!({"reasoning": {"effort": "low"}}))
        );
        assert_eq!(
            check_echo(None, &reply(Some(echoed))).expect("not asked"),
            None
        );
        assert_eq!(check_echo(None, &reply(None)).expect("not asked"), None);
    }
}
