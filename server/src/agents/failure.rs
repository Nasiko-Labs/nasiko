//! Why a deploy failed, as one short, stable code (NAS-2145).
//!
//! A failed upload or GitHub import used to keep only a sentence (`upload_status.error_message`,
//! mostly the generic "upload and deploy failed") and the last lines of the build output. The user
//! saw a generic fix, and nobody could count what goes wrong across deploys. [`classify`] turns
//! what the build worker knows at the moment of failure, the error it returned and the build's
//! output, into a [`FailureCode`]. It is stored on the upload (`metadata.failure_code`) and
//! returned on `GET /api/agents/uploads` as `failure_code`; the dashboard explains the failure by
//! it and counts it in product analytics (`agent_deployed`'s `code`).
//!
//! The codes are a contract with the dashboard and with analytics: add codes, never rename one.
//! Every code is a plain identifier with no detail from the agent, so it can leave the workspace.

use serde::Serialize;

/// Why a deploy failed. [`FailureCode::as_str`] is the wire value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    /// The version is already deployed, and versions are immutable.
    VersionConflict,
    /// No version was given or found.
    VersionMissing,
    /// The source has no Dockerfile at its root.
    DockerfileMissing,
    /// The Dockerfile has no FROM line.
    DockerfileInvalid,
    /// The source has no startup command.
    EntrypointMissing,
    /// The zip couldn't be read or unpacked, or is over a limit.
    SourceUnreadable,
    /// GitHub isn't connected, or its token no longer works.
    GithubNotConnected,
    /// The repository couldn't be cloned.
    GithubCloneFailed,
    /// The image build failed installing the agent's dependencies (pip, npm, cargo, apt, …).
    DependencyInstallFailed,
    /// The image build couldn't pull its base image.
    BaseImagePullFailed,
    /// The Dockerfile copies a file the source doesn't have.
    BuildFileMissing,
    /// The image build ran out of memory.
    BuildOutOfMemory,
    /// The image build took too long.
    BuildTimeout,
    /// The image build failed for another reason (the build output has it).
    ImageBuildFailed,
    /// The runtime declined to start the agent for now (a limit or quota; its message says which).
    DeployDeclined,
    /// The image built but the agent didn't start.
    DeployFailed,
    /// Nasiko's own step failed, not the agent's source.
    Internal,
    /// None of the above: the next rule to add.
    Unknown,
}

impl FailureCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VersionConflict => "version_conflict",
            Self::VersionMissing => "version_missing",
            Self::DockerfileMissing => "dockerfile_missing",
            Self::DockerfileInvalid => "dockerfile_invalid",
            Self::EntrypointMissing => "entrypoint_missing",
            Self::SourceUnreadable => "source_unreadable",
            Self::GithubNotConnected => "github_not_connected",
            Self::GithubCloneFailed => "github_clone_failed",
            Self::DependencyInstallFailed => "dependency_install_failed",
            Self::BaseImagePullFailed => "base_image_pull_failed",
            Self::BuildFileMissing => "build_file_missing",
            Self::BuildOutOfMemory => "build_out_of_memory",
            Self::BuildTimeout => "build_timeout",
            Self::ImageBuildFailed => "image_build_failed",
            Self::DeployDeclined => "deploy_declined",
            Self::DeployFailed => "deploy_failed",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        }
    }
}

/// Lower-cased needles, tried in order on the error and the build output: the first match wins.
/// Each list holds the tools' own wording, so a rule names the tool it came from.
const DEPENDENCY_INSTALL: &[&str] = &[
    // pip / uv / poetry
    "could not find a version that satisfies",
    "no matching distribution found",
    "resolutionimpossible",
    "subprocess-exited-with-error",
    "could not install packages",
    "failed building wheel",
    "because no versions of",
    // npm / pnpm / yarn
    "npm err!",
    "npm error",
    "err_pnpm",
    "couldn't find any versions for",
    // cargo / go
    "failed to select a version",
    "failed to download",
    "go: module",
    // apt / apk
    "unable to locate package",
    "unable to select packages",
];
const BASE_IMAGE_PULL: &[&str] = &[
    "pull access denied",
    "failed to resolve source metadata",
    "manifest unknown",
    "toomanyrequests",
    "failed to authorize",
    "error pulling image",
];
const BUILD_FILE_MISSING: &[&str] = &[
    "copy failed",
    "failed to compute cache key",
    "not found: not found",
];
const OUT_OF_MEMORY: &[&str] = &[
    "oomkilled",
    "out of memory",
    "exit code: 137",
    "signal: killed",
];
const TIMEOUT: &[&str] = &["deadline exceeded", "timed out"];

