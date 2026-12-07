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
const NODE_IMAGE: &str = crate::lang::node::DEFAULT_NODE_IMAGE;

/// Cargo without debug info or incremental state: most of a `target/` directory is both, and
/// the warm build is baked into the task image, so this is what keeps the image, the builder's
/// memory and disk, and every test run's disk small. Set in the image, so the warm build and the
/// runs that reuse it build with the same profile.
const CARGO_LEAN_ENV: &str = "ENV CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
                              CARGO_PROFILE_TEST_DEBUG=0\n";

/// Python without bytecode files (they would show up in the model's diff) and with a fixed hash
/// seed, so a test that depends on set or dict order does not change between gate runs by
/// chance. The project and its test dependencies are installed by the spec's `setup` while the
/// image is built, with network; the gate and grading containers have none.
const PYTHON_ENV: &str = "ENV PYTHONDONTWRITEBYTECODE=1 PYTHONHASHSEED=0 \
                          PIP_DISABLE_PIP_VERSION_CHECK=1\n";

/// Go pinned to the image's own toolchain: grading has no network, so a `toolchain` line newer
/// than the image must fail loudly, not hang on a download.
const GO_LOCAL_TOOLCHAIN_ENV: &str = "ENV GOTOOLCHAIN=local\n";

/// Compile jobs for the warm build: it runs on a shared image builder with little memory, where
/// a large workspace at full parallelism runs out of it. Test runs keep their own CPUs.
const WARM_BUILD_JOBS: u32 = 2;

pub fn env_dockerfile(spec: &EnvSpec) -> String {
    let mut packages = vec!["git", "ca-certificates", "curl", "ripgrep"];
    packages.extend(spec.system_packages.iter().map(String::as_str));
    let cargo = match spec.language {
        spec::Language::Rust => CARGO_LEAN_ENV,
        spec::Language::Python => PYTHON_ENV,
        spec::Language::Go => GO_LOCAL_TOOLCHAIN_ENV,
        spec::Language::C | spec::Language::Node => "",
    };
    let node_install = if has_node_runtime(spec) {
        // Node base images (e.g. `node:22-bookworm-slim` or custom `node:*` overrides) already
        // ship Node and `npm`; avoid overwriting them or redundantly symlinking npm.
        format!(
            "RUN npm install -g opencode-ai@{version} && npm cache clean --force\n",
            version = opencode_version(),
        )
    } else {
        format!(
            "# Node and opencode, as in the platform's OpenCode harness image.\n\
             COPY --from={NODE_IMAGE} /usr/local/bin/node /usr/local/bin/node\n\
             COPY --from={NODE_IMAGE} /usr/local/lib/node_modules /usr/local/lib/node_modules\n\
             RUN ln -sf ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \\\n    && npm install -g opencode-ai@{version} && npm cache clean --force\n",
            version = opencode_version(),
        )
    };
    format!(
        "FROM {toolchain}\n\
         RUN apt-get update \\\n    && apt-get install -y --no-install-recommends {packages} \\\n    && rm -rf /var/lib/apt/lists/*\n\
         {node_install}\
         ENV OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_DISABLE_MODELS_FETCH=1 \\\n    OPENCODE_DISABLE_DEFAULT_PLUGINS=1 OPENCODE_DISABLE_LSP_DOWNLOAD=1 \\\n    OPENCODE_DISABLE_PROJECT_CONFIG=1\n\
         {cargo}",
        toolchain = spec.toolchain_image,
        packages = packages.join(" "),
    )
}

fn has_node_runtime(spec: &EnvSpec) -> bool {
    if spec.toolchain_image == NODE_IMAGE {
        return true;
    }
    if spec.language != spec::Language::Node {
        return false;
    }
    let without_digest = spec
        .toolchain_image
        .split('@')
        .next()
        .unwrap_or(&spec.toolchain_image);
    let last_segment = without_digest.rsplit('/').next().unwrap_or(without_digest);
    let repo = last_segment.split(':').next().unwrap_or(last_segment);
    repo == "node"
}

