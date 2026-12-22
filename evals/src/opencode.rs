//! The replayed agent, opencode: its config, and reading its session export.
//!
//! opencode talks OpenAI-style chat completions to the eval gateway, which forwards to the
//! Nasiko router; the router serves whatever model is pinned on the eval identity, so the model
//! opencode names is just `router` (the same pattern `nasiko connect opencode` uses).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cost::TokenUsage;

/// Inputs of the agent's `opencode.json`.
pub struct AgentConfig {
    pub context_tokens: u32,
    pub output_tokens: u32,
    /// Agent steps before opencode tells the model to stop using tools.
    pub max_steps: u32,
}

/// The provider id and model id opencode is pointed at: `--model eval/router`.
pub const MODEL_ARG: &str = "eval/router";

/// The `opencode.json` for one attempt. Secrets are not in it: the base URL and the per-attempt
/// gateway secret come from env (`{env:…}` is resolved by opencode).
///
/// opencode's `title` agent is disabled: it makes one extra model call per session (through
/// `small_model`, so the router counts it) that the session export leaves out, which made the
/// router's count exceed the agent's on every attempt. With it gone the two counts match exactly.
pub fn config_json(cfg: &AgentConfig) -> Value {
    json!({
        "$schema": "https://opencode.ai/config.json",
        "provider": {
            "eval": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Nasiko router (via eval gateway)",
                "options": {
                    "baseURL": "{env:OPENAI_BASE_URL}",
                    "apiKey": "unused-gateway-adds-key",
                    "headers": { "x-eval-secret": "{env:EVAL_GATEWAY_SECRET}" },
                    "timeout": 600000,
                    "chunkTimeout": 120000
                },
                "models": {
                    "router": {
                        "name": "Nasiko Router",
                        "tool_call": true,
                        "limit": { "context": cfg.context_tokens, "output": cfg.output_tokens }
                    }
                }
            }
        },
        "model": MODEL_ARG,
        "small_model": MODEL_ARG,
        "agent": {
            "build": { "steps": cfg.max_steps },
            "title": { "disable": true }
        },
        "permission": {
            "edit": "allow", "bash": "allow", "doom_loop": "allow",
            "webfetch": "deny", "websearch": "deny", "external_directory": "deny", "task": "deny"
        },
        "autoupdate": false,
        "share": "disabled",
        "snapshot": false
    })
}

/// Where [`token_config_json`] reads the router's base URL and the attempt's token from.
pub const ROUTER_URL_ENV: &str = "NASIKO_ROUTER_URL";
pub const ROUTER_TOKEN_ENV: &str = "NASIKO_ROUTER_TOKEN";

/// [`config_json`] for an attempt the server runs: opencode calls the router directly (through a
/// network that reaches nothing else) with the attempt's own token, which names the attempt and
/// the model, so no gateway adds a key or a tag.
pub fn token_config_json(cfg: &AgentConfig) -> Value {
    let mut value = config_json(cfg);
    let provider = &mut value["provider"]["eval"];
    provider["name"] = json!("Nasiko router");
    provider["options"] = json!({
        "baseURL": format!("{{env:{ROUTER_URL_ENV}}}"),
        "apiKey": format!("{{env:{ROUTER_TOKEN_ENV}}}"),
        "timeout": 600000,
        "chunkTimeout": 120000
    });
    value
}

/// What opencode's own record says about one run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentRecord {
    pub steps: u32,
    pub tool_calls: u32,
    pub usage: TokenUsage,
    pub errors: Vec<String>,
    /// Whether the last step ended because the step limit was reached.
    pub hit_step_limit: bool,
    /// Whether the run ended on an error from the router or the provider behind it (a rate
    /// limit, an outage, a rejected key) rather than anything the model did.
    pub provider_failed: bool,
}

#[derive(Deserialize)]
struct Export {
    #[serde(default)]
    messages: Vec<ExportMessage>,
}

#[derive(Deserialize)]
struct ExportMessage {
    #[serde(default)]
    info: Value,
    #[serde(default)]
    parts: Vec<Value>,
}

/// Reads `opencode export <session>` output. Token counts come from the `step-finish` parts
/// (input already excludes cache reads and writes, output excludes reasoning).
pub fn parse_export(text: &str) -> Result<AgentRecord, serde_json::Error> {
    let export: Export = serde_json::from_str(text)?;
    let mut record = AgentRecord::default();
    for message in &export.messages {
        if let Some(err) = message.info.get("error") {
            record.errors.push(err.to_string());
        }
        for part in &message.parts {
            match part.get("type").and_then(Value::as_str) {
                Some("step-finish") => {
                    record.steps += 1;
                    record.usage.add(&step_tokens(part));
                    record.hit_step_limit =
                        part.get("reason").and_then(Value::as_str) == Some("max-steps");
                }
                Some("tool") => record.tool_calls += 1,
                _ => {}
            }
        }
    }
    // Only the last message counts: an error opencode retried past did not end the run.
    record.provider_failed = export
        .messages
        .last()
        .and_then(|m| m.info.get("error"))
        .is_some_and(is_provider_error);
    Ok(record)
}

