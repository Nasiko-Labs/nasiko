//! How a source directory becomes a published artifact: which file describes
//! it, the name and version it goes up under, and the OCI manifest and
//! annotations it carries.
//!
//! One copy for every publisher — a CLI publishing from a laptop, or a
//! registry publishing an upload on the server — because what reads these
//! annotations is everywhere: `nasiko new` takes the language and streaming
//! flag from them, the catalog lists templates by them, and the agent-card
//! endpoint serves the embedded card. Two builders would drift, and an
//! artifact published from the browser would then scaffold differently from
//! the same one published by the CLI.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
pub const CONFIG_MEDIA_TYPE: &str = "application/vnd.nasiko.config.v1+json";

/// Ceiling on the embedded-card annotation. A manifest is capped at 4 MB by the
/// registry, and a card this large is carrying something that does not belong
/// in one — so it is left out with a warning rather than failing the push.
pub const MAX_CARD_ANNOTATION_BYTES: usize = 256 * 1024;

/// Packaging formats the registry understands. `docker_image` belongs to
/// image publishes.
pub const VALID_FORMATS: &[&str] = &[
    "source",
    "open_standard",
    "dockerfile",
    "compose",
    "docker_image",
    "external_card",
];

/// Refuses a format the registry could not map to a real `ArtifactFormat`.
pub fn validate_format(format: &str) -> Result<()> {
    if VALID_FORMATS.contains(&format) {
        return Ok(());
    }
    bail!(
        "unknown format '{format}' (valid: {})",
        VALID_FORMATS.join(", ")
    )
}

/// A repository name from a display name: `DevOps Agent` → `devops-agent`.
pub fn slugify(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .replace(' ', "-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    s.trim_matches('-').to_string()
}

/// The file that describes `dir`, by the publish rule: `skill.json`, then
/// `AgentCard.json`, then — only when the publisher named a type —
/// `artifact.json`.
pub fn descriptor_file(dir: &Path, artifact_type: Option<&str>) -> Option<&'static str> {
    if dir.join("skill.json").is_file() {
        Some("skill.json")
    } else if dir.join("AgentCard.json").is_file() {
        Some("AgentCard.json")
    } else if artifact_type.is_some() && dir.join("artifact.json").is_file() {
        Some("artifact.json")
    } else {
        None
    }
}

/// Where the project in an unpacked upload starts.
///
/// `tar czf bot.tar.gz bot/` — the usual way to pack a directory — puts the
/// whole project one folder down. So when the root holds no descriptor and
/// exactly one directory, that directory is the project. macOS's `__MACOSX`
/// and `._*` side files do not count against "exactly one".
pub fn project_root(unpacked: &Path, artifact_type: Option<&str>) -> Option<PathBuf> {
    if descriptor_file(unpacked, artifact_type).is_some() {
        return Some(unpacked.to_path_buf());
    }
    let entries: Vec<_> = std::fs::read_dir(unpacked)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name != "__MACOSX" && !name.starts_with("._") && name != ".DS_Store"
        })
        .collect();
    match entries.as_slice() {
        [only] if only.file_type().ok()?.is_dir() => {
            let nested = only.path();
            descriptor_file(&nested, artifact_type).map(|_| nested)
        }
        _ => None,
    }
}

/// What kind of artifact a descriptor file makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Agent,
    Skill,
    /// Anything else, published with an `artifact.json` and an explicit type
    /// (`tool`, `mcp`, …).
    Generic(String),
}

impl Kind {
    /// The word the catalog files it under (`org.nasiko.type`).
    pub fn label(&self) -> &str {
        match self {
            Kind::Agent => "agent",
            Kind::Skill => "skill",
            Kind::Generic(t) => t,
        }
    }

    /// The manifest's OCI 1.1 `artifactType`.
    pub fn artifact_type(&self) -> String {
        format!("application/vnd.nasiko.{}.v1", self.label())
    }

