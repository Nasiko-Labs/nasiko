// TODO: Extract an Orchestrator trait so OSS and cloud can have different implementations.
// Cloud version can add: cost limits, team-scoped routing, fallback chains, advanced observability.
mod a2a;
mod completion;
mod context;
pub use completion::CallUsage;
mod error;
mod events;
mod guard;
mod policy;
mod prompt;
mod react_loop;
mod recovery;
mod registry;
mod tool;

pub use a2a::{A2aClient, A2aClientError, A2aResponse, RawAgentFrame};
pub use context::{CompressionTally, ContextConfig, ContextManager, ContextWindow};
pub use error::OrchestratorError;
pub use events::{OrchestratorEvent, PolicyRejectionKind};
pub use guard::{BeforeCallFuture, CallGuard};
pub use policy::{DelegationPolicy, ToolSchemaExtra};
pub use prompt::prefixed;
pub use react_loop::{
    ApiKeySource, OrchestrationResult, Orchestrator, OrchestratorConfig, PriorTurn, TurnTrace,
};
pub use recovery::{CutReplyRecoverer, RECOVERY_NOTICE, RecoverableCall, RecoveryFuture};
pub use registry::{AgentInfo, AgentRegistry, AgentSkill, RegistrySource};
/// The tool seam `Orchestrator::with_extra_tools` takes, re-exported so callers need no direct
/// `rig-core` dependency to implement one.
pub use rig::completion::ToolDefinition;
pub use rig::tool::{ToolDyn, ToolError};
pub use tool::A2aTool;