/// One line of what the agent did, for a person reading the attempt: a tool call (depth 0) or
/// the text it wrote when it called no tool, and under it (depth 1) a tool's error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub depth: u8,
    pub text: String,
    /// Wall time of the tool call, when the export records it.
    pub secs: Option<f64>,
    /// Tokens (input, output and cache) of the model step that made the call; on the step's
    /// first line only.
    pub tokens: Option<u64>,
    /// A failed tool call's error line.
    pub warn: bool,
}

/// Longest line kept from a tool title, a command or the agent's text.
const STEP_TEXT_CHARS: usize = 160;

/// The agent's steps from `opencode export <session>`: per model step, one line per tool call
/// (its title, else the tool and its main argument), else its text; a failed call adds its
/// error under it.
pub fn steps(text: &str) -> Result<Vec<Step>, serde_json::Error> {
    let export: Export = serde_json::from_str(text)?;
    let mut steps = Vec::new();
    for message in &export.messages {
        if message.info.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let mut lines: Vec<Step> = Vec::new();
        let mut said = String::new();
        for part in &message.parts {
            match part.get("type").and_then(Value::as_str) {
                Some("tool") => lines.extend(tool_lines(part)),
                Some("text") if said.is_empty() => {
                    said = first_line(part["text"].as_str().unwrap_or_default());
                }
                Some("step-finish") => {
                    if lines.is_empty() && !said.is_empty() {
                        lines.push(line(0, std::mem::take(&mut said), None));
                    }
                    let tokens = step_tokens(part);
                    if let Some(first) = lines.iter_mut().find(|l| l.depth == 0) {
                        first.tokens = Some(
                            tokens.input + tokens.output + tokens.cache_read + tokens.cache_write,
                        );
                    }
                    steps.append(&mut lines);
                    said.clear();
                }
                _ => {}
            }
        }
        // A message cut off before its step finished still shows what it did.
        steps.append(&mut lines);
    }
    Ok(steps)
}