    /// The source layer's media type — what `nasiko new` and the registry's
    /// secret scan recognise a source layer by.
    pub fn layer_media_type(&self) -> String {
        format!("application/vnd.nasiko.{}.v1.tar+gzip", self.label())
    }
}

/// A content-addressed blob a manifest refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub digest: String,
    pub size: u64,
}

impl Blob {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            digest: format!("sha256:{}", hex::encode(Sha256::digest(bytes))),
            size: bytes.len() as u64,
        }
    }
}

/// Publisher choices that are not in the descriptor file itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct Options<'a> {
    /// Overrides the descriptor's own framework.
    pub framework: Option<&'a str>,
    /// Implementation language; read off the directory when absent.
    pub language: Option<&'a str>,
    /// `org.nasiko.format`; the registry defaults to `source`.
    pub format: Option<&'a str>,
}

/// Annotations, and anything worth telling the publisher about them.
#[derive(Debug)]
pub struct Annotated {
    pub annotations: Value,
    pub warnings: Vec<String>,
}

/// A project's descriptor file, read and checked.
#[derive(Debug, Clone)]
pub struct Descriptor {
    pub kind: Kind,
    /// The file's name within the project (`AgentCard.json`, …).
    pub file: String,
    /// The file exactly as written — published verbatim as the config blob,
    /// so its digest does not depend on how it was parsed.
    pub raw: String,
    pub doc: Value,
    /// The repository name: the descriptor's name, slugified.
    pub name: String,
    pub version: String,
}

impl Descriptor {
    /// Reads `file` from `dir`. `artifact_type` is required for
    /// `artifact.json`, which says nothing about what it describes.
    pub fn read(dir: &Path, file: &str, artifact_type: Option<&str>) -> Result<Self> {
        let kind = match file {
            "skill.json" => Kind::Skill,
            "AgentCard.json" => Kind::Agent,
            other => Kind::Generic(
                artifact_type
                    .with_context(|| {
                        format!("a type is required to publish '{other}' as a generic artifact")
                    })?
                    .to_string(),
            ),
        };
        // The type goes into media types verbatim, so it is held to the
        // characters one can carry.
        if let Kind::Generic(t) = &kind
            && (t.is_empty()
                || !t
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        {
            bail!("type '{t}' may only use lowercase letters, digits and '-'");
        }
        let raw = std::fs::read_to_string(dir.join(file))
            .with_context(|| format!("cannot read {file}"))?;
        let doc: Value = serde_json::from_str(&raw).with_context(|| format!("invalid {file}"))?;
        let (name_at, version_at) = match kind {
            Kind::Skill => ("/metadata/name", "/metadata/version"),
            Kind::Agent | Kind::Generic(_) => ("/name", "/version"),
        };
        let field = |at: &str| {
            doc.pointer(at)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .with_context(|| format!("{file} is missing '{}'", &at[1..].replace('/', ".")))
        };
        let display_name = field(name_at)?;
        let version = field(version_at)?;
        let name = slugify(&display_name);
        if name.is_empty() {
            bail!(
                "{file}'s name '{display_name}' has no letters or digits to name a repository by"
            );
        }
        Ok(Self {
            kind,
            file: file.to_string(),
            raw,
            doc,
            name,
            version,
        })
    }

    /// `owner/name` — where this publishes to.
    pub fn repository(&self, owner: &str) -> String {
        format!("{owner}/{}", self.name)
    }

    /// The manifest annotations. `dir` is the project, for the language.
    pub fn annotations(&self, dir: &Path, opts: &Options<'_>) -> Annotated {
        match &self.kind {
            Kind::Agent => {
                let (mut map, warnings) =
                    card_annotations(&self.doc, "agent", opts.framework, opts.format);
                add_scaffold_annotations(&mut map, &self.doc, opts.language, dir);
                Annotated {
                    annotations: Value::Object(map),
                    warnings,
                }
            }
            Kind::Skill => Annotated {
                annotations: Value::Object(skill_annotations(
                    &self.doc,
                    opts.framework,
                    opts.format,
                )),
                warnings: Vec::new(),
            },
            Kind::Generic(t) => Annotated {
                annotations: Value::Object(generic_annotations(
                    &self.doc,
                    t,
                    opts.framework,
                    opts.format,
                )),
                warnings: Vec::new(),
            },
        }
    }

    /// The OCI image manifest over an already-stored layer and config.
    pub fn manifest(&self, annotations: Value, layer: &Blob, config: &Blob) -> Value {
        json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_MEDIA_TYPE,
            "artifactType": self.kind.artifact_type(),
            "config": {
                "mediaType": CONFIG_MEDIA_TYPE,
                "digest": config.digest,
                "size": config.size,
            },
            "layers": [{
                "mediaType": self.kind.layer_media_type(),
                "digest": layer.digest,
                "size": layer.size,
            }],
            "annotations": annotations,
        })
    }
}

