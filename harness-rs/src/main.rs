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
    let cli = Cli::parse();
    // ACP owns stdout (JSON-RPC), so it logs to stderr only. A2A uses the shared
    // OTLP setup (traces + metrics when OTEL_EXPORTER_OTLP_ENDPOINT is set).
    match cli.cmd {
        Cmd::Acp => tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init(),
        Cmd::A2a { .. } => {
            let mut tc = nasiko_observability::TelemetryConfig::from_env();
            if std::env::var("OTEL_SERVICE_NAME").is_err() {
                tc.service_name = "nasiko-harness".into();
            }
            nasiko_observability::init_telemetry(&tc);
        }
    }
    let cfg = HarnessConfig::from_env()?;
    match cli.cmd {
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
