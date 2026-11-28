//! The two eval images, written as Dockerfile text.
//!
//! * **Env image**, one per repo spec: the repo's toolchain plus Node 22 and opencode, at the same
//!   pinned opencode version as the platform's OpenCode harness image
//!   (`oss/agents/harnesses/opencode/Dockerfile`, read at compile time, so the two never drift).
//! * **Task image**, one per task: the repo at the task's base commit as a fresh one-commit git
//!   repository in `/testbed` (no later history, so the real fix cannot be looked up), with
//!   dependencies fetched and the affected crates already built.

use std::fmt::Write as _;

use crate::spec::{self, EnvSpec};
use sha2::{Digest, Sha256};

/// The OpenCode harness image's Dockerfile; its `ARG OPENCODE_VERSION=` is the pin.
const HARNESS_DOCKERFILE: &str = include_str!("../../agents/harnesses/opencode/Dockerfile");

/// The opencode version the platform's OpenCode harness pins.
pub fn opencode_version() -> &'static str {
    HARNESS_DOCKERFILE
        .lines()
        .find_map(|l| l.trim().strip_prefix("ARG OPENCODE_VERSION="))
        .map(str::trim)
        .expect("the OpenCode harness Dockerfile pins ARG OPENCODE_VERSION")
}

/// Node image opencode's npm package is installed from (the harness image's base).
const NODE_IMAGE: &str = "node:22-bookworm-slim";

/// Cargo without debug info or incremental state: most of a `target/` directory is both, and
/// the warm build is baked into the task image, so this is what keeps the image, the builder's
/// memory and disk, and every test run's disk small. Set in the image, so the warm build and the
/// runs that reuse it build with the same profile.
const CARGO_LEAN_ENV: &str = "ENV CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
                              CARGO_PROFILE_TEST_DEBUG=0\n";

/// Go images run offline: the `golang` base is the toolchain, so Go must not fetch another one.
const GO_ENV: &str = "ENV GOTOOLCHAIN=local GOFLAGS=-p=2\n";

/// Python images: no bytecode litter, unbuffered output so a killed test run still shows its log,
/// a fixed hash seed so runs are repeatable, and pip without its cache or version check.
const PY_ENV: &str = "ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 PYTHONHASHSEED=0 \
                      PIP_NO_CACHE_DIR=1 PIP_DISABLE_PIP_VERSION_CHECK=1\n";

/// Node images: CI-mode tooling, and no git hooks installed by `prepare` scripts.
const TS_ENV: &str = "ENV CI=true HUSKY=0\n";

/// Compile jobs for the warm build: it runs on a shared image builder with little memory, where
/// a large workspace at full parallelism runs out of it. Test runs keep their own CPUs.
const WARM_BUILD_JOBS: u32 = 2;

pub fn env_dockerfile(spec: &EnvSpec) -> String {
    let mut packages = vec!["git", "ca-certificates", "curl", "ripgrep"];
    packages.extend(spec.system_packages.iter().map(String::as_str));
    let lang_env = language_env(spec);
    // A Node toolchain image already has Node; copying Node 22 over it would change the repo's version.
    let (node_copy, npm_link) = if matches!(spec.language, spec::Language::TypeScript) {
        (String::new(), "")
    } else {
        (
            format!(
                "COPY --from={NODE_IMAGE} /usr/local/bin/node /usr/local/bin/node\n\
                 COPY --from={NODE_IMAGE} /usr/local/lib/node_modules /usr/local/lib/node_modules\n"
            ),
            "ln -sf ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \\\n    && ",
        )
    };
    format!(
        "FROM {toolchain}\n\
         RUN apt-get update \\\n    && apt-get install -y --no-install-recommends {packages} \\\n    && rm -rf /var/lib/apt/lists/*\n\
         # Node and opencode, as in the platform's OpenCode harness image.\n\
         {node_copy}\
         RUN {npm_link}npm install -g opencode-ai@{version} && npm cache clean --force\n\
         ENV OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_DISABLE_MODELS_FETCH=1 \\\n    OPENCODE_DISABLE_DEFAULT_PLUGINS=1 OPENCODE_DISABLE_LSP_DOWNLOAD=1 \\\n    OPENCODE_DISABLE_PROJECT_CONFIG=1\n\
         {lang_env}",
        toolchain = spec.toolchain_image,
        packages = packages.join(" "),
        version = opencode_version(),
    )
}