/// Annotations derived from an AgentCard — every publish path has one, image
/// publishes included, so the language (which needs a directory) is added
/// separately by [`add_scaffold_annotations`].
pub fn card_annotations(
    card: &Value,
    artifact_type: &str,
    framework: Option<&str>,
    format: Option<&str>,
) -> (Map<String, Value>, Vec<String>) {
    let mut annotations = Map::new();
    let mut warnings = Vec::new();
    annotations.insert("org.nasiko.type".into(), artifact_type.into());
    if let Some(fmt) = format {
        annotations.insert("org.nasiko.format".into(), fmt.into());
    }

    // The whole card, minified. Without it the registry can only synthesize a
    // three-field stub at `/v1/agents/{owner}/{name}/.well-known/agent.json`,
    // which omits `skills` — what A2A discovery and routing match on.
    match serde_json::to_string(card) {
        Ok(minified) if minified.len() <= MAX_CARD_ANNOTATION_BYTES => {
            annotations.insert("org.nasiko.agent_card".into(), minified.into());
        }
        Ok(minified) => warnings.push(format!(
            "agent card is {} bytes, over the {MAX_CARD_ANNOTATION_BYTES}-byte annotation \
             budget — publishing without it; the registry will serve a minimal card",
            minified.len()
        )),
        Err(e) => warnings.push(format!(
            "agent card could not be serialized ({e}) — publishing without it"
        )),
    }

    if let Some(desc) = card.get("description").and_then(|d| d.as_str()) {
        annotations.insert("org.opencontainers.image.description".into(), desc.into());
    }
    if let Some(version) = card.get("version").and_then(|v| v.as_str()) {
        annotations.insert("org.opencontainers.image.version".into(), version.into());
    }
    if let Some(fw) = framework.or_else(|| card.get("agentFramework").and_then(|f| f.as_str())) {
        annotations.insert("org.nasiko.framework".into(), fw.into());
    }
    if let Some(skills) = card.get("skills").and_then(|s| s.as_array()) {
        let tags: Vec<&str> = skills
            .iter()
            .filter_map(|s| s.get("tags").and_then(|t| t.as_array()))
            .flatten()
            .filter_map(|t| t.as_str())
            .collect();
        if !tags.is_empty() {
            annotations.insert("org.nasiko.tags".into(), tags.join(",").into());
        }
    }
    annotations.insert(
        "org.nasiko.streaming".into(),
        streaming(card).to_string().into(),
    );
    (annotations, warnings)
}

/// The annotation that cannot come from the card: `org.nasiko.language` is
/// read off the directory's dependency manifests, which only a source publish
/// has.
pub fn add_scaffold_annotations(
    annotations: &mut Map<String, Value>,
    card: &Value,
    language: Option<&str>,
    dir: &Path,
) {
    if let Some(lang) = language.or_else(|| crate::source_files::detect_language(dir)) {
        annotations.insert("org.nasiko.language".into(), lang.into());
    }
    annotations.insert(
        "org.nasiko.streaming".into(),
        streaming(card).to_string().into(),
    );
}

