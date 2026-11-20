//! `nasiko-harness` binary: CLI parsing and wiring only.

use clap::{Parser, Subcommand};
use nasiko_harness::{a2a, acp, config::HarnessConfig};

#[derive(Parser)]
#[command(name = "nasiko-harness", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the Agent Client Protocol on stdio.
    Acp,
    /// Serve A2A JSON-RPC over HTTP.
    A2a {
        #[arg(long, default_value = "0.0.0.0:8080")]
        listen: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let cfg = HarnessConfig::from_env()?;
    match Cli::parse().cmd {
        Cmd::Acp => acp::serve(cfg, agent_client_protocol::Stdio::new()).await,
        Cmd::A2a { listen } => {
            let root = match &cfg.workspace {
                Some(p) => p.clone(),
                None => std::env::current_dir()?,
            };
            let state = a2a::AppState {
                cfg,
                root,
                name: "nasiko-harness".into(),
                url: format!("http://{listen}/"),
            };
            a2a::serve(state, &listen).await
        }
    }
}