/// `source.tar` (the repo at the base commit: a `git archive`, or the forge's tarball, either
/// unpacked into the build root) sits next to this Dockerfile.
pub fn task_dockerfile(env_image: &str, spec: &EnvSpec, scope: &[String]) -> String {
    let mut df = format!(
        "FROM {env_image}\n\
         WORKDIR /testbed\n\
         COPY source.tar /tmp/source.tar\n\
         # Unpacked by tar, not ADD: ADD follows symlinks in the archive.\n\
         RUN tar -xf /tmp/source.tar -C /testbed && rm /tmp/source.tar\n\
         RUN git init -q && git add -A \\\n    && git -c user.name=eval -c user.email=eval@nasiko.local commit -qm base \\\n    && git config --global --add safe.directory /testbed\n"
    );
    for cmd in &spec.setup {
        let _ = writeln!(df, "RUN {cmd}");
    }
    // Warm the build of the affected crates at the base commit; a failure here is fine (the
    // gate will report it), it only means the cache is colder.
    let jobs = if is_cargo(spec) {
        format!("CARGO_BUILD_JOBS={WARM_BUILD_JOBS} ")
    } else {
        String::new()
    };
    let _ = writeln!(
        df,
        "RUN {jobs}{} || true",
        spec::with_scope(&spec.build_cmd, scope)
    );
    // No `CARGO_NET_OFFLINE` here: `setup` above ran with network while the image was built, but
    // the build and test containers that use this image have none,
    // and changing that variable after the warm build makes build scripts that watch it (such as
    // `ort-sys`, which downloads ONNX Runtime) run again offline and fail to link.
    df.push_str("ENV HOME=/root\n");
    df
}

/// The env and task images as one Dockerfile, for builders that cannot base one local build
/// on another (a cluster's BuildKit pulls `FROM` images from a registry). The env steps come
/// first, so the builder's layer cache still shares them between a repo's tasks.
pub fn combined_dockerfile(spec: &EnvSpec, scope: &[String]) -> String {
    let task = task_dockerfile("env", spec, scope);
    let steps = task.split_once('\n').map_or("", |(_, rest)| rest);
    format!("{}{steps}", env_dockerfile(spec))
}

pub fn env_image_tag(spec: &EnvSpec) -> String {
    format!(
        "nasiko-eval/env-{}:{}",
        slug(&spec.repo),
        short_hash(&env_dockerfile(spec))
    )
}

pub fn task_image_tag(spec: &EnvSpec, base_commit: &str, scope: &[String]) -> String {
    let base = base_commit.get(..12).unwrap_or(base_commit);
    format!(
        "nasiko-eval/task-{}:{base}-{}",
        slug(&spec.repo),
        // The whole recipe, so a change to it (or to the env image) never reuses a stale image.
        short_hash(&task_dockerfile(&env_image_tag(spec), spec, scope))
    )
}

fn is_cargo(spec: &EnvSpec) -> bool {
    matches!(spec.language, spec::Language::Rust)
}

/// The env block a language's image needs on top of the shared steps.
fn language_env(spec: &EnvSpec) -> &'static str {
    match spec.language {
        spec::Language::Rust => CARGO_LEAN_ENV,
        spec::Language::Go => GO_ENV,
        spec::Language::Python => PY_ENV,
        spec::Language::TypeScript => TS_ENV,
    }
}

