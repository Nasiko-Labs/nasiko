//! OpenAPI spec + Swagger UI for the control plane's `/api/*` routes.
//!
//! Only routes annotated with `#[utoipa::path(...)]` (and DTOs annotated with
//! `#[derive(ToSchema)]`) show up here — this is an opt-in, incremental
//! rollout, not a scan of every handler in the app. `secrets` is the first
//! module done end-to-end; use it as the template for the rest (see
//! `secrets::routes` for the annotation pattern). EE route modules add their
//! own `utoipa::OpenApi` derive that nests this one, mirroring how
//! `build_ee_app()` wraps `build_app_with_user_router()`.
use axum::Router;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::state::AppState;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Nasiko Control Plane API",
        description = "A2A orchestration control plane: agent lifecycle, routing, observability, and secrets.",
        version = "0.1.0"
    ),
    paths(
        crate::secrets::routes::list_secrets,
        crate::secrets::routes::create_secret,
        crate::secrets::routes::get_secret,
        crate::secrets::routes::update_secret,
        crate::secrets::routes::delete_secret,
        crate::catalog::routes::by_skill,
        crate::catalog::routes::create,
        crate::catalog::routes::register_coding_agent,
        crate::catalog::discovered::register_discovered_agents,
        crate::catalog::discovered::list_discovered_agents,
        crate::catalog::routes::list,
        crate::catalog::routes::get_one,
        crate::catalog::routes::update,
        crate::catalog::routes::delete,
        crate::catalog::routes::list_versions,
        crate::catalog::routes::delete_version,
        crate::catalog::routes::search,
        crate::catalog::routes::search_users,
        crate::catalog::routes::registry_user_agents,
        crate::catalog::routes::get_by_registry_id,
        crate::catalog::agent_secrets::list_secrets,
        crate::catalog::agent_secrets::list_inherited_secrets,
        crate::catalog::agent_secrets::set_secret,
        crate::catalog::agent_secrets::delete_secret,
        crate::catalog::agent_secrets::import_secrets,
        crate::catalog::import::import_upload,
        crate::catalog::import::import_github,
        crate::catalog::import::import_registry,
        crate::agents::deployments::dev_env,
        crate::agents::deployments::list_deployments,
        crate::agents::deployments::get_agent_deployment,
        crate::agents::deployments::restart_deployment,
        crate::agents::llm_config::get_llm_config,
        crate::agents::llm_config::update_llm_config,
        crate::agents::llm_config::delete_llm_config,
        crate::agents::llm_config::get_my_llm_config,
        crate::agents::llm_config::set_my_llm_config,
        crate::agents::llm_config::delete_my_llm_config,
        crate::agents::llm_config::issue_llm_token,
        crate::agents::llm_config::revoke_llm_tokens,
        crate::agents::llm_config::issue_mcp_token,
        crate::agents::llm_config::revoke_mcp_token,
        crate::llm_configs::list,
        crate::llm_configs::create,
        crate::llm_configs::get_one,
        crate::llm_configs::update,
        crate::llm_configs::delete_config,
        crate::llm_configs::set_default,
        crate::llm_configs::clear_default,
        crate::llm_router::providers::list_providers,
        crate::llm_router::model_registry::list_mappings,
        crate::llm_router::model_registry::upsert_mapping,
        crate::agents::update::update_agent,
        crate::agents::update::rollback_agent,
        crate::agents::upload::upload_and_deploy,
        crate::agents::upload::deploy_status_sse,
        crate::agents::upload::get_upload_status,
        crate::agents::upload::list_upload_status,
        crate::agents::upload::list_upload_agents,
        crate::router::a2a_dispatch::a2a_dispatch_handler,
        crate::router::a2a_dispatch::a2a_upload_handler,
        crate::router::a2a_dispatch::router_stats_handler,
        crate::users::routes::list_users,
        crate::users::routes::get_user,
        crate::users::routes::create_user,
        crate::users::routes::update_user,
        crate::users::routes::delete_user,
        crate::users::routes::deactivate,
        crate::users::routes::reinstate,
        crate::users::routes::regenerate_credentials,
        crate::users::routes::change_role,
        crate::users::routes::list_admins,
        crate::users::routes::accessible_agents_for_user,
        crate::users::routes::my_accessible_agents,
        crate::users::routes::get_me,
        crate::usage::routes::summary,
        crate::usage::routes::history,
        crate::usage::routes::by_agent,
        crate::usage::routes::by_model,
        crate::observability::handler::get_all_sessions,
        crate::observability::handler::get_session_details,
        crate::observability::handler::get_trace_details,
        crate::observability::handler::get_span_details,
        crate::observability::handler::get_agent_stats,
        crate::observability::handler::get_finops_dashboard,
        // The four FinOps read sources the React data layer consumes; they
        // were annotated but never registered, so the snapshot the frontend
        // generates its client from lacked them (ui/docs/phase0 X8).
        crate::observability::handler::get_context_savings,
        crate::observability::handler::get_context_savings_agents,
        crate::observability::handler::get_context_savings_top_requests,
        crate::observability::handler::get_finops_spend_timeseries,
        crate::observability::handler::get_finops_spend_calendar,
        crate::observability::handler::get_finops_spend_calendar_day,
        crate::observability::handler::get_finops_attributions,
        crate::observability::handler::get_finops_insights,
        crate::observability::handler::get_model_routing,
        crate::observability::handler::get_agent_hours,
        crate::observability::coding_agents::get_coding_agent_usage,
        // CX-1: the `/api/me/*` preference routes and `/api/settings/context-tiers` predate the
        // OpenAPI rollout and were never annotated, so the UI has always typed them by hand.
        crate::context_selection::get_context_strategy,
        crate::context_selection::update_context_strategy,
        crate::context_selection::get_pacms_budget,
        crate::context_selection::update_pacms_budget,
        crate::context_selection::update_context,
        crate::context_selection::context_preview,
        crate::context_selection::get_settings_history,
        crate::coding_agent_onboarding::report_sync,
        crate::coding_agent_onboarding::request_sync_retry,
        crate::coding_agent_onboarding::coding_agent_privacy,
        crate::coding_agent_onboarding::list_sync_runs,
        crate::settings::get_context_tiers,
        crate::settings::update_context_tiers,
        crate::observability::routes::agent_logs,
        crate::observability::routes::agent_logs_stream,
        crate::evals::get_usage,
        crate::evals::post_price,
        crate::evals::api::list_harnesses,
        crate::evals::api::list_sessions,
        crate::evals::api::create_dataset,
        crate::evals::api::list_datasets,
        crate::evals::api::get_dataset,
        crate::evals::api::delete_dataset,
        crate::evals::api::get_task,
        crate::evals::api::review_task,
        crate::evals::api::get_spec,
        crate::evals::api::put_spec,
        crate::evals::api::create_run,
        crate::evals::api::list_runs,
        crate::evals::api::get_run,
        crate::evals::api::get_decision,
        crate::evals::api::get_attempt,
        crate::evals::api::cancel_run,
        crate::evals::api::delete_run,
    ),
    components(schemas(
        crate::secrets::routes::SecretEntry,
        crate::secrets::routes::CreateSecret,
        crate::secrets::routes::UpdateSecret,
        crate::secrets::routes::SecretValue,
        crate::catalog::models::Agent,
        crate::catalog::models::Skill,
        crate::catalog::models::AgentSummary,
        crate::catalog::models::CreateAgent,
        crate::catalog::models::UpdateAgent,
        crate::catalog::models::AgentVersion,
        crate::catalog::routes::SingleResponse,
        crate::catalog::routes::AgentDetailResponse,
        crate::catalog::routes::RegisterCodingAgentRequest,
        crate::catalog::routes::RegisterCodingAgentResponse,
        crate::catalog::discovered::RegisterDiscoveredRequest,
        crate::catalog::discovered::DiscoveredAgentInput,
        crate::catalog::discovered::RegisterDiscoveredResponse,
        crate::catalog::discovered::RegisteredAgent,
        crate::catalog::discovered::ListDiscoveredResponse,
        crate::catalog::discovered::DiscoveredAgentEntry,
        crate::catalog::routes::DeletedAgent,
        crate::catalog::routes::AgentSearchResponse,
        crate::catalog::routes::AgentSearchResult,
        crate::catalog::routes::UserSearchResponse,
        crate::catalog::routes::UserSearchResult,
        crate::catalog::routes::RegistryUserAgentsResponse,
        crate::catalog::routes::RegistryUserAgentSummary,
        crate::catalog::agent_secrets::SecretListEntry,
        crate::catalog::agent_secrets::InheritedSecret,
        crate::catalog::agent_secrets::SetSecretRequest,
        crate::catalog::agent_secrets::ImportSecretsRequest,
        crate::catalog::agent_secrets::ImportSecretsResponse,
        crate::catalog::import::ImportResult,
        crate::catalog::import::ImportUploadForm,
        crate::catalog::import::GithubImportRequest,
        crate::catalog::import::RegistryImportRequest,
        crate::agents::deployments::DevEnvResponse,
        crate::agents::deployments::DeploymentRow,
        crate::agents::deployments::RestartDeploymentResponse,
        crate::agents::llm_config::LlmConfigResponse,
        crate::agents::llm_config::LlmConfigEnvelope,
        crate::agents::llm_config::AttachLlmConfigRequest,
        crate::agents::llm_config::LlmConfigUpdateResponse,
        crate::agents::llm_config::LlmConfigUpdateEnvelope,
        crate::agents::llm_config::MyLlmConfigResponse,
        crate::agents::llm_config::MyLlmConfigEnvelope,
        crate::agents::llm_config::SetMyLlmConfigRequest,
        crate::agents::llm_config::LlmTokenResponse,
        crate::agents::llm_config::LlmTokenEnvelope,
        crate::agents::llm_config::McpTokenResponse,
        crate::agents::llm_config::McpTokenEnvelope,
        crate::llm_configs::CreateLlmConfigRequest,
        crate::llm_configs::UpdateLlmConfigRequest,
        crate::llm_router::providers::ModelEntry,
        crate::llm_router::providers::ProviderCatalog,
        crate::llm_router::providers::ProviderCatalogEnvelope,
        crate::llm_router::model_registry::ModelMapping,
        crate::llm_router::model_registry::UpsertMappingRequest,
        crate::llm_router::model_registry::ModelMappingListEnvelope,
        crate::llm_router::model_registry::ModelMappingEnvelope,
        crate::agents::update::UpdateAgentResponse,
        crate::agents::update::UpdateAgentForm,
        crate::agents::update::RollbackRequest,
        crate::agents::update::RollbackResponse,
        crate::agents::upload::UploadAndDeployForm,
        crate::agents::upload::UploadAndDeployResponse,
        crate::agents::upload::UploadQueuedData,
        crate::agents::upload::UploadStatusItem,
        crate::agents::upload::SourceInfoJson,
        crate::agents::upload::UploadStatusListResponse,
        crate::agents::upload::UploadAgentsListResponse,
        crate::agents::upload::UploadAgentResponse,
        crate::agents::upload::UploadInfoResponse,
        crate::router::a2a_dispatch::A2aJsonRpcRequest,
        crate::router::a2a_dispatch::A2aUploadForm,
        crate::router::a2a_dispatch::JsonRpcErrorBody,
        crate::router::a2a_dispatch::JsonRpcErrorResponse,
        crate::router::a2a_dispatch::RouterStatsRow,
        crate::router::a2a_dispatch::RouterStatsResponse,
        crate::users::routes::UserRow,
        crate::users::routes::UserListResponse,
        crate::users::routes::CreateUser,
        crate::users::routes::CreateUserResponse,
        crate::users::routes::UpdateUser,
        crate::users::routes::ChangeRoleRequest,
        crate::users::routes::RegenerateCredentialsResponse,
        crate::users::routes::AdminUser,
        crate::users::routes::AdminListResponse,
        crate::users::routes::AccessibleAgent,
        crate::users::routes::AccessibleAgentsResponse,
        crate::usage::routes::UsageSummaryResponse,
        crate::usage::routes::DailyUsage,
        crate::usage::routes::AgentUsage,
        crate::usage::routes::AgentUsagePage,
        crate::usage::routes::ModelUsage,
        crate::usage::routes::ModelUsagePage,
        crate::observability::service::SessionListResponse,
        crate::observability::service::SessionListData,
        crate::observability::service::SessionSummary,
        crate::observability::service::TokenUsageSummary,
        crate::observability::service::SimpleCostSummary,
        crate::observability::service::CostEntry,
        crate::observability::service::Pagination,
        crate::observability::service::SessionDetailResponse,
        crate::observability::service::SessionDetailData,
        crate::observability::service::SessionDetail,
        crate::observability::subagents_sql::SubagentTotals,
        crate::observability::subagents_sql::SubagentRun,
        crate::observability::service::FullCostSummary,
        crate::observability::service::CostWithTokens,
        crate::observability::service::TraceEntry,
        crate::observability::service::RootSpanEntry,
        crate::observability::service::ProjectRef,
        crate::observability::service::ContentField,
        crate::observability::service::TraceRef,
        crate::observability::service::TraceDetailResponse,
        crate::observability::service::TraceDetailData,
        crate::observability::service::TraceDetail,
        crate::observability::service::NestedCostSummary,
        crate::observability::service::CostOnly,
        crate::observability::service::RootSpansWrapper,
        crate::observability::service::RootSpanEdge,
        crate::observability::service::RootSpanRef,
        crate::observability::service::SpanNode,
        crate::observability::service::SpanDetailResponse,
        crate::observability::service::SpanDetailData,
        crate::observability::service::SpanTraceRef,
        crate::observability::service::SpanProjectRef,
        crate::observability::service::SpanDetail,
        crate::observability::service::AgentStatsResponse,
        crate::observability::service::AgentStatsData,
        crate::observability::service::AgentProjectStats,
        crate::observability::service::FinopsDashboardResponse,
        crate::observability::service::FinopsSpendTimeseriesResponse,
        crate::observability::service::FinopsSpendTimeseries,
        crate::observability::service::SpendTimeseriesPoint,
        crate::observability::service::FinopsSpendCalendarResponse,
        crate::observability::service::FinopsSpendCalendar,
        crate::observability::service::SpendCalendarDay,
        crate::observability::service::FinopsDayDrilldownResponse,
        crate::observability::service::FinopsDayDrilldown,
        crate::observability::service::SpendHourPoint,
        crate::observability::service::AgentSpendSlice,
        crate::observability::service::SpendPieSlice,
        crate::observability::service::SpendByAgentBreakdown,
        crate::observability::service::FinopsAttributionsResponse,
        crate::observability::service::FinopsAttributions,
        crate::observability::service::WorkflowFinopsRow,
        crate::observability::service::FinopsDashboardData,
        crate::observability::service::FinopsSummary,
        crate::observability::service::AgentFinopsRow,
        crate::observability::service::FinopsTokenUsage,
        crate::observability::service::InsightsRequest,
        crate::observability::service::InsightsResponseEnvelope,
        crate::observability::service::InsightsData,
        crate::observability::service::AgentHoursResponse,
        crate::observability::service::AgentHoursData,
        crate::observability::service::AgentHoursWindow,
        crate::observability::service::AgentHoursRow,
        crate::observability::service::AgentHoursBucket,
        crate::observability::service::AgentHoursBucketAgent,
        crate::observability::coding_agents::UsageEnvelope,
        crate::observability::coding_agents::UsageResponse,
        crate::observability::coding_agents::UsageScope,
        crate::observability::coding_agents::UsageWindow,
        crate::observability::coding_agents::HarnessTotals,
        crate::observability::coding_agents::HarnessEntry,
        crate::observability::coding_agents::HarnessModel,
        crate::observability::coding_agents::HarnessTool,
        crate::observability::coding_agents::SeriesPoint,
        crate::observability::coding_agents::RecentSession,
        crate::observability::logs::LogLine,
        crate::coding_agent_onboarding::SyncClient,
        crate::coding_agent_onboarding::SyncPhase,
        crate::coding_agent_onboarding::ImportStatus,
        crate::coding_agent_onboarding::ImportProgress,
        crate::coding_agent_onboarding::SyncAgent,
        crate::coding_agent_onboarding::RejectedReason,
        crate::coding_agent_onboarding::WindowStatus,
        crate::coding_agent_onboarding::SyncWindow,
        crate::coding_agent_onboarding::SyncReport,
        crate::coding_agent_onboarding::SyncRun,
        crate::coding_agent_onboarding::CodingAgentPrivacy,
        crate::coding_agent_onboarding::SyncRunsResponse,
        crate::evals::UsagePage,
        crate::evals::AttemptUsage,
        crate::evals::PriceEnvelope,
        crate::evals::PriceRequest,
        crate::evals::PricedTokens,
        crate::evals::HarnessList,
        crate::evals::Harness,
        crate::evals::SessionList,
        crate::evals::SessionSummary,
        crate::evals::Ineligible,
        crate::evals::CreateDataset,
        crate::evals::DatasetView,
        crate::evals::DatasetSummary,
        crate::evals::TaskView,
        crate::evals::OriginalView,
        crate::evals::ModelView,
        crate::evals::Progress,
        crate::evals::ReviewBody,
        crate::evals::CreateRun,
        crate::evals::RunView,
        crate::evals::RunSummary,
        crate::evals::ResultView,
        crate::evals::RunModel,
        EmptyEnvelope,
    )),
    tags(
        (name = "secrets", description = "Encrypted per-user agent secrets"),
        (name = "catalog", description = "Agent catalog: registration, discovery, versions, per-agent secrets, and source import"),
        (name = "agents", description = "Agent lifecycle: deployments, LLM routing config, update/rollback, upload-and-deploy"),
        (name = "orchestrator", description = "A2A dispatch: routing-engine/ReAct orchestrator and direct agent chat, plus routing stats"),
        (name = "users", description = "User management: CRUD, roles, credentials, accessible agents (superuser-only)"),
        (name = "usage", description = "Per-user token usage and cost reporting"),
        (name = "observability", description = "Sessions, traces, spans, agent logs, and FinOps reporting"),
        (name = "llm-router", description = "LLM routing presets, provider/model catalog, and tier→model registry"),
        (name = "context-selection", description = "Per-user chat-history selection preferences: strategy, PACMS budget tier, the on/off switch, a dry-run preview, and settings-change history"),
        (name = "coding-agents", description = "The progress local clients report while they bring in the caller's coding agents"),
        (name = "evals", description = "Replay evals: coding sessions become a private benchmark (datasets of verified tasks), replayed on the caller's LLM configs and graded, each attempt costed by the router"),
        (name = "settings", description = "Workspace-wide settings, including the Optimization tiers a user's PACMS budget level resolves against"),
    ),
)]
pub struct ApiDoc;

