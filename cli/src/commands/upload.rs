use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

use crate::api::Client;

/// The workload kind of an ACP coding agent, as the server stores it.
const CODING_AGENT_KIND: &str = "acp_coding_agent";

/// Upload a directory or .zip file to the active cluster.
///
/// The server builds the Docker image and deploys it — no local Docker required.
///
/// Flow:
/// 0. A directory is checked by Agent X-ray first; Doctor may fix it (`xray_doctor`)
/// 1. Resolve source: directory (auto-zipped) or .zip file
/// 2. Read name/version from AgentCard.json if not provided via flags
/// 3. POST multipart to /api/agents/upload → 202 Accepted + build_id
/// 4. Stream build status via SSE until success or failure
#[allow(clippy::too_many_arguments)]
pub fn upload(
    source: &str,
    name: Option<&str>,
    version: Option<&str>,
    port: u16,
    env_file: Option<&str>,
    env_args: &[String],
    writable: bool,
    writable_path: Option<&str>,
    coding_agent: bool,
    hitl: Option<bool>,
    fix: bool,
) -> Result<()> {
    let source_path = Path::new(source);

    if !source_path.exists() {
        bail!("'{}' does not exist", source);
    }

    let env = parse_env(env_file, env_args)?;

    // Flag wins; a directory source's AgentCard.json `workloadKind` is the
    // default (a `.zip` source has no card readable here, so only the flag
    // applies). `None` → the server defaults to `agent`.
    let workload_kind = resolve_upload_workload_kind(coding_agent, source_path);

    // ── Agent X-ray, and Doctor when the developer lets it fix the folder ───
    // A `.zip` has no folder to fix: the server checks it. A coding agent serves no port.
    if source_path.is_dir()
        && workload_kind.as_deref() != Some(CODING_AGENT_KIND)
        && crate::xray_doctor::before_sending(source_path, &[port], fix)?
            == crate::xray_doctor::Next::Stop
    {
        return Ok(());
    }

    // ── Resolve name and version ─────────────────────────────────────────────
    let (resolved_name, resolved_version) = resolve_name_version(source_path, name, version)?;

    // Checked on the source directory directly, before it's zipped below — cheaper than
    // re-scanning the freshly built archive, and reuses `deploy.rs`'s own directory-walk
    // implementation instead of duplicating it. Only meaningful for a directory source: a source
    // that's already a `.zip` has nothing to walk, so it falls back to the zip-entry scan below
    // instead (`source_references_mcp_gateway`).
    let dir_hint = source_path
        .is_dir()
        .then(|| crate::util::dir_references_mcp_gateway(source_path));

    // ── Zip directory if needed ──────────────────────────────────────────────
    let (zip_path, is_temp) = if source_path.is_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "nasiko-upload-{}.zip",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        ));
        println!("Zipping '{}'...", source_path.display());
        let status = Command::new("zip")
            .args(["-r", &tmp.to_string_lossy(), "."])
            .current_dir(source_path)
            .status()
            .map_err(|e| anyhow::anyhow!("'zip' not found: {e}. Install with: brew install zip"))?;
        if !status.success() {
            bail!("zip failed for '{}'", source);
        }
        (tmp, true)
    } else if source_path.extension().and_then(|e| e.to_str()) == Some("zip") {
        (source_path.to_path_buf(), false)
    } else {
        bail!(
            "source must be a directory or a .zip file, got: '{}'",
            source
        );
    };

    // ── Upload ───────────────────────────────────────────────────────────────
    let client = Client::from_active_cluster()?;
    println!(
        "Uploading '{}' as {}:{}...",
        zip_path.display(),
        resolved_name,
        resolved_version
    );

    // Checked before the temp zip is cleaned up below — every agent gets an
    // `MCP_GATEWAY_TOKEN` injected unconditionally at deploy time (`oss/server/
    // src/mcp/wiring.rs`), so its mere presence can't tell us whether THIS
    // agent's own code actually calls the gateway. Only the source itself can.
    let references_mcp_gateway =
        dir_hint.unwrap_or_else(|| source_references_mcp_gateway(&zip_path));

    let result = client.upload_agent(
        &zip_path,
        &resolved_name,
        &resolved_version,
        &[port],
        &env,
        // A path implies the mount (mirrors the server-side rule).
        writable || writable_path.is_some(),
        writable_path,
        workload_kind.as_deref(),
        hitl,
    );

    if is_temp {
        let _ = fs::remove_file(&zip_path);
    }

    let queued = result?;
    println!("Status: {}", queued.data.status);
    if let (Some(build_id), Some(agent_id)) = (&queued.data.build_id, &queued.data.agent_id) {
        println!("build_id: {} | agent_id: {}", build_id, agent_id);
        println!("Waiting for server to build and deploy... (this may take a few minutes)");
        client.poll_build_status(build_id)?;
    }
    println!("\nDeployed: {}", queued.data.agent_name);

    if references_mcp_gateway {
        println!(
            "\nThis agent's source references the MCP gateway — to give it tool access:\n\
             \x20 nasiko mcp catalog                                      # find a connector\n\
             \x20 nasiko mcp connect --connector-id <id>                  # connect your account (if not already)\n\
             \x20 nasiko mcp agent-tools enable {} <id>                   # grant this agent access",
            queued.data.agent_name
        );
    }
    Ok(())
}

