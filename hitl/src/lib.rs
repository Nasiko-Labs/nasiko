pub mod attest;
pub mod authz;
pub mod canonical;
pub mod chain;
pub mod dispatcher;
pub mod notifier;
pub mod observer;
pub mod repo;
pub mod rules;
pub mod store;
pub mod target;
pub mod task_recovery;
pub mod types;

// This crate's two independently-built HITL implementations (merged from separate PRs) used to
// each carry their own `HitlError`, `authorize_hitl_action`, `HitlRequestRow`, and
// `list_pending_for` — consolidated onto `store.rs`'s versions (the ones already in production
// use via `HitlStore`/this crate root) since `repo.rs`'s copies had no callers outside its own
// tests. `repo.rs` now uses `store::{HitlError, HitlRequestRow}` directly.
pub use attest::{
    AttestError, DecisionPayload, ExpectedDecision, RefreshPayload, SignedDecision, request_hash,
};
pub use authz::{HitlAction, HitlAuthzError, HitlIdentity, authorize_hitl_action};
pub use chain::{
    ChainDecision, ChainReport, DecisionProvenance, DecisionRecord, DecisionSurface, SignedRecord,
};
pub use dispatcher::{DispatcherConfig, NotifyError, ResumeNotifier};
pub use notifier::RuntimeResumeNotifier;
pub use observer::{HitlObserver, install_observer};
pub use repo::{NewAuthRequired, NewSessionGrant, NewToolApproval, ResolveDecision};
pub use rules::{RuleTarget, SigningRule, requires_signature};
pub use store::{
    FailureKind, HitlError, HitlStore, PgHitlStore, ResolveOutcome, is_valid_mcp_mirror_link,
    resolve_display_row,
};
pub use target::{
    AgentTargetResolver, ForwardTarget, ResolveCaller, ResolveFailure, RuntimeAddress,
};
pub use types::{
    AUTH_ACTION_CONFIRM, AUTH_ACTION_START, AUTH_OUTCOME_CONFIRMED, AUTH_OUTCOME_DENIED,
    AUTH_REPLY_AUTHORIZED, DECISION_APPROVE, DECISION_REJECT, GRANT_SCOPE_ONCE,
    GRANT_SCOPE_SESSION, HitlKind, HitlOrigin, HitlRequest, HitlStatus, NewHitlRequest,
    ParseEnumError, ResumeStatus,
};
