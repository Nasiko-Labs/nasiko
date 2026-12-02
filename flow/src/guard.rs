use redis::AsyncCommands;

use crate::context::FlowContext;

/// Default wall-clock budget for one flow. Must stay in step with
/// `nasiko_config::Config::flow_timeout_secs`, which is what the server
/// actually builds its `FlowConfig` from.
pub const DEFAULT_FLOW_TIMEOUT_SECS: u64 = 600;

/// Slack between the flow timeout and the Redis state TTL. The guard reads
/// `started_at` out of the flow's Redis key: once that key expires the elapsed
/// check below has nothing to compare against and silently passes, and the
/// depth/fan-out counters reset to zero. The TTL must therefore always outlive
/// the timeout it stores the state for.
pub const FLOW_STATE_TTL_SLACK_SECS: u64 = 60;

/// Decrements `depth` and clamps it at zero in one atomic step.
const DECR_DEPTH_CLAMPED: &str = r#"
local d = redis.call('HINCRBY', KEYS[1], 'depth', -1)
if d < 0 then
  redis.call('HSET', KEYS[1], 'depth', 0)
  d = 0
end
return d
"#;

#[derive(Debug, Clone)]
pub struct FlowConfig {
    pub max_depth: u32,
    pub max_fan_out: u32,
    pub max_flow_tokens: u64,
    pub flow_timeout_secs: u64,
    pub flow_state_ttl_secs: u64,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            max_depth: 5,
            max_fan_out: 20,
            max_flow_tokens: 100_000,
            flow_timeout_secs: DEFAULT_FLOW_TIMEOUT_SECS,
            flow_state_ttl_secs: state_ttl_for(DEFAULT_FLOW_TIMEOUT_SECS),
        }
    }
}

impl FlowConfig {
    pub fn from_env() -> Self {
        let flow_timeout_secs = parse_env("NASIKO_FLOW_TIMEOUT_SECS", DEFAULT_FLOW_TIMEOUT_SECS);
        Self {
            max_depth: parse_env("NASIKO_FLOW_MAX_DEPTH", 5),
            max_fan_out: parse_env("NASIKO_FLOW_MAX_FAN_OUT", 20),
            max_flow_tokens: parse_env("NASIKO_FLOW_MAX_TOKENS", 100_000),
            flow_timeout_secs,
            flow_state_ttl_secs: parse_env(
                "NASIKO_FLOW_STATE_TTL_SECS",
                state_ttl_for(flow_timeout_secs),
            ),
        }
    }
}

/// The Redis state TTL a given flow timeout needs — see
/// [`FLOW_STATE_TTL_SLACK_SECS`] for why it can never be the smaller of the two.
pub const fn state_ttl_for(flow_timeout_secs: u64) -> u64 {
    flow_timeout_secs + FLOW_STATE_TTL_SLACK_SECS
}

fn parse_env<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[derive(Debug, Clone)]
pub enum FlowRejection {
    MaxDepthExceeded {
        depth: u32,
        max: u32,
    },
    CycleDetected {
        agent_id: String,
        chain: Vec<String>,
    },
    MaxFanOutExceeded {
        invocations: u32,
        max: u32,
    },
    TokenBudgetExhausted {
        used: u64,
        max: u64,
    },
    FlowTimeout {
        elapsed_secs: u64,
        max: u64,
    },
    /// Redis (the sole backing store for depth/cycle/fan-out/token state) was
    /// unreachable. Fails CLOSED rather than silently disabling every limit —
    /// the threat model is explicitly unvetted agent/build code, so a Redis
    /// outage must not become an unbounded-recursion/fan-out DoS window.
    GuardUnavailable,
}

impl std::fmt::Display for FlowRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MaxDepthExceeded { depth, max } => {
                write!(f, "max call depth exceeded: {depth}/{max}")
            }
            Self::CycleDetected { agent_id, chain } => {
                write!(
                    f,
                    "cycle detected: agent {agent_id} already in chain {chain:?}"
                )
            }
            Self::MaxFanOutExceeded { invocations, max } => {
                write!(f, "max fan-out exceeded: {invocations}/{max} invocations")
            }
            Self::TokenBudgetExhausted { used, max } => {
                write!(f, "flow token budget exhausted: {used}/{max}")
            }
            Self::FlowTimeout { elapsed_secs, max } => {
                write!(f, "flow timeout: {elapsed_secs}s/{max}s")
            }
            Self::GuardUnavailable => {
                write!(
                    f,
                    "flow guard unavailable (redis unreachable) — failing closed"
                )
            }
        }
    }
}

/// Flow guard that enforces cascade limits using Redis for all state.
#[derive(Clone)]
pub struct FlowGuard {
    config: FlowConfig,
    redis: nasiko_redis::SharedRedis,
}

impl FlowGuard {
    pub fn new(redis: nasiko_redis::SharedRedis, config: FlowConfig) -> Self {
        Self { config, redis }
    }

    pub fn config(&self) -> &FlowConfig {
        &self.config
    }

    pub async fn init_flow(&self, ctx: &FlowContext, root_agent: &str) {
        let key = ctx.redis_key();
        let Some(mut conn) = self.redis.connection().await.ok() else {
            return;
        };

        let now = chrono::Utc::now().to_rfc3339();
        let _: () = redis::cmd("HSET")
            .arg(&key)
            .arg("root_agent")
            .arg(root_agent)
            .arg("depth")
            .arg(0u32)
            .arg("call_chain")
            .arg(root_agent)
            .arg("total_invocations")
            .arg(0u32)
            .arg("total_tokens_used")
            .arg(0u64)
            .arg("started_at")
            .arg(&now)
            .query_async(&mut conn)
            .await
            .unwrap_or(());

        let _: () = conn
            .expire(&key, self.config.flow_state_ttl_secs as i64)
            .await
            .unwrap_or(());
    }