/// Best-effort scan of the uploaded archive's text entries for a reference to
/// the MCP gateway env vars (`MCP_GATEWAY_URL`/`MCP_GATEWAY_TOKEN`) — the
/// signal that this agent's own code is coded to call `/api/mcp`, as opposed
/// to an agent that never touches it (every agent gets the credential
/// injected regardless, per `oss/server/src/mcp/wiring.rs`, so its presence
/// alone proves nothing). Any read/parse failure is treated as "no reference
/// found" — this is a hint, not a correctness check, so it must never fail
/// the upload itself.
fn source_references_mcp_gateway(zip_path: &Path) -> bool {
    let Ok(file) = fs::File::open(zip_path) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        if entry.is_dir() || entry.size() > 1_000_000 {
            continue;
        }
        let mut contents = String::new();
        use std::io::Read;
        if entry.read_to_string(&mut contents).is_err() {
            continue;
        }
        if contents.contains("MCP_GATEWAY_URL") || contents.contains("MCP_GATEWAY_TOKEN") {
            return true;
        }
    }
    false
}

fn resolve_name_version(
    source: &Path,
    name_flag: Option<&str>,
    version_flag: Option<&str>,
) -> Result<(String, String)> {
    // Try reading AgentCard.json for the name field (version covered by detect_version_from_source).
    let card_name: Option<String> = if source.is_dir() {
        let card_path = source.join("AgentCard.json");
        if card_path.exists() {
            fs::read_to_string(&card_path)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|c| c.get("name")?.as_str().map(String::from))
        } else {
            None
        }
    } else {
        None
    };

    let name = name_flag
        .map(String::from)
        .or(card_name)
        .or_else(|| {
            source
                .file_stem()
                .and_then(|n| n.to_str())
                .map(|n| n.replace([' ', '/'], "-"))
        })
        .unwrap_or_else(|| "agent".into());

    if name.is_empty() {
        bail!("agent name is required (use --name or add 'name' to AgentCard.json)");
    }

    // Version: flag → AgentCard.json / pyproject.toml / Cargo.toml → "0.1.0"
    let version = version_flag
        .map(String::from)
        .or_else(|| crate::util::detect_version_from_source(source))
        .unwrap_or_else(|| "0.1.0".into());

    Ok((name, version))
}

/// Resolve the workload kind for an upload: an explicit `--coding-agent` flag
/// wins; otherwise a directory source's `AgentCard.json` `workloadKind` is the
/// default. A `.zip` source has no card readable here, so only the flag applies.
/// `None` → the server defaults the column to `agent`.
fn resolve_upload_workload_kind(coding_agent: bool, source: &Path) -> Option<String> {
    if coding_agent {
        return Some(CODING_AGENT_KIND.to_owned());
    }
    if source.is_dir() {
        let card_path = source.join("AgentCard.json");
        if card_path.exists() {
            return fs::read_to_string(&card_path)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|c| c.get("workloadKind")?.as_str().map(String::from))
                .filter(|s| !s.is_empty());
        }
    }
    None
}

fn parse_env(env_file: Option<&str>, env_args: &[String]) -> Result<HashMap<String, String>> {
    let mut env = HashMap::new();

    if let Some(path) = env_file {
        let content = fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read env file '{}': {e}", path))?;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                env.insert(
                    key.trim().to_string(),
                    value.trim_matches('"').trim_matches('\'').to_string(),
                );
            }
        }
    }

    for arg in env_args {
        if let Some((key, value)) = arg.split_once('=') {
            env.insert(key.to_string(), value.to_string());
        } else {
            bail!("invalid env format: '{}' (expected KEY=VALUE)", arg);
        }
    }

    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_agent_flag_marks_the_upload_without_touching_disk() {
        // The flag wins regardless of the source (no card read needed).
        assert_eq!(
            resolve_upload_workload_kind(true, Path::new("/no/such/path")).as_deref(),
            Some("acp_coding_agent")
        );
    }

    #[test]
    fn no_flag_and_no_readable_card_means_ordinary_agent() {
        // A non-directory source (e.g. a .zip) or a dir without AgentCard.json
        // yields None, so the server defaults the column to `agent`.
        assert_eq!(
            resolve_upload_workload_kind(false, Path::new("/no/such/path")),
            None
        );
    }

    #[test]
    fn directory_card_workload_kind_is_the_default() {
        // A directory source whose AgentCard.json declares a coding agent is
        // registered as one even without the flag.
        let dir =
            std::env::temp_dir().join(format!("nasiko-upload-wk-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("AgentCard.json"),
            r#"{"name":"c","workloadKind":"acp_coding_agent"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_upload_workload_kind(false, &dir).as_deref(),
            Some("acp_coding_agent")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
