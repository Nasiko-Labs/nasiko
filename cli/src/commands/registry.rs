use anyhow::{Result, bail};
use tabled::settings::{Alignment, Style};
use tabled::{Table, Tabled};

use crate::api::RegistryClient;
use crate::config;

pub fn connect(url: &str) -> Result<()> {
    let url = url.trim_end_matches('/');

    eprint!("Checking {url}... ");
    let http = ureq::Agent::new_with_defaults();
    let resp = http.get(&format!("{url}/v1/search?limit=1")).call();
    match resp {
        Ok(r) if r.status().as_u16() < 400 => eprintln!("ok"),
        Ok(r) => bail!("registry returned HTTP {}", r.status().as_u16()),
        Err(e) => bail!("cannot reach registry: {e}"),
    }

    config::set_registry_url(url)?;
    println!("Registry connected: {url}");
    Ok(())
}

pub fn disconnect() -> Result<()> {
    config::clear_registry_url()?;
    println!("Registry disconnected.");
    Ok(())
}

pub fn status() -> Result<()> {
    match config::artifact_registry_url() {
        Some(url) => {
            println!("Registry: {url}");
            // Local only — `whoami` asks the registry whether the token still works.
            match config::registry_credentials() {
                Some((user, _)) => println!("Signed in as: {user}"),
                None => {
                    println!("Not signed in (public artifacts only). Run: nasiko registry login")
                }
            }
        }
        None => println!("No registry connected. Run: nasiko registry connect <url>"),
    }
    Ok(())
}

/// Sign in with a publishing token.
///
/// Token-only, like `docker login` against this registry: a token is minted in
/// the registry's web UI (Publishing tokens) and pasted here. The registry is
/// asked who the token belongs to before anything is stored, so a typo, a
/// revoked token or a pasted browser session fails now rather than on the next
/// pull — and the username stored is the registry's answer, not a guess.
///
/// Never taken as a flag: an argument is visible to every user on the host via
/// `ps`. It is prompted for, or read from stdin with `--token-stdin` for CI.
///
/// The registry is the one every other command uses — `NASIKO_REGISTRY_URL`
/// first, then the connected one — and the token is saved bound to it, so a
/// login and the commands after it always talk to the same registry.
pub fn login(token_stdin: bool) -> Result<()> {
    let url = config::artifact_registry_url().ok_or_else(|| {
        anyhow::anyhow!(
            "no registry connected — run `nasiko registry connect <url>` or set \
             NASIKO_REGISTRY_URL first"
        )
    })?;

    let token = if token_stdin {
        let mut raw = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
        raw
    } else {
        println!(
            "Mint a publishing token in the registry's web UI (Publishing tokens), then paste it."
        );
        dialoguer::Password::new()
            .with_prompt(format!("Token for {url}"))
            .interact()?
    };
    let token = token.trim();
    if token.is_empty() {
        bail!("no token given");
    }

    // Bearer carries no username, so the registry names the account itself.
    let probe = RegistryClient::with_auth(&url, Some(format!("Bearer {token}")));
    let account = probe.whoami()?.ok_or_else(|| {
        anyhow::anyhow!(
            "the registry did not accept that token — it may be revoked or expired, or be a \
             browser session rather than a publishing token"
        )
    })?;

    config::save_registry_login(&url, &account.username, token)?;
    println!("Signed in to {url} as {}", account.username);
    Ok(())
}

/// Forget this machine's copy of the token.
pub fn logout() -> Result<()> {
    config::clear_registry_login()?;
    println!("Signed out of the registry on this machine.");
    println!("The token itself stays valid until you revoke it in the registry's web UI.");
    Ok(())
}

/// Ask the registry which account the CLI is acting as.
pub fn whoami() -> Result<()> {
    let client = RegistryClient::new().ok_or_else(|| {
        anyhow::anyhow!("no registry connected — run `nasiko registry connect <url>`")
    })?;
    let from_env = std::env::var("NASIKO_REGISTRY_PASS").is_ok_and(|p| !p.is_empty());
    match client.whoami()? {
        Some(account) => {
            let role = if account.is_superuser {
                " (superuser)"
            } else {
                ""
            };
            let source = if from_env {
                " — from NASIKO_REGISTRY_USER/PASS"
            } else {
                ""
            };
            println!("{}{role}{source}", account.username);
        }
        None if config::registry_credentials().is_some() => bail!(
            "the registry refused the stored login — the token was revoked or expired, or the \
             account's username changed since it was saved. Run `nasiko registry login`"
        ),
        None => println!("Not signed in — acting anonymously (public artifacts only)."),
    }
    Ok(())
}

