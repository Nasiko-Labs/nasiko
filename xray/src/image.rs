//! Reading an agent that arrives as an image (`nasiko push`, a registry
//! import, a seed agent): there is no upload to read, only the image's config
//! and layers.
//!
//! Only the agent's own folder is read, never the base image: the image's
//! working directory, or, when that is `/`, the folder its start command
//! names. Those files are written into a fresh folder the caller owns, beside
//! a `Dockerfile` written from the image config, so every reader and rule runs
//! on an image exactly as on an upload.
//!
//! Layers are untrusted input. Each tar entry is read in memory; tar's own
//! unpacking is never used. Only regular files are written, at a path built
//! from the entry's normal components alone (an absolute path is made
//! relative, and an entry with `..` is skipped), so a layer cannot place a
//! file outside the folder. Links, devices and directories are never created
//! from an entry. Deletions a later layer makes (whiteouts) are applied.
//!
//! The written `Dockerfile` keeps an env value only when it is a number (a
//! port): anything else is masked, so a report can never quote a secret baked
//! into an image.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::rules::{Stage, id};
use crate::schema::{Finding, Outcome};
use crate::walk::Limits;

/// An image's OS and CPU architecture, as its index or config names them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Platform {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub architecture: String,
}

impl Platform {
    pub fn new(os: &str, architecture: &str) -> Self {
        Self {
            os: os.to_string(),
            architecture: architecture.to_string(),
        }
    }

    fn is_linux_amd64(&self) -> bool {
        self.os == "linux" && self.architecture == "amd64"
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)
    }
}

/// What X-ray needs from an image's config blob.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageConfig {
    pub platform: Option<Platform>,
    pub working_dir: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    /// `NAME=value`, as the image sets them.
    pub env: Vec<String>,
    /// Port numbers the image exposes.
    pub exposed_ports: Vec<u16>,
}

#[derive(Deserialize)]
struct ConfigBlob {
    #[serde(default)]
    os: String,
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    config: Option<ContainerConfig>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct ContainerConfig {
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    entrypoint: Option<Vec<String>>,
    #[serde(default)]
    cmd: Option<Vec<String>>,
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(default)]
    exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
}

impl ImageConfig {
    /// Reads an OCI or Docker image config blob.
    pub fn parse(json: &[u8]) -> Result<Self, String> {
        let blob: ConfigBlob = serde_json::from_slice(json)
            .map_err(|e| format!("the image config is not valid: {e}"))?;
        let config = blob.config.unwrap_or_default();
        let platform = (!blob.os.is_empty() || !blob.architecture.is_empty())
            .then(|| Platform::new(&blob.os, &blob.architecture));
        Ok(Self {
            platform,
            working_dir: config.working_dir.unwrap_or_default(),
            entrypoint: config.entrypoint.unwrap_or_default(),
            cmd: config.cmd.unwrap_or_default(),
            env: config.env.unwrap_or_default(),
            exposed_ports: config
                .exposed_ports
                .unwrap_or_default()
                .keys()
                .filter_map(|port| port.split('/').next()?.parse().ok())
                .collect(),
        })
    }

    /// The agent's own folder in the image, as normal path components: the
    /// working directory, else the folder of the first absolute file path the
    /// start command names outside the system folders. `None` when neither
    /// names one: then nothing is read.
    pub fn app_root(&self) -> Option<Vec<String>> {
        let working_dir = components(&self.working_dir)?;
        if !working_dir.is_empty() {
            return Some(working_dir);
        }
        self.entrypoint
            .iter()
            .chain(&self.cmd)
            .flat_map(|argument| argument.split_whitespace())
            .filter(|word| word.starts_with('/'))
            .filter_map(components)
            .find_map(|path| {
                let folder = &path[..path.len().saturating_sub(1)];
                let system = folder
                    .first()
                    .is_some_and(|top| SYSTEM_FOLDERS.contains(&top.as_str()));
                (!folder.is_empty() && !system).then(|| folder.to_vec())
            })
    }

    /// A `Dockerfile` that says what the image config says, for the rules that
    /// read one. Env values other than numbers are masked.
    pub fn dockerfile(&self) -> String {
        let mut lines = vec!["FROM image".to_string()];
        if !self.working_dir.is_empty() {
            lines.push(format!("WORKDIR {}", self.working_dir));
        }
        for entry in &self.env {
            let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
            if name.is_empty() || name.contains(char::is_whitespace) {
                continue;
            }
            let shown = if value.parse::<i64>().is_ok() {
                value
            } else {
                MASKED_VALUE
            };
            lines.push(format!("ENV {name}={shown}"));
        }
        if !self.exposed_ports.is_empty() {
            let ports: Vec<String> = self.exposed_ports.iter().map(u16::to_string).collect();
            lines.push(format!("EXPOSE {}", ports.join(" ")));
        }
        for (instruction, words) in [("ENTRYPOINT", &self.entrypoint), ("CMD", &self.cmd)] {
            if !words.is_empty() {
                let exec_form = serde_json::to_string(words).unwrap_or_default();
                lines.push(format!("{instruction} {exec_form}"));
            }
        }
        lines.join("\n") + "\n"
    }
}