fn streaming(card: &Value) -> bool {
    card.pointer("/capabilities/streaming")
        .and_then(|s| s.as_bool())
        .unwrap_or(false)
}

pub fn skill_annotations(
    manifest: &Value,
    framework: Option<&str>,
    format: Option<&str>,
) -> Map<String, Value> {
    let mut annotations = Map::new();
    annotations.insert("org.nasiko.type".into(), "skill".into());
    if let Some(fmt) = format {
        annotations.insert("org.nasiko.format".into(), fmt.into());
    }
    let str_at = |ptr: &str| manifest.pointer(ptr).and_then(|v| v.as_str());
    if let Some(desc) = str_at("/metadata/description") {
        annotations.insert("org.opencontainers.image.description".into(), desc.into());
    }
    if let Some(version) = str_at("/metadata/version") {
        annotations.insert("org.opencontainers.image.version".into(), version.into());
    }
    if let Some(lang) = framework.or_else(|| str_at("/runtime/language")) {
        annotations.insert("org.nasiko.framework".into(), lang.into());
    }
    if let Some(tags) = manifest
        .pointer("/metadata/tags")
        .and_then(|t| t.as_array())
    {
        let tags: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
        if !tags.is_empty() {
            annotations.insert("org.nasiko.tags".into(), tags.join(",").into());
        }
    }
    annotations
}

