-- Dynamic Insights read surface (TECH-2026-050 A1, NAS-2058).
--
-- The `insights_pg_query` tool never sees base tables. It runs as the NOLOGIN role
-- `insights_ro` (SELECT only on the `insights` schema) inside a READ ONLY transaction,
-- over the scoped views below and nothing else. Each view is exactly one entry of
-- `nasiko_insights::spec::PG_VIEWS`, column for column; keep the two in step.
--
-- Scope (TECH-2026-050 §7) is set per request by the tool as session GUCs and read by
-- `insights.visible(user_id)` inside every view, so a view can only ever return the
-- caller's own rows:
--   insights.user_ids     CSV of the UUIDs the caller may see (their own; an org admin's
--                         members). Empty/unset => no rows (fail closed).
--   insights.scope_all    '1' => a fleet admin/superuser sees every row (ignores the list).
--   insights.unattributed '1' => also see rows with a NULL user_id (admins only; the trace
--                         materializer can write a row it could not attribute to a user).
-- Views read base tables with the view OWNER's privileges (not security_invoker), so
-- `insights_ro` needs no grant on any base table and a direct read of one is denied.
-- Every view is a security_barrier: the scope predicate runs before any caller expression, so a
-- failing cast in a caller's WHERE cannot quote another user's row in its error.

-- ── role + schema ────────────────────────────────────────────────────────────
-- Roles are cluster-global; guard the create so a shared cluster (dev + test DBs)
-- does not fail the migration on the second database. Parallel migrations (one test
-- DB per test) can both pass the NOT EXISTS check, so the loser's duplicate is ignored.
DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'insights_ro') THEN
        CREATE ROLE insights_ro NOLOGIN;
    END IF;
EXCEPTION WHEN duplicate_object OR unique_violation THEN
    NULL;
END $$;

-- The app connects as this role and drops to insights_ro with `SET LOCAL ROLE
-- insights_ro` inside the read-only transaction, so it must be a member of it.
-- Same race as above on pg_auth_members.
DO $$ BEGIN
    GRANT insights_ro TO CURRENT_USER;
EXCEPTION WHEN duplicate_object OR unique_violation THEN
    NULL;
END $$;

CREATE SCHEMA insights;
REVOKE ALL ON SCHEMA insights FROM PUBLIC;
GRANT USAGE ON SCHEMA insights TO insights_ro;

-- ── scope predicate ──────────────────────────────────────────────────────────
-- STABLE, reads only session GUCs, touches no table. `current_setting(_, true)`
-- returns NULL when unset, so an unscoped session sees nothing.
CREATE FUNCTION insights.visible(u uuid) RETURNS boolean
    LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT CASE
        WHEN current_setting('insights.scope_all', true) = '1' THEN true
        WHEN u IS NULL THEN current_setting('insights.unattributed', true) = '1'
        WHEN nullif(current_setting('insights.user_ids', true), '') IS NULL THEN false
        ELSE u = ANY (string_to_array(current_setting('insights.user_ids', true), ',')::uuid[])
    END