/// Top-level folders that hold the base image, never the agent's code.
const SYSTEM_FOLDERS: &[&str] = &[
    "bin", "sbin", "lib", "lib64", "usr", "etc", "var", "proc", "sys", "dev", "tmp",
];

/// What the written `Dockerfile` shows instead of an env value.
const MASKED_VALUE: &str = "<set-in-image>";

/// A path's normal components, without the root and `.`. `None` when it has a
/// `..` or a prefix: such a path could point outside the folder it is under.
fn components(path: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_string()),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts)
}

/// What [`unpack_app`] wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unpacked {
    /// Files of the agent's folder written.
    pub files: usize,
    /// Why some of the folder was not read (a limit, a layer format).
    pub stopped: Option<String>,
}

/// Writes the agent's folder from `layers` (in order, base first, each a tar,
/// gzipped or not) into `dest`, an empty folder the caller owns, and the
/// config's `Dockerfile` at its root. Nothing is written when the config names
/// no folder for the agent.
pub fn unpack_app(
    config: &ImageConfig,
    layers: &[Vec<u8>],
    dest: &Path,
    limits: Limits,
) -> Result<Unpacked, String> {
    let mut unpack = Unpack {
        dest,
        limits,
        sizes: BTreeMap::new(),
        stopped: None,
    };
    if let Some(root) = config.app_root() {
        for layer in layers {
            if unpack.stopped.is_some() {
                break;
            }
            unpack.layer(&root, layer)?;
        }
    }
    std::fs::write(dest.join("Dockerfile"), config.dockerfile())
        .map_err(|e| format!("could not write the image's Dockerfile: {e}"))?;
    Ok(Unpacked {
        files: unpack.sizes.len(),
        stopped: unpack.stopped,
    })
}

struct Unpack<'a> {
    dest: &'a Path,
    limits: Limits,
    /// Every file written and still present, by its path under `dest`.
    sizes: BTreeMap<PathBuf, u64>,
    stopped: Option<String>,
}

impl Unpack<'_> {
    fn layer(&mut self, root: &[String], layer: &[u8]) -> Result<(), String> {
        let reader: Box<dyn Read + '_> = match layer {
            [0x1f, 0x8b, ..] => Box::new(flate2::read::GzDecoder::new(layer)),
            [0x28, 0xb5, 0x2f, 0xfd, ..] => {
                self.stopped = Some("a zstd-compressed layer was not read".into());
                return Ok(());
            }
            _ => Box::new(layer),
        };
        let mut archive = tar::Archive::new(reader);
        let entries = archive
            .entries()
            .map_err(|e| format!("an image layer is not a tar archive: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("an image layer could not be read: {e}"))?;
            self.entry(root, entry)?;
            if self.stopped.is_some() {
                break;
            }
        }
        Ok(())
    }

    fn entry<R: Read>(
        &mut self,
        root: &[String],
        mut entry: tar::Entry<'_, R>,
    ) -> Result<(), String> {
        let Some(path) = entry
            .path()
            .ok()
            .and_then(|p| p.to_str().and_then(components))
        else {
            return Ok(());
        };
        let Some(relative) = path.strip_prefix(root).filter(|r| !r.is_empty()) else {
            return Ok(());
        };
        let relative: PathBuf = relative.iter().collect();
        let name = relative
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if let Some(hidden) = name.strip_prefix(".wh.") {
            let folder = relative.parent().unwrap_or(Path::new(""));
            if hidden == ".wh..opq" {
                self.remove_under(folder, false);
            } else {
                self.remove_under(&folder.join(hidden), true);
            }
            return Ok(());
        }
        if !entry.header().entry_type().is_file() {
            return Ok(());
        }
        let size = entry.header().size().unwrap_or(u64::MAX);
        // A later layer's version replaces the earlier one.
        self.remove_under(&relative, true);
        if size > self.limits.file_bytes {
            return Ok(());
        }
        if self.sizes.len() >= self.limits.files {
            self.stopped = Some(format!("reading stopped after {} files", self.limits.files));
            return Ok(());
        }
        let total: u64 = self.sizes.values().sum();
        if total + size > self.limits.total_bytes {
            self.stopped = Some(format!(
                "reading stopped after {} MiB",
                self.limits.total_bytes / (1024 * 1024)
            ));
            return Ok(());
        }
        let mut contents = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        (&mut entry)
            .take(size)
            .read_to_end(&mut contents)
            .map_err(|e| format!("an image layer could not be read: {e}"))?;
        let target = self.dest.join(&relative);
        let written = target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&target, &contents));
        if written.is_ok() {
            self.sizes.insert(relative, size);
        }
        Ok(())
    }

    /// Removes what a whiteout deletes: `path` itself and anything under it
    /// when `itself`, or only what is under it (an opaque folder).
    fn remove_under(&mut self, path: &Path, itself: bool) {
        self.sizes
            .retain(|written, _| !(written.starts_with(path) && (itself || written != path)));
        let target = self.dest.join(path);
        if itself {
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::remove_dir_all(&target);
        } else if let Ok(children) = std::fs::read_dir(&target) {
            for child in children.flatten() {
                let _ = std::fs::remove_file(child.path());
                let _ = std::fs::remove_dir_all(child.path());
            }
        }
    }
}