fn tool_lines(part: &Value) -> Vec<Step> {
    let state = &part["state"];
    let tool = part["tool"].as_str().unwrap_or("tool");
    let title = state["title"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .map(first_line)
        .unwrap_or_else(|| {
            let input = &state["input"];
            let arg = ["command", "filePath", "pattern", "path", "url"]
                .iter()
                .find_map(|k| input[*k].as_str());
            first_line(&match arg {
                Some(arg) => format!("{tool} {arg}"),
                None => tool.to_string(),
            })
        });
    let time = &state["time"];
    let secs = match (time["start"].as_f64(), time["end"].as_f64()) {
        (Some(start), Some(end)) if end >= start => Some((end - start) / 1000.0),
        _ => None,
    };
    let mut lines = vec![line(0, title, secs)];
    if state["status"].as_str() == Some("error") {
        let error = first_line(state["error"].as_str().unwrap_or("failed"));
        lines.push(Step {
            warn: true,
            ..line(1, error, None)
        });
    }
    lines
}

fn line(depth: u8, text: String, secs: Option<f64>) -> Step {
    Step {
        depth,
        text,
        secs,
        tokens: None,
        warn: false,
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty());
    let line = line.unwrap_or_default();
    match line.char_indices().nth(STEP_TEXT_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_string(),
    }
}

/// An `APIError` whose HTTP status says the request never reached a model that could answer.
fn is_provider_error(err: &Value) -> bool {
    let status = err["data"]["statusCode"].as_u64().unwrap_or(0);
    err["name"] == "APIError" && (matches!(status, 401 | 403 | 408 | 429) || status >= 500)
}

fn step_tokens(part: &Value) -> TokenUsage {
    let t = &part["tokens"];
    let n = |v: &Value| v.as_f64().unwrap_or(0.0) as u64;
    TokenUsage {
        input: n(&t["input"]),
        output: n(&t["output"]),
        reasoning: n(&t["reasoning"]),
        cache_read: n(&t["cache"]["read"]),
        cache_write: n(&t["cache"]["write"]),
    }
}

/// The session id from opencode's `--format json` event stream (any event carries it).
pub fn session_id_from_events(events: &str) -> Option<String> {
    events.lines().find_map(|l| {
        serde_json::from_str::<Value>(l)
            .ok()?
            .get("sessionID")?
            .as_str()
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_config_reads_url_and_key_from_env_and_sends_no_secret_header() {
        let c = token_config_json(&AgentConfig {
            context_tokens: 1000,
            output_tokens: 100,
            max_steps: 5,
        });
        let options = &c["provider"]["eval"]["options"];
        assert_eq!(options["baseURL"], "{env:NASIKO_ROUTER_URL}");
        assert_eq!(options["apiKey"], "{env:NASIKO_ROUTER_TOKEN}");
        assert!(options.get("headers").is_none());
        assert_eq!(c["agent"]["build"]["steps"], 5);
    }

    #[test]
    fn both_configs_disable_the_uncounted_title_call() {
        let cfg = AgentConfig {
            context_tokens: 1000,
            output_tokens: 100,
            max_steps: 5,
        };
        for c in [config_json(&cfg), token_config_json(&cfg)] {
            assert_eq!(c["agent"]["title"]["disable"], true);
        }
    }

    #[test]
    fn config_points_at_the_router_model_with_limits() {
        let c = config_json(&AgentConfig {
            context_tokens: 32768,
            output_tokens: 4096,
            max_steps: 100,
        });
        assert_eq!(c["model"], "eval/router");
        assert_eq!(
            c["provider"]["eval"]["models"]["router"]["limit"]["output"],
            4096
        );
        assert_eq!(c["agent"]["build"]["steps"], 100);
        assert_eq!(c["permission"]["webfetch"], "deny");
    }

    #[test]
    fn export_steps_and_tokens_are_summed() {
        let export = r#"{"info":{},"messages":[
          {"info":{"role":"user"},"parts":[{"type":"text","text":"hi"}]},
          {"info":{"role":"assistant"},"parts":[
            {"type":"tool","tool":"bash"},
            {"type":"step-finish","reason":"tool-calls","tokens":{"input":100,"output":10,"reasoning":5,"cache":{"read":50,"write":0}}},
            {"type":"step-finish","reason":"stop","tokens":{"input":20,"output":4,"reasoning":0,"cache":{"read":150,"write":0}}}
          ]}]}"#;
        let r = parse_export(export).expect("parses");
        assert_eq!((r.steps, r.tool_calls), (2, 1));
        assert_eq!(r.usage.input, 120);
        assert_eq!(r.usage.cache_read, 200);
        assert!(!r.hit_step_limit);
        assert!(!r.provider_failed);
    }

    #[test]
    fn a_run_that_ends_on_a_provider_error_is_the_provider_failing() {
        // Shape recorded from a run whose Gemini rate limit ran out mid-eval.
        let quota = r#"{"name":"APIError","data":{"message":"Upstream LLM error: provider returned 429","statusCode":429,"isRetryable":true}}"#;
        let export = |errors: [&str; 2]| {
            format!(
                r#"{{"messages":[{{"info":{{"role":"assistant","error":{}}},"parts":[]}},{{"info":{{"role":"assistant","error":{}}},"parts":[]}}]}}"#,
                errors[0], errors[1]
            )
        };
        let r = parse_export(&export(["null", quota])).expect("parses");
        assert!(r.provider_failed);
        // Retried past: a later message ended the run without that error.
        let r = parse_export(&export([quota, "null"])).expect("parses");
        assert!(!r.provider_failed);
        // A request the model made too large is the model's doing.
        let too_big = r#"{"name":"APIError","data":{"statusCode":400}}"#;
        assert!(
            !parse_export(&export(["null", too_big]))
                .unwrap()
                .provider_failed
        );
    }

    #[test]
    fn steps_list_tool_calls_with_their_time_tokens_and_errors() {
        let export = r#"{"info":{},"messages":[
          {"info":{"role":"user"},"parts":[{"type":"text","text":"fix it"}]},
          {"info":{"role":"assistant"},"parts":[
            {"type":"step-start"},
            {"type":"text","text":"Let me look.\nMore."},
            {"type":"tool","tool":"read","state":{"status":"completed","title":"src/lib.rs",
              "input":{"filePath":"/testbed/src/lib.rs"},"time":{"start":1000,"end":3500}}},
            {"type":"tool","tool":"bash","state":{"status":"error","input":{"command":"cargo test"},
              "error":"exit 101\nmore","time":{"start":4000,"end":64000}}},
            {"type":"step-finish","reason":"tool-calls","tokens":{"input":100,"output":10,"reasoning":5,"cache":{"read":50,"write":0}}},
            {"type":"step-start"},
            {"type":"text","text":"Done: the fix is in."},
            {"type":"step-finish","reason":"stop","tokens":{"input":20,"output":4,"reasoning":0,"cache":{"read":0,"write":0}}}
          ]}]}"#;
        let s = steps(export).expect("parses");
        let texts: Vec<(u8, &str)> = s.iter().map(|l| (l.depth, l.text.as_str())).collect();
        assert_eq!(
            texts,
            vec![
                (0, "src/lib.rs"),
                (0, "bash cargo test"),
                (1, "exit 101"),
                (0, "Done: the fix is in."),
            ]
        );
        assert_eq!(s[0].secs, Some(2.5));
        assert_eq!(s[0].tokens, Some(160));
        assert_eq!(s[1].tokens, None);
        assert!(s[2].warn);
        assert_eq!(s[3].tokens, Some(24));
    }

    #[test]
    fn session_id_is_read_from_events() {
        let events = "not json\n{\"type\":\"step_start\",\"sessionID\":\"ses_1\"}\n";
        assert_eq!(session_id_from_events(events).as_deref(), Some("ses_1"));
    }
}