pub fn search(
    query: Option<&str>,
    artifact_type: Option<&str>,
    framework: Option<&str>,
    top: u32,
    min_score: Option<f32>,
    json: bool,
) -> Result<()> {
    let client = RegistryClient::new().ok_or_else(|| {
        anyhow::anyhow!("no registry connected — run `nasiko registry connect <url>`")
    })?;

    let results = client.search_opts(query, artifact_type, framework, top, min_score)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(());
    }

    if results.is_empty() {
        println!("No results found.");
        return Ok(());
    }

    // Semantic results carry a relevance score; browse/keyword results don't.
    let scored = results.iter().any(|a| a.score.is_some());

    // Highlight the top match when ranking semantically.
    if scored
        && query.is_some()
        && let Some(best) = results.first()
    {
        let pct = best.score.map(|s| (s * 100.0).round() as i32).unwrap_or(0);
        println!(
            "Top match: {}/{}:{}  ({pct}% relevant)\n",
            best.owner, best.name, best.version
        );
    }

    if scored {
        let rows: Vec<ScoredArtifactRow> = results.iter().map(ScoredArtifactRow::from).collect();
        println!(
            "{}",
            Table::new(rows)
                .with(Style::blank())
                .with(Alignment::left())
        );
    } else {
        let rows: Vec<ArtifactRow> = results.iter().map(ArtifactRow::from).collect();
        println!(
            "{}",
            Table::new(rows)
                .with(Style::blank())
                .with(Alignment::left())
        );
    }
    // println!("\n{} result(s)", results.len());
    Ok(())
}

#[derive(Tabled)]
struct ScoredArtifactRow {
    #[tabled(rename = "SCORE")]
    score: String,
    #[tabled(rename = "ARTIFACT")]
    artifact: String,
    #[tabled(rename = "TYPE")]
    artifact_type: String,
    #[tabled(rename = "FRAMEWORK")]
    framework: String,
    #[tabled(rename = "DESCRIPTION")]
    description: String,
    #[tabled(rename = "TAGS")]
    tags: String,
}

impl From<&crate::api::Artifact> for ScoredArtifactRow {
    fn from(artifact: &crate::api::Artifact) -> Self {
        let desc = artifact.description.as_deref().unwrap_or("—");
        let tags = if artifact.tags.is_empty() {
            "—".to_string()
        } else {
            artifact.tags.join(", ")
        };
        let score = artifact
            .score
            .map(|s| format!("{:.0}%", s * 100.0))
            .unwrap_or_else(|| "—".to_string());
        let description = crate::util::truncate_with_ellipsis(desc, 47);
        ScoredArtifactRow {
            score,
            artifact: format!("{}/{}:{}", artifact.owner, artifact.name, artifact.version),
            artifact_type: artifact.artifact_type.clone(),
            framework: artifact.framework.clone().unwrap_or_else(|| "—".into()),
            description,
            tags,
        }
    }
}

#[derive(Tabled)]
pub(crate) struct ArtifactRow {
    #[tabled(rename = "ARTIFACT")]
    artifact: String,
    #[tabled(rename = "TYPE")]
    artifact_type: String,
    #[tabled(rename = "FRAMEWORK")]
    framework: String,
    #[tabled(rename = "DESCRIPTION")]
    description: String,
    #[tabled(rename = "TAGS")]
    tags: String,
}

impl From<&crate::api::Artifact> for ArtifactRow {
    fn from(artifact: &crate::api::Artifact) -> Self {
        let desc = artifact.description.as_deref().unwrap_or("—");
        let tags = if artifact.tags.is_empty() {
            "—".to_string()
        } else {
            artifact.tags.join(", ")
        };
        let description = crate::util::truncate_with_ellipsis(desc, 57);
        ArtifactRow {
            artifact: format!("{}/{}:{}", artifact.owner, artifact.name, artifact.version),
            artifact_type: artifact.artifact_type.clone(),
            framework: artifact.framework.clone().unwrap_or_else(|| "—".into()),
            description,
            tags,
        }
    }
}

pub fn list(artifact_type: Option<&str>, json: bool) -> Result<()> {
    search(None, artifact_type, None, 100, None, json)
}