$$;
REVOKE ALL ON FUNCTION insights.visible(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION insights.visible(uuid) TO insights_ro;

-- ── all-history spend ────────────────────────────────────────────────────────
-- Hot trace_usage rows plus the daily totals of the tiered ones (public.trace_spend
-- already unions them and maps the rollup's nil keys back to NULL); scoped and
-- reordered to the spec's columns.
CREATE VIEW insights.trace_spend WITH (security_barrier) AS
    SELECT ts, user_id, agent_id, agent_name, model, provider, source,
           traces, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
           cost_usd, prompt_cost_usd, completion_cost_usd, latency_sum, latency_count,
           tool_call_count, error_count
      FROM public.trace_spend
     WHERE insights.visible(user_id);

-- Every history-selection report in one view: hot context_reports rows plus the daily
-- totals of tiered ones. Built like public.context_reports_spend (0079) but carrying the
-- strategy/level/fallback both sides hold, and without its frozen costs.
CREATE VIEW insights.context_reports_spend WITH (security_barrier) AS
    SELECT created_at, user_id, agent_id, session_id, trace_id, span_id,
           strategy, level, fallback,
           1::bigint AS reports,
           pool_messages::bigint AS pool_messages,
           kept_messages::bigint AS kept_messages,
           pool_tokens, kept_tokens, compressed_bytes_saved
      FROM public.context_reports
     WHERE insights.visible(user_id)
    UNION ALL
    SELECT (day::timestamp AT TIME ZONE 'UTC'), user_id,
           NULLIF(agent_id, '00000000-0000-0000-0000-000000000000'::uuid),
           NULL::text, NULL::text, NULL::text,
           strategy, level, fallback,
           reports, messages_dropped, 0::bigint, pool_tokens, kept_tokens, compressed_bytes
      FROM public.context_reports_daily
     WHERE insights.visible(user_id);

-- ── hot raw rows ─────────────────────────────────────────────────────────────
CREATE VIEW insights.trace_usage WITH (security_barrier) AS
    SELECT trace_id, agent_name, session_id, agent_id, user_id, model, provider,
           input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
           cost_usd, prompt_cost_usd, completion_cost_usd, latency_ms, tool_call_count,
           error_count, cost_estimated, source, started_at, materialized_at
      FROM public.trace_usage
     WHERE insights.visible(user_id);

CREATE VIEW insights.tool_calls WITH (security_barrier) AS
    SELECT trace_id, call_id, user_id, agent_id, agent_name, session_id,
           tool_name, tool_kind, status, duration_ms, started_at, created_at
      FROM public.tool_calls
     WHERE insights.visible(user_id);

CREATE VIEW insights.token_savings WITH (security_barrier) AS
    SELECT id, user_id, agent_id, flow_id, session_id, provider, model, layer, program,
           method, context_tier, bytes_before, bytes_after, saved_input_tokens,
           saved_output_tokens, saved_cost_usd, token_estimated, created_at
      FROM public.token_savings
     WHERE insights.visible(user_id);

CREATE VIEW insights.context_reports WITH (security_barrier) AS
    SELECT id, user_id, agent_id, session_id, trace_id, span_id, strategy, level, budget,
           fallback, pool_messages, pool_tokens, kept_messages, kept_tokens,
           compressed_bytes_saved, created_at
      FROM public.context_reports
     WHERE insights.visible(user_id);

CREATE VIEW insights.user_setting_changes WITH (security_barrier) AS
    SELECT id, user_id, field, from_value, to_value, changed_at
      FROM public.user_setting_changes
     WHERE insights.visible(user_id);

CREATE VIEW insights.flows WITH (security_barrier) AS
    SELECT id, flow_id, user_id, session_id, parent_flow_id, root_agent_id, root_agent_name,
           status, max_depth_reached, total_invocations, total_tokens_used, total_cost_usd,
           duration_ms, created_at, completed_at
      FROM public.flows
     WHERE insights.visible(user_id);

-- flow_participants carries no user_id of its own (it is denormalized from the flow at
-- tiering); scope it through the flow's row (TECH-2026-050 §7).
CREATE VIEW insights.flow_participants WITH (security_barrier) AS
    SELECT fp.flow_id, fp.agent_id, f.user_id, fp.created_at
      FROM public.flow_participants fp
      JOIN public.flows f ON f.flow_id = fp.flow_id
     WHERE insights.visible(f.user_id);

-- chat_messages carries no user_id of its own; it is copied from the message's session
-- at tiering (nasiko_event_store::chat_messages joins chat_sessions for it). Scope it
-- through the session's row, as flow_participants is scoped through its flow.
CREATE VIEW insights.chat_messages WITH (security_barrier) AS
    SELECT m.id, m.session_id, s.user_id, m.role, m.has_file_parts, m.timestamp,
           m.input_tokens, m.output_tokens, m.model, m.duration_ms, m.cost_usd,
           m.usage_estimated, m.trace_id, m.cache_read_tokens, m.cache_creation_tokens
      FROM public.chat_messages m
      JOIN public.chat_sessions s ON s.session_id = m.session_id
     WHERE insights.visible(s.user_id);

-- ── daily rollup ─────────────────────────────────────────────────────────────
CREATE VIEW insights.token_savings_daily WITH (security_barrier) AS
    SELECT day, user_id, agent_id, layer, program, provider, model, context_tier,
           rows, saved_input_tokens, saved_output_tokens, calibrated_tokens,
           uncalibrated_tokens, raw_cost_usd, priced_cost_usd, unpriced_tokens
      FROM public.token_savings_daily
     WHERE insights.visible(user_id);

-- ── read grant ───────────────────────────────────────────────────────────────
GRANT SELECT ON ALL TABLES IN SCHEMA insights TO insights_ro;