/// `source.tar` (the repo at the base commit: a `git archive`, or the forge's tarball, either
/// unpacked into the build root) and `test.patch` (the task's tests, possibly empty) sit next to
/// this Dockerfile.
pub fn task_dockerfile(
    env_image: &str,
    spec: &EnvSpec,
    scope: &[String],
    test_patch: &str,
) -> String {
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
    // Warm the build of the affected crates at the base commit, with the task's tests applied:
    // a test the task adds is a target the scope names, which the old code alone does not have.
    // The tests are taken out again, so the image is the base commit; what they built stays in
    // `target/`, which git ignores. A failure here is fine (the gate will report it), it only
    // means the cache is colder. Cargo, Go and C have a build worth warming (Go's packages, in
    // its build cache; C's objects, in its build folder). Python's would only collect the task's
    // tests, and its scope names the hidden test files, which must not end up in the recipe of
    // the image the agent runs in.
    let jobs = match spec.language {
        spec::Language::Rust => Some(format!("CARGO_BUILD_JOBS={WARM_BUILD_JOBS} ")),
        spec::Language::Go | spec::Language::C => Some(String::new()),
        spec::Language::Python | spec::Language::Node => None,
    };
    if let Some(jobs) = jobs {
        let _ = writeln!(
            df,
            "# The task's tests: {}\n\
             COPY test.patch /tmp/test.patch\n\
             RUN applied=; git apply --whitespace=nowarn /tmp/test.patch && applied=1; \\\n    \
             {jobs}{} || true; \\\n    \
             if [ -n \"$applied\" ]; then git apply -R --whitespace=nowarn /tmp/test.patch || exit 1; fi; \\\n    \
             rm /tmp/test.patch",
            short_hash(test_patch),
            spec::with_scope(&spec.build_cmd, scope)
        );
    }
    // No `CARGO_NET_OFFLINE` here: the containers that use this image already have no network,
    // and changing that variable after the warm build makes build scripts that watch it (such as
    // `ort-sys`, which downloads ONNX Runtime) run again offline and fail to link.
    df.push_str("ENV HOME=/root\n");
    df
}