/// `packaging.image_wrong_arch`: none of the image's platforms is
/// `linux/amd64`. `platforms` are the index's entries, or the config's one.
/// Unknown when the image names no platform.
pub fn platform_finding(platforms: &[Platform]) -> Finding {
    let (outcome, detail) = if platforms.is_empty() {
        (
            Outcome::Unknown,
            "The image does not say which platform it is built for.".to_string(),
        )
    } else if platforms.iter().any(Platform::is_linux_amd64) {
        (
            Outcome::Pass,
            "The image has a linux/amd64 build.".to_string(),
        )
    } else {
        let built: Vec<String> = platforms.iter().map(Platform::to_string).collect();
        (
            Outcome::Gap,
            format!(
                "The image is built for {} only; the platform runs linux/amd64.",
                built.join(", ")
            ),
        )
    };
    Finding {
        stage: Stage::Image,
        ..Finding::in_source(id::IMAGE_WRONG_ARCH, outcome, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn config(working_dir: &str, cmd: &[&str]) -> ImageConfig {
        ImageConfig {
            working_dir: working_dir.into(),
            cmd: cmd.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// A tar layer from `(path, contents)` pairs; `None` contents is a
    /// symlink to `/etc/passwd`.
    fn layer(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, contents) in entries {
            let mut header = tar::Header::new_gnu();
            match contents {
                Some(body) => {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(body.len() as u64);
                    header.set_mode(0o644);
                    write_raw_path(&mut header, path);
                    header.set_cksum();
                    builder.append(&header, body.as_bytes()).unwrap();
                }
                None => {
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    write_raw_path(&mut header, path);
                    header.set_link_name("/etc/passwd").unwrap();
                    header.set_cksum();
                    builder.append(&header, std::io::empty()).unwrap();
                }
            }
        }
        builder.into_inner().unwrap()
    }

    /// Writes the path bytes as given, `..` included: `set_path` refuses them,
    /// and a hostile layer is exactly what these tests need.
    fn write_raw_path(header: &mut tar::Header, path: &str) {
        let name = &mut header.as_old_mut().name;
        name.fill(0);
        name[..path.len()].copy_from_slice(path.as_bytes());
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                } else {
                    let rel = entry.path().strip_prefix(dir).unwrap().to_path_buf();
                    found.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn the_config_is_read() {
        let json = br#"{"os": "linux", "architecture": "arm64", "config": {
            "WorkingDir": "/app", "Cmd": ["python", "main.py"], "Env": ["PORT=8000"],
            "ExposedPorts": {"8000/tcp": {}}}}"#;
        let config = ImageConfig::parse(json).unwrap();
        assert_eq!(config.platform, Some(Platform::new("linux", "arm64")));
        assert_eq!(config.working_dir, "/app");
        assert_eq!(config.cmd, ["python", "main.py"]);
        assert_eq!(config.exposed_ports, [8000]);
        assert!(ImageConfig::parse(b"not json").is_err());
    }

    #[test]
    fn the_agents_folder_is_the_working_directory_or_the_one_its_command_names() {
        assert_eq!(
            config("/app", &[]).app_root(),
            Some(vec!["app".to_string()])
        );
        assert_eq!(
            config("/", &["python", "/srv/agent/main.py"]).app_root(),
            Some(vec!["srv".to_string(), "agent".to_string()])
        );
        assert_eq!(
            config("", &["/usr/local/bin/python", "-m", "x"]).app_root(),
            None
        );
        assert_eq!(config("", &["/server"]).app_root(), None);
        assert_eq!(config("/app/../etc", &[]).app_root(), None);
    }

    /// Only the agent's folder, at the root of `dest`; the base image is not
    /// read, and the Dockerfile comes from the config.
    #[test]
    fn only_the_agents_folder_is_unpacked() {
        let dest = tempdir().unwrap();
        let base = gzip(&layer(&[
            ("usr/lib/python3/os.py", Some("import sys\n")),
            ("app/requirements.txt", Some("fastapi\n")),
        ]));
        let app = layer(&[
            ("app/main.py", Some("print(1)\n")),
            ("app/pkg/a.py", Some("x = 1\n")),
        ]);
        let unpacked = unpack_app(
            &config("/app", &["python", "main.py"]),
            &[base, app],
            dest.path(),
            Limits::DEFAULT,
        )
        .unwrap();
        assert_eq!(
            unpacked,
            Unpacked {
                files: 3,
                stopped: None
            }
        );
        assert_eq!(
            files_in(dest.path()),
            ["Dockerfile", "main.py", "pkg/a.py", "requirements.txt"]
        );
    }

    /// A hostile layer cannot place anything outside `dest`.
    #[test]
    fn a_layer_cannot_escape_the_folder() {
        let outer = tempdir().unwrap();
        let dest = outer.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let hostile = layer(&[
            ("app/../../escaped.py", Some("x\n")),
            ("app/link.py", None),
            ("/app/abs.py", Some("y\n")),
        ]);
        unpack_app(&config("/app", &[]), &[hostile], &dest, Limits::DEFAULT).unwrap();
        assert_eq!(files_in(&dest), ["Dockerfile", "abs.py"]);
        assert!(!outer.path().join("escaped.py").exists());
    }

    #[test]
    fn a_later_layers_whiteouts_are_applied() {
        let dest = tempdir().unwrap();
        let first = layer(&[
            ("app/old.py", Some("x\n")),
            ("app/cache/a.py", Some("x\n")),
            ("app/keep.py", Some("x\n")),
        ]);
        let second = layer(&[
            ("app/.wh.old.py", Some("")),
            ("app/cache/.wh..wh..opq", Some("")),
        ]);
        let unpacked = unpack_app(
            &config("/app", &[]),
            &[first, second],
            dest.path(),
            Limits::DEFAULT,
        )
        .unwrap();
        assert_eq!(files_in(dest.path()), ["Dockerfile", "keep.py"]);
        assert_eq!(unpacked.files, 1);
    }

    #[test]
    fn the_read_limits_apply_to_images_too() {
        let dest = tempdir().unwrap();
        let big = "x".repeat(100);
        let one = layer(&[
            ("app/a.py", Some("x\n")),
            ("app/b.py", Some("x\n")),
            ("app/big.py", Some(&big)),
        ]);
        let limits = Limits {
            files: 1,
            file_bytes: 50,
            total_bytes: 1000,
        };
        let unpacked = unpack_app(&config("/app", &[]), &[one], dest.path(), limits).unwrap();
        assert_eq!(unpacked.files, 1);
        assert_eq!(
            unpacked.stopped.as_deref(),
            Some("reading stopped after 1 files")
        );
    }

    /// A secret baked into an image's env never reaches the Dockerfile the
    /// rules read, so no finding can quote it.
    #[test]
    fn env_values_are_masked_except_numbers() {
        let config = ImageConfig {
            working_dir: "/app".into(),
            env: vec!["PORT=8000".into(), "OPENAI_API_KEY=sk-secret".into()],
            exposed_ports: vec![8000],
            cmd: vec!["python".into(), "main.py".into()],
            ..Default::default()
        };
        let dockerfile = config.dockerfile();
        assert!(dockerfile.contains("ENV PORT=8000"));
        assert!(dockerfile.contains("ENV OPENAI_API_KEY=<set-in-image>"));
        assert!(!dockerfile.contains("sk-secret"));
        assert!(dockerfile.contains("EXPOSE 8000"));
        assert!(dockerfile.contains(r#"CMD ["python","main.py"]"#));
    }

    #[test]
    fn an_image_without_linux_amd64_cannot_run() {
        let arm = platform_finding(&[Platform::new("linux", "arm64")]);
        assert_eq!(arm.outcome, Outcome::Gap);
        assert_eq!(arm.stage, Stage::Image);
        assert!(arm.detail.contains("linux/arm64"));
        assert!(arm.blocks_running());

        let multi = platform_finding(&[
            Platform::new("linux", "arm64"),
            Platform::new("linux", "amd64"),
        ]);
        assert_eq!(multi.outcome, Outcome::Pass);
        assert_eq!(platform_finding(&[]).outcome, Outcome::Unknown);
    }
}
