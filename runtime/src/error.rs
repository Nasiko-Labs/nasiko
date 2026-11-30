use crate::types::ContainerId;

/// All errors this runtime can surface. Variants are specific enough for the caller
/// to take distinct action rather than treating everything as a black-box failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RuntimeError {
    /// The backend (Docker daemon or Kubernetes API server) is unreachable.
    #[error("backend unreachable: {0}")]
    BackendUnreachable(String),

    /// Image pull failed: `ImagePullBackOff`, `ErrImagePull`, `InvalidImageName`.
    #[error("image not found or pull failed: {0}")]
    ImageNotFound(String),

    /// No resource (container / Deployment) exists for this agent ID.
    #[error("container not found: {0}")]
    ContainerNotFound(ContainerId),

    /// A Kubernetes resource already exists and cannot be created again (HTTP 409).
    #[error("resource conflict: {0}")]
    ResourceConflict(String),

    /// The operation did not complete within the allowed time.
    #[error("operation timed out: {0}")]
    Timeout(String),

    /// No sandbox exists for this handle (see `SandboxProvider`). Sandboxes are keyed by
    /// `SandboxKey`, not `ContainerId`, so they cannot reuse `ContainerNotFound`. Carries
    /// `handle.sandbox_ref()`.
    #[error("sandbox not found: {0}")]
    SandboxNotFound(String),

    /// The sandbox exists but is Starting or Suspended, so it cannot be attached to. Callers
    /// `acquire` first. Carries `handle.sandbox_ref()`.
    #[error("sandbox not running: {0}")]
    SandboxNotRunning(String),

    /// The sandbox cannot start because what hosts it already runs as many sandboxes as it may
    /// (a user's harness agent at its session limit). Another of them must stop first; the caller
    /// may suspend an idle one and try again. Carries what the host reported, for the log.
    #[error("sandbox host is full: {0}")]
    SandboxHostFull(String),

    /// The caller provided a `DeploymentSpec` or `SandboxSpec` that is invalid (e.g. empty ports,
    /// empty image).
    #[error("invalid deployment spec: {0}")]
    InvalidSpec(String),

    /// The runtime does not support the requested capability — e.g. opening a
    /// stdio attach on a backend that has no such mechanism. Distinct from
    /// `Internal` so the caller can degrade cleanly (e.g. fall back to the hook
    /// transport) rather than treating it as an unexpected failure.
    #[error("unsupported operation: {0}")]
    Unsupported(String),

    /// A layer refused the change before it reached the backend, for a reason the caller can act
    /// on. `message` is safe to show a user; `code` is chosen by the refusing layer and is for
    /// callers that know its vocabulary, so this crate never interprets it.
    #[error("declined [{code}]: {message}")]
    Declined { code: String, message: String },

    /// An unexpected error from the backend that does not fit a more specific variant.
    #[error("internal error: {0}")]
    Internal(String),
}

/// Convenience alias so callers can write `use agent_runtime::Result`.
pub type Result<T> = std::result::Result<T, RuntimeError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declined_change_displays_its_code_and_message() {
        let declined = RuntimeError::Declined {
            code: "plan_refused".into(),
            message: "Ask an admin to change the plan.".into(),
        };
        assert_eq!(
            declined.to_string(),
            "declined [plan_refused]: Ask an admin to change the plan."
        );
    }
}