/// The env and task images as one Dockerfile, for builders that cannot base one local build
/// on another (a cluster's BuildKit pulls `FROM` images from a registry). The env steps come
/// first, so the builder's layer cache still shares them between a repo's tasks.
pub fn combined_dockerfile(spec: &EnvSpec, scope: &[String], test_patch: &str) -> String {
    let task = task_dockerfile("env", spec, scope, test_patch);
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

pub fn task_image_tag(
    spec: &EnvSpec,
    base_commit: &str,
    scope: &[String],
    test_patch: &str,
) -> String {
    let base = base_commit.get(..12).unwrap_or(base_commit);
    format!(
        "nasiko-eval/task-{}:{base}-{}",
        slug(&spec.repo),
        // The whole recipe (the tests' hash too), so a change to it (or to the env image) never
        // reuses a stale image.
        short_hash(&task_dockerfile(
            &env_image_tag(spec),
            spec,
            scope,
            test_patch
        ))
    )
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

    fn rust_spec() -> EnvSpec {
        spec::propose("Nasiko-Labs/nasiko-cloud-rs", &["Cargo.toml".into()], None).expect("rust")
    }

    #[test]
    fn opencode_pin_comes_from_the_harness_dockerfile() {
        let v = opencode_version();
        assert!(v.chars().next().is_some_and(|c| c.is_ascii_digit()), "{v}");
        assert!(env_dockerfile(&rust_spec()).contains(&format!("opencode-ai@{v}")));
    }

    #[test]
    fn task_image_is_a_fresh_repo_with_warm_build() {
        let df = task_dockerfile("env:1", &rust_spec(), &["-p nasiko-compress".into()], "");
        assert!(df.starts_with("FROM env:1\n"));
        assert!(df.contains("git init -q"));
        assert!(df.contains("RUN cargo fetch"));
        assert!(df.contains("CARGO_BUILD_JOBS=2 cargo test -p nasiko-compress --no-run || true"));
        // Changing it after the warm build would re-run build scripts that watch it, offline.
        assert!(!df.contains("CARGO_NET_OFFLINE"));
    }

    #[test]
    fn python_images_start_from_the_projects_python_and_install_at_build_time() {
        let files = crate::lang::RepoFiles {
            paths: vec!["pyproject.toml".into()],
            texts: [(
                "pyproject.toml".into(),
                "[project]\nname = \"p\"\nrequires-python = \">=3.8,<3.11\"\n".into(),
            )]
            .into(),
        };
        let spec = crate::lang::detect("o/p", &files).expect("python");
        let env = env_dockerfile(&spec);
        assert!(env.starts_with("FROM python:3.10-trixie\n"), "{env}");
        assert!(env.contains("PYTHONDONTWRITEBYTECODE=1"));
        assert!(env.contains("PYTHONHASHSEED=0"));
        assert!(!env.contains("CARGO"));
        let task = task_dockerfile(
            "env:1",
            &spec,
            &["tests/test_a.py".into()],
            "diff --git a/t b/t\n",
        );
        assert!(task.contains("RUN uv pip install --system -e \".\""));
        assert!(
            !task.contains("pytest -rA"),
            "tests run in the gate, not the build"
        );
        assert!(
            !task.contains("test.patch") && !task.contains("tests/test_a.py"),
            "the hidden tests stay out of the image the agent runs in"
        );
    }

    #[test]
    fn the_warm_build_has_the_tasks_tests_and_takes_them_out_again() {
        let scope = ["-p nasiko-server".into(), "--test window".into()];
        let df = task_dockerfile("env:1", &rust_spec(), &scope, "diff --git a/t b/t\n");
        let apply = df
            .find("git apply --whitespace=nowarn /tmp/test.patch")
            .expect("applies");
        let build = df.find("--test window --no-run").expect("builds");
        let revert = df.find("git apply -R").expect("reverts");
        assert!(df.contains("COPY test.patch /tmp/test.patch"));
        assert!(apply < build && build < revert);
    }

    #[test]
    fn rust_images_build_without_debug_info_or_incremental_state() {
        let env = env_dockerfile(&rust_spec());
        assert!(env.contains("CARGO_INCREMENTAL=0"));
        assert!(env.contains("CARGO_PROFILE_TEST_DEBUG=0"));
    }

    #[test]
    fn go_images_pin_the_local_toolchain_and_warm_the_package_build() {
        let go = crate::lang::go::propose("o/svc", Some("go 1.23\n"));
        let env = env_dockerfile(&go);
        assert!(env.starts_with("FROM golang:1.23\n"));
        assert!(env.ends_with("ENV GOTOOLCHAIN=local\n"));
        assert!(!env.contains("CARGO_"));
        let df = task_dockerfile("env:1", &go, &["./cache".into()], "diff --git a/t b/t\n");
        assert!(df.contains("RUN go mod download\n"));
        assert!(df.contains("    go test -count=1 -run '^$' ./cache || true;"));
        assert!(!df.contains("CARGO_BUILD_JOBS"));
        assert!(!env_dockerfile(&rust_spec()).contains("GOTOOLCHAIN"));
    }

    #[test]
    fn c_images_install_the_build_tools_and_warm_the_build() {
        let c = crate::lang::c::propose("o/c", &["CMakeLists.txt".into()]).expect("c");
        let env = env_dockerfile(&c);
        assert!(env.starts_with(&format!("FROM {}\n", crate::lang::c::DEFAULT_C_IMAGE)));
        assert!(env.contains("build-essential pkg-config cmake ninja-build"));
        assert!(!env.contains("CARGO_"));
        let df = task_dockerfile("env:c", &c, &[], "");
        assert!(df.contains("RUN cmake -B build -DCMAKE_BUILD_TYPE=Debug || true\n"));
        assert!(df.contains(
            "    cmake -B build -DCMAKE_BUILD_TYPE=Debug && cmake --build build -j2 || true;"
        ));
        assert!(!df.contains("CARGO_BUILD_JOBS"));
    }

    #[test]
    fn the_combined_recipe_is_env_then_task_steps() {
        let s = rust_spec();
        let df = combined_dockerfile(&s, &["-p a".into()], "");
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
        let a = task_image_tag(&s, "0123456789abcdef", &["-p a".into()], "");
        let b = task_image_tag(&s, "0123456789abcdef", &["-p b".into()], "");
        assert!(a.starts_with("nasiko-eval/task-nasiko-cloud-rs:0123456789ab-"));
        assert_ne!(a, b);
        let mut t = rust_spec();
        t.setup.push("cargo build".into());
        assert_ne!(
            a,
            task_image_tag(&t, "0123456789abcdef", &["-p a".into()], "")
        );
        assert_ne!(
            a,
            task_image_tag(&s, "0123456789abcdef", &["-p a".into()], "x")
        );
    }

    #[test]
    fn node_default_and_custom_images_install_opencode_cleanly_without_leaking_scope() {
        let files = crate::lang::RepoFiles {
            paths: vec!["package.json".into()],
            ..Default::default()
        };
        let mut s = crate::lang::detect("Nasiko-Labs/node-demo", &files).expect("node");
        let env = env_dockerfile(&s);
        assert!(env.starts_with("FROM node:22-bookworm-slim\n"), "{env}");
        assert!(env.contains(&format!(
            "RUN npm install -g opencode-ai@{} && npm cache clean --force\n",
            opencode_version()
        )));
        assert!(!env.contains("COPY --from="));
        assert!(!env.contains("npm-cli.js"));
        assert!(!env.contains("CARGO_"));

        s.toolchain_image = "ghcr.io/mirror/node:20-bookworm-slim@sha256:deadbeef".into();
        let custom_env = env_dockerfile(&s);
        assert!(!custom_env.contains("COPY --from="));

        let task = task_dockerfile(
            "env:node",
            &s,
            &["test/secret.test.js".into()],
            "diff --git a/t b/t\n",
        );
        assert!(task.contains("RUN npm install\n"));
        assert!(!task.contains("test.patch") && !task.contains("test/secret.test.js"));
    }
}