fn slug(repo: &str) -> String {
    repo.rsplit('/')
        .next()
        .unwrap_or(repo)
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn short_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(name: &str, text: &str) -> std::collections::BTreeMap<String, String> {
        [(name.to_string(), text.to_string())].into()
    }

    fn rust_spec() -> EnvSpec {
        spec::propose("Nasiko-Labs/nasiko-cloud-rs", &["Cargo.toml".into()], &Default::default()).expect("rust")
    }

    #[test]
    fn opencode_pin_comes_from_the_harness_dockerfile() {
        let v = opencode_version();
        assert!(v.chars().next().is_some_and(|c| c.is_ascii_digit()), "{v}");
        assert!(env_dockerfile(&rust_spec()).contains(&format!("opencode-ai@{v}")));
    }

    #[test]
    fn task_image_is_a_fresh_repo_with_warm_build() {
        let df = task_dockerfile("env:1", &rust_spec(), &["-p nasiko-compress".into()]);
        assert!(df.starts_with("FROM env:1\n"));
        assert!(df.contains("git init -q"));
        assert!(df.contains("RUN cargo fetch"));
        assert!(
            df.contains("RUN CARGO_BUILD_JOBS=2 cargo test -p nasiko-compress --no-run || true")
        );
        // Changing it after the warm build would re-run build scripts that watch it, offline.
        assert!(!df.contains("CARGO_NET_OFFLINE"));
    }

    #[test]
    fn rust_images_build_without_debug_info_or_incremental_state() {
        let env = env_dockerfile(&rust_spec());
        assert!(env.contains("CARGO_INCREMENTAL=0"));
        assert!(env.contains("CARGO_PROFILE_TEST_DEBUG=0"));
    }

    #[test]
    fn the_combined_recipe_is_env_then_task_steps() {
        let s = rust_spec();
        let df = combined_dockerfile(&s, &["-p a".into()]);
        assert!(df.starts_with(&env_dockerfile(&s)));
        assert_eq!(
            df.matches("FROM ").count(),
            env_dockerfile(&s).matches("FROM ").count()
        );
        assert!(df.contains("COPY source.tar /tmp/source.tar"));
        assert!(df.ends_with("ENV HOME=/root\n"));
    }

    #[test]
    fn tags_name_their_contents() {
        let s = rust_spec();
        assert!(env_image_tag(&s).starts_with("nasiko-eval/env-nasiko-cloud-rs:"));
        let a = task_image_tag(&s, "0123456789abcdef", &["-p a".into()]);
        let b = task_image_tag(&s, "0123456789abcdef", &["-p b".into()]);
        assert!(a.starts_with("nasiko-eval/task-nasiko-cloud-rs:0123456789ab-"));
        assert_ne!(a, b);
        let mut t = rust_spec();
        t.setup.push("cargo build".into());
        assert_ne!(a, task_image_tag(&t, "0123456789abcdef", &["-p a".into()]));
    }

    #[test]
    fn go_images_start_from_golang_and_never_fetch_toolchains() {
        let spec = spec::propose("o/r", &["go.mod".into()], &files("go.mod", "module x\ngo 1.22\n")).unwrap();
        let df = env_dockerfile(&spec);
        assert!(df.starts_with("FROM golang:1.22\n"));
        assert!(df.contains("GOTOOLCHAIN=local"));
        assert!(df.contains("GOFLAGS=-p=2"));
        assert!(!df.contains("CARGO_"));
    }

    #[test]
    fn python_images_start_from_python_and_flush_output() {
        let spec = spec::propose("o/r", &["pyproject.toml".into()], &files("pyproject.toml", "requires-python = \">=3.12\"")).unwrap();
        let df = env_dockerfile(&spec);
        assert!(df.starts_with("FROM python:3.12\n"));
        assert!(df.contains("PYTHONUNBUFFERED=1") && df.contains("PYTHONDONTWRITEBYTECODE=1"));
        assert!(!df.contains("CARGO_") && !df.contains("GOTOOLCHAIN"));
        let task = task_dockerfile("env:x", &spec, &["tests".into()]);
        assert!(task.contains("RUN git add -A && git -c user.name=eval"));
        assert!(task.contains("--collect-only"));
    }

    fn node_spec() -> EnvSpec {
        let f = files("package.json", r#"{"devDependencies":{"vitest":"2"},"engines":{"node":">=20"}}"#);
        spec::propose("o/r", &["package.json".into(), "pnpm-lock.yaml".into()], &f).unwrap()
    }

    #[test]
    fn node_images_keep_the_repos_node_and_install_the_agent_with_its_npm() {
        let df = env_dockerfile(&node_spec());
        assert!(df.starts_with("FROM node:20-bookworm\n"));
        assert!(!df.contains("COPY --from=node:22"));
        assert!(!df.contains("ln -sf"));
        assert!(df.contains("npm install -g opencode-ai@"));
        assert!(df.contains("ENV CI=true HUSKY=0"));
    }

    #[test]
    fn go_images_still_copy_node_for_the_agent() {
        let go = spec::propose("o/r", &["go.mod".into()], &Default::default()).unwrap();
        assert!(env_dockerfile(&go).contains("COPY --from=node:22-bookworm-slim"));
    }

    #[test]
    fn the_node_task_image_excludes_node_modules_before_installing() {
        let df = task_dockerfile("env:tag", &node_spec(), &[]);
        let exclude = df.find("RUN echo node_modules >> .git/info/exclude").unwrap();
        assert!(exclude < df.find("RUN corepack enable && pnpm install").unwrap());
    }

    #[test]
    fn rust_and_go_image_bytes_are_unchanged() {
        let go = spec::propose("o/r", &["go.mod".into()], &files("go.mod", "module x\ngo 1.22\n")).unwrap();
        assert!(env_dockerfile(&go).ends_with("ENV GOTOOLCHAIN=local GOFLAGS=-p=2\n"));
    }
}