/// Doc-only schema for the standard `ApiResponse` envelope when a handler has
/// no payload to return (`ApiResponse::ok(json!(null), …)`): `data` is always
/// JSON null, so only `status_code` and `message` carry information.
#[derive(serde::Serialize, utoipa::ToSchema)]
#[allow(dead_code)]
pub struct EmptyEnvelope {
    #[schema(value_type = Object, nullable)]
    pub data: Option<serde_json::Value>,
    #[schema(example = 200)]
    pub status_code: u16,
    pub message: String,
}

/// Swagger UI at `/api/docs`, raw spec at `/api/openapi.json`. Unauthenticated
/// like `/health` — it only describes route shapes and schemas, no live data.
pub fn router() -> Router<AppState> {
    Router::new().merge(SwaggerUi::new("/api/docs").url("/api/openapi.json", merged_spec()))
}

/// The full OSS spec: the incrementally-annotated `ApiDoc` plus the MCP
/// group's self-contained `McpApiDoc` (kept separate so the mcp module owns
/// its own registration).
pub fn merged_spec() -> utoipa::openapi::OpenApi {
    let mut spec = ApiDoc::openapi();
    spec.merge(crate::mcp::openapi::McpApiDoc::openapi());
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evals_session_schema_does_not_replace_observability_sessions() {
        let doc = serde_json::to_value(merged_spec()).expect("serialize schema");
        let schemas = &doc["components"]["schemas"];
        assert!(
            schemas["SessionSummary"]["properties"]
                .get("start_time")
                .is_some()
        );
        assert!(
            schemas["EvalSessionSummary"]["properties"]
                .get("eligible")
                .is_some()
        );
        assert_eq!(
            schemas["SessionList"]["properties"]["sessions"]["items"]["$ref"],
            "#/components/schemas/EvalSessionSummary"
        );
    }

    /// Building the spec walks every registered schema; a self-referential
    /// schema without `#[schema(no_recursion)]` overflows the stack here
    /// instead of at server startup.
    #[test]
    fn full_spec_builds() {
        let spec = merged_spec();
        assert!(!spec.paths.paths.is_empty());
        let json = serde_json::to_string(&spec).expect("spec serializes");
        assert!(json.contains("/api/observability/session/list"));
        assert!(json.contains("/api/mcp/connectors"));
        assert!(json.contains("/api/usage/summary"));
        assert!(json.contains("/api/observability/coding-agents/usage"));
        assert!(json.contains("/api/evals/usage"));
        assert!(json.contains("/api/evals/price"));
        assert!(json.contains("/api/evals/datasets/{id}/runs"));
        assert!(json.contains("/api/evals/harnesses/{id}/sessions"));
    }
}