pub fn generic_annotations(
    manifest: &Value,
    artifact_type: &str,
    framework: Option<&str>,
    format: Option<&str>,
) -> Map<String, Value> {
    let mut annotations = Map::new();
    annotations.insert("org.nasiko.type".into(), artifact_type.into());
    if let Some(fmt) = format {
        annotations.insert("org.nasiko.format".into(), fmt.into());
    }
    if let Some(desc) = manifest.get("description").and_then(|d| d.as_str()) {
        annotations.insert("org.opencontainers.image.description".into(), desc.into());
    }
    if let Some(version) = manifest.get("version").and_then(|v| v.as_str()) {
        annotations.insert("org.opencontainers.image.version".into(), version.into());
    }
    if let Some(fw) = framework.or_else(|| manifest.get("framework").and_then(|f| f.as_str())) {
        annotations.insert("org.nasiko.framework".into(), fw.into());
    }
    if let Some(tags) = manifest.get("tags").and_then(|t| t.as_array()) {
        let tags: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
        if !tags.is_empty() {
            annotations.insert("org.nasiko.tags".into(), tags.join(",").into());
        }
    }
    annotations
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &Path, path: &str, body: &str) {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn a_skill_wins_over_an_agent_card_and_artifact_json_needs_a_type() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "artifact.json", "{}");
        assert_eq!(descriptor_file(dir.path(), None), None);
        assert_eq!(
            descriptor_file(dir.path(), Some("tool")),
            Some("artifact.json")
        );
        write(dir.path(), "AgentCard.json", "{}");
        assert_eq!(
            descriptor_file(dir.path(), Some("tool")),
            Some("AgentCard.json")
        );
        write(dir.path(), "skill.json", "{}");
        assert_eq!(descriptor_file(dir.path(), None), Some("skill.json"));
    }

    #[test]
    fn a_project_packed_inside_one_folder_is_found() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "bot/AgentCard.json", "{}");
        write(dir.path(), "__MACOSX/._bot", "");
        write(dir.path(), "._bot", "");
        assert_eq!(project_root(dir.path(), None), Some(dir.path().join("bot")));
    }

    #[test]
    fn two_folders_are_not_guessed_between() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a/AgentCard.json", "{}");
        write(dir.path(), "b/AgentCard.json", "{}");
        assert_eq!(project_root(dir.path(), None), None);
    }

    #[test]
    fn an_agent_is_named_by_its_card() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "AgentCard.json",
            r#"{"name":"DevOps Agent","version":"1.2.0"}"#,
        );
        let d = Descriptor::read(dir.path(), "AgentCard.json", None).unwrap();
        assert_eq!(d.kind, Kind::Agent);
        assert_eq!(d.repository("maya"), "maya/devops-agent");
        assert_eq!(d.version, "1.2.0");
        assert_eq!(
            d.kind.layer_media_type(),
            "application/vnd.nasiko.agent.v1.tar+gzip"
        );
    }

    #[test]
    fn a_skill_is_named_by_its_metadata() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "skill.json",
            r#"{"metadata":{"name":"web search","version":"0.3.0"}}"#,
        );
        let d = Descriptor::read(dir.path(), "skill.json", None).unwrap();
        assert_eq!((d.kind, d.name.as_str()), (Kind::Skill, "web-search"));
    }

    #[test]
    fn a_missing_version_is_named() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "AgentCard.json", r#"{"name":"bot"}"#);
        let err = Descriptor::read(dir.path(), "AgentCard.json", None).unwrap_err();
        assert!(err.to_string().contains("'version'"), "{err}");
    }

    #[test]
    fn a_name_with_nothing_to_slug_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "AgentCard.json",
            r#"{"name":"!!!","version":"1.0.0"}"#,
        );
        assert!(Descriptor::read(dir.path(), "AgentCard.json", None).is_err());
    }

    #[test]
    fn a_generic_artifact_needs_its_type() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "artifact.json",
            r#"{"name":"t","version":"1.0.0"}"#,
        );
        assert!(Descriptor::read(dir.path(), "artifact.json", None).is_err());
        let d = Descriptor::read(dir.path(), "artifact.json", Some("tool")).unwrap();
        assert_eq!(d.kind.artifact_type(), "application/vnd.nasiko.tool.v1");
        // It becomes part of a media type, so nothing that could break one.
        for bad in ["", "Tool", "tool+json", "../x", "a b"] {
            assert!(
                Descriptor::read(dir.path(), "artifact.json", Some(bad)).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_agent_manifest_carries_what_scaffolding_reads() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "AgentCard.json",
            r#"{"name":"bot","version":"1.0.0","description":"d","agentFramework":"openai",
               "capabilities":{"streaming":true},"skills":[{"tags":["a","b"]}]}"#,
        );
        write(dir.path(), "requirements.txt", "openai\n");
        let d = Descriptor::read(dir.path(), "AgentCard.json", None).unwrap();
        let a = d.annotations(dir.path(), &Options::default()).annotations;
        assert_eq!(a["org.nasiko.type"], "agent");
        assert_eq!(a["org.nasiko.language"], "python");
        assert_eq!(a["org.nasiko.streaming"], "true");
        assert_eq!(a["org.nasiko.framework"], "openai");
        assert_eq!(a["org.nasiko.tags"], "a,b");
        assert!(
            a["org.nasiko.agent_card"]
                .as_str()
                .unwrap()
                .contains("\"bot\"")
        );

        let layer = Blob::of(b"layer");
        let config = Blob::of(d.raw.as_bytes());
        let m = d.manifest(a, &layer, &config);
        assert_eq!(m["layers"][0]["digest"], layer.digest);
        assert_eq!(m["config"]["size"], config.size);
        assert_eq!(m["artifactType"], "application/vnd.nasiko.agent.v1");
    }

    #[test]
    fn an_oversized_card_is_left_out_with_a_warning() {
        let card = json!({ "description": "x".repeat(MAX_CARD_ANNOTATION_BYTES + 1) });
        let (a, warnings) = card_annotations(&card, "agent", None, None);
        assert!(!a.contains_key("org.nasiko.agent_card"));
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn unknown_formats_are_refused() {
        assert!(validate_format("source").is_ok());
        assert!(validate_format("banana").is_err());
    }
}