fn has_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Why the image build failed, from the builder's error and output.
fn image_build(text: &str) -> FailureCode {
    // Pulling the base image fails before anything else runs, and a killed build can mention a
    // package manager it was running, so these come before dependency installs.
    if has_any(text, BASE_IMAGE_PULL) {
        FailureCode::BaseImagePullFailed
    } else if has_any(text, OUT_OF_MEMORY) {
        FailureCode::BuildOutOfMemory
    } else if has_any(text, BUILD_FILE_MISSING) {
        FailureCode::BuildFileMissing
    } else if has_any(text, DEPENDENCY_INSTALL) {
        FailureCode::DependencyInstallFailed
    } else if has_any(text, TIMEOUT) {
        FailureCode::BuildTimeout
    } else {
        FailureCode::ImageBuildFailed
    }
}

/// The code for a failed deploy, from the error the build worker returned (`upload.rs`'s
/// `execute_*_and_deploy`, or the reason a pre-build check gave) and the build's output so far
/// (empty when the image never built). `declined` is set when the runtime declined the deploy.
pub fn classify(error: &str, build_output: &str, declined: bool) -> FailureCode {
    if declined {
        return FailureCode::DeployDeclined;
    }
    // A clone-and-deploy marks a real build failure with this prefix (`upload.rs`).
    let error = error.strip_prefix("BUILD_FAILED:").unwrap_or(error).trim();
    let e = error.to_lowercase();
    if e.starts_with("version_conflict:") || e.contains("already exists and versions are immutable")
    {
        return FailureCode::VersionConflict;
    }
    // The steps the worker names itself, by the prefixes it puts on its errors.
    if e.starts_with("docker build:") {
        return image_build(&format!("{e}\n{}", build_output.to_lowercase()));
    }
    if e.starts_with("deploy:") {
        return FailureCode::DeployFailed;
    }
    if e.starts_with("spawn_blocking") || e.starts_with("tar source:") {
        return FailureCode::Internal;
    }
    // Source checks, worded as `validate_agent_zip` and the clone path word them (the dashboard's
    // `deploy/errors.ts` matches the same sentences).
    if e.contains("no dockerfile found") {
        FailureCode::DockerfileMissing
    } else if e.contains("dockerfile has no from") {
        FailureCode::DockerfileInvalid
    } else if e.contains("no startup command found") || e.contains("no python entrypoint found") {
        FailureCode::EntrypointMissing
    } else if e.contains("version_tag is required")
        || e.contains("no valid version found")
        || e.contains("must be in x.y.z format")
    {
        FailureCode::VersionMissing
    } else if e.contains("github not connected") || e.contains("github token") {
        FailureCode::GithubNotConnected
    } else if e.contains("git clone failed") || e.contains("clone failed") {
        FailureCode::GithubCloneFailed
    } else if e.contains("zip")
        || e.contains("extract")
        || e.contains("upload exceeds")
        || e.contains("uncompressed size exceeds")
    {
        FailureCode::SourceUnreadable
    } else if !build_output.trim().is_empty() {
        // An error the worker didn't name, after the image build ran: let its output decide.
        match image_build(&format!("{e}\n{}", build_output.to_lowercase())) {
            FailureCode::ImageBuildFailed => FailureCode::Unknown,
            code => code,
        }
    } else {
        FailureCode::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::FailureCode::*;
    use super::*;

    #[test]
    fn the_workers_own_steps() {
        assert_eq!(
            classify("no Dockerfile found in source zip", "", false),
            DockerfileMissing
        );
        assert_eq!(
            classify("tar source: permission denied", "", false),
            Internal
        );
        assert_eq!(
            classify("spawn_blocking extract: panicked", "", false),
            Internal
        );
        assert_eq!(
            classify("deploy: pod never became ready", "#1 done", false),
            DeployFailed
        );
        assert_eq!(
            classify("deploy: workspace limit reached", "", true),
            DeployDeclined
        );
        assert_eq!(
            classify(
                "VERSION_CONFLICT:1.0.0:1.0.1:demo version 1.0.0 already exists and versions are immutable",
                "",
                false
            ),
            VersionConflict
        );
    }

    #[test]
    fn an_image_build_failure_is_named_by_its_output() {
        let pip = "#7 [4/5] RUN pip install -r requirements.txt\n#7 ERROR: Could not find a version that satisfies the requirement torch==9.9\n";
        assert_eq!(
            classify("docker build: exit code 1", pip, false),
            DependencyInstallFailed
        );
        let npm = "npm ERR! code ERESOLVE\nnpm ERR! ERESOLVE unable to resolve dependency tree";
        assert_eq!(
            classify("docker build: exit code 1", npm, false),
            DependencyInstallFailed
        );
        let pull = "ERROR: failed to solve: python:3.99-slim: failed to resolve source metadata for docker.io/library/python:3.99-slim";
        assert_eq!(
            classify("docker build: failed to solve", pull, false),
            BaseImagePullFailed
        );
        let copy = "ERROR: failed to compute cache key: \"/app/config.yaml\": not found";
        assert_eq!(
            classify("docker build: failed", copy, false),
            BuildFileMissing
        );
        assert_eq!(
            classify("docker build: exit code: 137", "", false),
            BuildOutOfMemory
        );
        assert_eq!(
            classify("docker build: context deadline exceeded", "", false),
            BuildTimeout
        );
        assert_eq!(
            classify(
                "docker build: exit code 2",
                "#5 RUN make\nmake: *** [all] Error 2",
                false
            ),
            ImageBuildFailed
        );
    }

    #[test]
    fn a_clone_and_deploy_failure_drops_its_prefix() {
        assert_eq!(
            classify(
                "BUILD_FAILED:docker build: exit code 1",
                "npm ERR! missing script",
                false
            ),
            DependencyInstallFailed
        );
        assert_eq!(
            classify("git clone failed: repository not found", "", false),
            GithubCloneFailed
        );
        assert_eq!(
            classify("GitHub not connected", "", false),
            GithubNotConnected
        );
    }

    #[test]
    fn source_checks_match_the_dashboards_sentences() {
        assert_eq!(
            classify("Dockerfile has no FROM instruction", "", false),
            DockerfileInvalid
        );
        assert_eq!(
            classify("no startup command found in Dockerfile", "", false),
            EntrypointMissing
        );
        assert_eq!(
            classify("no valid version found", "", false),
            VersionMissing
        );
        assert_eq!(
            classify("zip contains 5000 files, limit is 1000", "", false),
            SourceUnreadable
        );
    }

    #[test]
    fn what_no_rule_knows_is_unknown() {
        assert_eq!(classify("upload and deploy failed", "", false), Unknown);
        assert_eq!(
            classify("something new", "#3 RUN ./setup.sh\nexit status 3", false),
            Unknown
        );
    }

    #[test]
    fn every_code_is_a_plain_identifier() {
        for code in [
            VersionConflict,
            VersionMissing,
            DockerfileMissing,
            DockerfileInvalid,
            EntrypointMissing,
            SourceUnreadable,
            GithubNotConnected,
            GithubCloneFailed,
            DependencyInstallFailed,
            BaseImagePullFailed,
            BuildFileMissing,
            BuildOutOfMemory,
            BuildTimeout,
            ImageBuildFailed,
            DeployDeclined,
            DeployFailed,
            Internal,
            Unknown,
        ] {
            let s = code.as_str();
            assert!(
                s.len() <= 40 && s.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{s}"
            );
            assert_eq!(serde_json::to_value(code).unwrap(), serde_json::json!(s));
        }
    }
}