    pub async fn check(
        &self,
        ctx: &FlowContext,
        target_agent_id: &str,
    ) -> Result<(), FlowRejection> {
        let key = ctx.redis_key();
        let Some(mut conn) = self.redis.connection().await.ok() else {
            return Err(FlowRejection::GuardUnavailable);
        };

        let depth: u32 = conn.hget(&key, "depth").await.unwrap_or(0);
        let call_chain_str: String = conn.hget(&key, "call_chain").await.unwrap_or_default();
        let total_invocations: u32 = conn.hget(&key, "total_invocations").await.unwrap_or(0);
        let total_tokens: u64 = conn.hget(&key, "total_tokens_used").await.unwrap_or(0);
        let started_at: Option<String> = conn.hget(&key, "started_at").await.unwrap_or(None);

        let call_chain: Vec<&str> = call_chain_str
            .split(',')
            .filter(|s| !s.is_empty())
            .collect();

        if depth >= self.config.max_depth {
            return Err(FlowRejection::MaxDepthExceeded {
                depth,
                max: self.config.max_depth,
            });
        }

        if call_chain.contains(&target_agent_id) {
            return Err(FlowRejection::CycleDetected {
                agent_id: target_agent_id.to_string(),
                chain: call_chain.iter().map(|s| s.to_string()).collect(),
            });
        }

        if total_invocations >= self.config.max_fan_out {
            return Err(FlowRejection::MaxFanOutExceeded {
                invocations: total_invocations,
                max: self.config.max_fan_out,
            });
        }

        if total_tokens >= self.config.max_flow_tokens {
            return Err(FlowRejection::TokenBudgetExhausted {
                used: total_tokens,
                max: self.config.max_flow_tokens,
            });
        }

        if let Some(started_str) = started_at
            && let Ok(started) = chrono::DateTime::parse_from_rfc3339(&started_str)
        {
            let elapsed = chrono::Utc::now()
                .signed_duration_since(started)
                .num_seconds() as u64;
            if elapsed > self.config.flow_timeout_secs {
                return Err(FlowRejection::FlowTimeout {
                    elapsed_secs: elapsed,
                    max: self.config.flow_timeout_secs,
                });
            }
        }

        Ok(())
    }

    pub async fn record_invocation(
        &self,
        ctx: &FlowContext,
        target_agent_id: &str,
    ) -> Result<(), FlowRejection> {
        let key = ctx.redis_key();
        let Some(mut conn) = self.redis.connection().await.ok() else {
            return Err(FlowRejection::GuardUnavailable);
        };

        let invocations: u32 = redis::cmd("HINCRBY")
            .arg(&key)
            .arg("total_invocations")
            .arg(1)
            .query_async(&mut conn)
            .await
            .unwrap_or(1);

        if invocations > self.config.max_fan_out {
            return Err(FlowRejection::MaxFanOutExceeded {
                invocations,
                max: self.config.max_fan_out,
            });
        }

        let depth: u32 = redis::cmd("HINCRBY")
            .arg(&key)
            .arg("depth")
            .arg(1)
            .query_async(&mut conn)
            .await
            .unwrap_or(1);

        let chain: String = conn.hget(&key, "call_chain").await.unwrap_or_default();
        let new_chain = if chain.is_empty() {
            target_agent_id.to_string()
        } else {
            format!("{},{}", chain, target_agent_id)
        };
        let _: () = conn
            .hset(&key, "call_chain", &new_chain)
            .await
            .unwrap_or(());

        let _: () = conn
            .expire(&key, self.config.flow_state_ttl_secs as i64)
            .await
            .unwrap_or(());

        if depth > self.config.max_depth {
            return Err(FlowRejection::MaxDepthExceeded {
                depth,
                max: self.config.max_depth,
            });
        }

        Ok(())
    }

    pub async fn record_tokens(
        &self,
        ctx: &FlowContext,
        tokens_used: u64,
    ) -> Result<u64, FlowRejection> {
        let key = ctx.redis_key();
        let Some(mut conn) = self.redis.connection().await.ok() else {
            return Err(FlowRejection::GuardUnavailable);
        };

        let total_used: u64 = redis::cmd("HINCRBY")
            .arg(&key)
            .arg("total_tokens_used")
            .arg(tokens_used)
            .query_async(&mut conn)
            .await
            .unwrap_or(tokens_used);

        if total_used > self.config.max_flow_tokens {
            return Err(FlowRejection::TokenBudgetExhausted {
                used: total_used,
                max: self.config.max_flow_tokens,
            });
        }

        Ok(self.config.max_flow_tokens.saturating_sub(total_used))
    }

    pub async fn record_return(&self, ctx: &FlowContext) {
        let key = ctx.redis_key();
        let Some(mut conn) = self.redis.connection().await.ok() else {
            return;
        };

        // Never let depth go below zero: an unmatched return (e.g. a direct call after a
        // parallel fan-out) would otherwise store -1, which later reads back as u32::MAX.
        // One atomic script: concurrent returns cannot interleave between decrement and clamp.
        let _: i64 = redis::Script::new(DECR_DEPTH_CLAMPED)
            .key(&key)
            .invoke_async(&mut conn)
            .await
            .unwrap_or(0);

        let chain: String = conn.hget(&key, "call_chain").await.unwrap_or_default();
        if let Some(pos) = chain.rfind(',') {
            let shortened = &chain[..pos];
            let _: () = conn.hset(&key, "call_chain", shortened).await.unwrap_or(());
        } else {
            let _: () = conn.hset(&key, "call_chain", "").await.unwrap_or(());
        }
    }
}
