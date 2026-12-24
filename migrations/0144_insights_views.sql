-- Dynamic Insights read surface (TECH-2026-050 A1, NAS-2058).
--
-- The `insights_pg_query` tool never sees base tables. It runs as the NOLOGIN role
-- `insights_ro` (SELECT only on the `insights` schema) inside a READ ONLY transaction,
-- over the scoped views below and nothing else. Each view is exactly one entry of
-- `nasiko_insights::spec::PG_VIEWS`, column for column; keep the two in step.
--
-- Scope (TECH-2026-050 §7) is set per request by the tool as session GUCs and read inside
-- every view, so a view can only ever return the caller's own rows:
--   insights.user_ids     CSV of the UUIDs the caller may see (their own; an org admin's
--                         members). Empty/unset => no rows (fail closed).
--   insights.scope_all    '1' => a fleet admin/superuser sees every row (ignores the list).
--   insights.unattributed '1' => also see rows with a NULL user_id (admins only; the trace
--                         materializer can write a row it could not attribute to a user).
-- Views read base tables with the view OWNER's privileges (not security_invoker), so
-- `insights_ro` needs no grant on any base table and a direct read of one is denied.
-- Every view is a security_barrier: the scope predicate runs before any caller expression, so a
-- failing cast in a caller's WHERE cannot quote another user's row in its error. Filters that
-- cannot fail (=, <, >= on the indexed columns) still reach the indexes. A view added to this
-- schema needs the option too, and so does a CREATE OR REPLACE of one, which otherwise drops it.

-- ── role + schema ────────────────────────────────────────────────────────────
-- Roles are cluster-global; guard the create so a shared cluster (dev + test DBs)
-- does not fail the migration on the second database. Parallel migrations (one test
-- DB per test) can both pass the NOT EXISTS check, so the loser's duplicate is ignored.
DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'insights_ro') THEN
        IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = current_user AND (rolsuper OR rolcreaterole)) THEN
            RAISE EXCEPTION 'role insights_ro is missing and % lacks CREATEROLE: an admin must run CREATE ROLE insights_ro NOLOGIN; GRANT insights_ro TO %; first', current_user, current_user;
        END IF;
        CREATE ROLE insights_ro NOLOGIN;
    END IF;
EXCEPTION WHEN duplicate_object OR unique_violation THEN
    NULL;
END $$;

-- The app connects as this role and drops to insights_ro with `SET LOCAL ROLE
-- insights_ro` inside the read-only transaction, so it must be a member of it.
-- Same race as above on pg_auth_members.
DO $$ BEGIN
    IF NOT pg_has_role(current_user, 'insights_ro', 'MEMBER') THEN
        GRANT insights_ro TO CURRENT_USER;
    END IF;
EXCEPTION WHEN duplicate_object OR unique_violation THEN
    NULL;
END $$;

CREATE SCHEMA insights;
REVOKE ALL ON SCHEMA insights FROM PUBLIC;
GRANT USAGE ON SCHEMA insights TO insights_ro;

-- ── scope ────────────────────────────────────────────────────────────────────
-- A barrier keeps a join from looking rows up one by one: a view reads all the caller may see
-- before it joins. So each view finds the caller's rows through the user_id index, which matches
-- the bare column but not a function of it. It is three parts, of which one or two run for a
-- given caller: their own rows, every row (a superuser), and the rows of no user (an admin,
-- beside their members'). The parts never overlap.

-- The users whose rows the caller may see; NULL, which matches no row, when none are set (fail
-- closed) or when the caller sees every row (the second part returns those). STABLE, reads only
-- session GUCs, touches no table.
CREATE FUNCTION insights.own_users() RETURNS uuid[]
    LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN current_setting('insights.scope_all', true) = '1' THEN NULL
                ELSE string_to_array(nullif(current_setting('insights.user_ids', true), ''), ',')::uuid[]
           END
$$;
REVOKE ALL ON FUNCTION insights.own_users() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION insights.own_users() TO insights_ro;

-- The three parts over one source, so the rule and each column list are written once. `owner` is
-- the bare column; `no_owner` is how this source marks a row of no user.
CREATE FUNCTION pg_temp.scoped(columns text, source text, owner text, no_owner text) RETURNS text
    LANGUAGE sql AS $$
    SELECT format(
        'SELECT %1$s FROM %2$s
          WHERE %3$s = ANY (insights.own_users()) AND NOT (%4$s)
            AND current_setting(''insights.scope_all'', true) IS DISTINCT FROM ''1''
         UNION ALL
         SELECT %1$s FROM %2$s
          WHERE current_setting(''insights.scope_all'', true) = ''1''
         UNION ALL
         SELECT %1$s FROM %2$s
          WHERE %4$s
            AND current_setting(''insights.unattributed'', true) = ''1''
            AND current_setting(''insights.scope_all'', true) IS DISTINCT FROM ''1''',
        columns, source, owner, no_owner)
$$;

CREATE FUNCTION pg_temp.scoped_view(name text, VARIADIC sources text[]) RETURNS void
    LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('CREATE VIEW insights.%I WITH (security_barrier) AS %s',
                   name, array_to_string(sources, ' UNION ALL '));
END
$$;

-- ── all-history spend ────────────────────────────────────────────────────────
-- Hot trace_usage rows plus the daily totals of the tiered ones: both halves of
-- public.trace_spend, reordered to the spec's columns. They are read directly because that view
-- turns the rollup's nil user into NULL, and the index does not match the result. Keep the two
-- in step.
SELECT pg_temp.scoped_view('trace_spend',
    pg_temp.scoped(
        'started_at AS ts, user_id, agent_id, agent_name, model, provider, source,
         1::bigint AS traces, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
         cost_usd, prompt_cost_usd, completion_cost_usd,
         COALESCE(latency_ms, 0::bigint) AS latency_sum,
         (latency_ms IS NOT NULL)::integer::bigint AS latency_count,
         tool_call_count, COALESCE(error_count, 0)::bigint AS error_count',
        'public.trace_usage', 'user_id', 'user_id IS NULL'),
    pg_temp.scoped(
        $c$(day::timestamp AT TIME ZONE 'UTC'),
         NULLIF(user_id, '00000000-0000-0000-0000-000000000000'::uuid),
         NULLIF(agent_id, '00000000-0000-0000-0000-000000000000'::uuid),
         agent_name, NULLIF(model, ''), NULLIF(provider, ''), source,
         traces, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
         cost_usd, prompt_cost_usd, completion_cost_usd, latency_sum, latency_count,
         tool_call_count, error_count$c$,
        'public.trace_usage_daily', 'user_id',
        $c$user_id = '00000000-0000-0000-0000-000000000000'::uuid$c$));

-- Every history-selection report in one view: hot context_reports rows plus the daily
-- totals of tiered ones. Built like public.context_reports_spend (0079) but carrying the
-- strategy/level/fallback both sides hold, and without its frozen costs.
SELECT pg_temp.scoped_view('context_reports_spend',
    pg_temp.scoped(
        'created_at, user_id, agent_id, session_id, trace_id, span_id, strategy, level, fallback,
         1::bigint AS reports, pool_messages::bigint AS pool_messages,
         kept_messages::bigint AS kept_messages, pool_tokens, kept_tokens, compressed_bytes_saved',
        'public.context_reports', 'user_id', 'user_id IS NULL'),
    pg_temp.scoped(
        $c$(day::timestamp AT TIME ZONE 'UTC'), user_id,
         NULLIF(agent_id, '00000000-0000-0000-0000-000000000000'::uuid),
         NULL::text, NULL::text, NULL::text, strategy, level, fallback,
         reports, messages_dropped, 0::bigint, pool_tokens, kept_tokens, compressed_bytes$c$,
        'public.context_reports_daily', 'user_id', 'user_id IS NULL'));

-- ── hot raw rows ─────────────────────────────────────────────────────────────
SELECT pg_temp.scoped_view('trace_usage', pg_temp.scoped(
    'trace_id, agent_name, session_id, agent_id, user_id, model, provider,
     input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
     cost_usd, prompt_cost_usd, completion_cost_usd, latency_ms, tool_call_count,
     error_count, cost_estimated, source, started_at, materialized_at',
    'public.trace_usage', 'user_id', 'user_id IS NULL'));

SELECT pg_temp.scoped_view('tool_calls', pg_temp.scoped(
    'trace_id, call_id, user_id, agent_id, agent_name, session_id,
     tool_name, tool_kind, status, duration_ms, started_at, created_at',
    'public.tool_calls', 'user_id', 'user_id IS NULL'));

SELECT pg_temp.scoped_view('token_savings', pg_temp.scoped(
    'id, user_id, agent_id, flow_id, session_id, provider, model, layer, program,
     method, context_tier, bytes_before, bytes_after, saved_input_tokens,
     saved_output_tokens, saved_cost_usd, token_estimated, created_at',
    'public.token_savings', 'user_id', 'user_id IS NULL'));

SELECT pg_temp.scoped_view('context_reports', pg_temp.scoped(
    'id, user_id, agent_id, session_id, trace_id, span_id, strategy, level, budget,
     fallback, pool_messages, pool_tokens, kept_messages, kept_tokens,
     compressed_bytes_saved, created_at',
    'public.context_reports', 'user_id', 'user_id IS NULL'));

SELECT pg_temp.scoped_view('user_setting_changes', pg_temp.scoped(
    'id, user_id, field, from_value, to_value, changed_at',
    'public.user_setting_changes', 'user_id', 'user_id IS NULL'));

SELECT pg_temp.scoped_view('flows', pg_temp.scoped(
    'id, flow_id, user_id, session_id, parent_flow_id, root_agent_id, root_agent_name,
     status, max_depth_reached, total_invocations, total_tokens_used, total_cost_usd,
     duration_ms, created_at, completed_at',
    'public.flows', 'user_id', 'user_id IS NULL'));

-- flow_participants carries no user_id of its own (it is denormalized from the flow at
-- tiering); scope it through the flow's row (TECH-2026-050 §7).
SELECT pg_temp.scoped_view('flow_participants', pg_temp.scoped(
    'fp.flow_id, fp.agent_id, f.user_id, fp.created_at',
    'public.flow_participants fp JOIN public.flows f ON f.flow_id = fp.flow_id',
    'f.user_id', 'f.user_id IS NULL'));

-- chat_messages carries no user_id of its own; it is copied from the message's session
-- at tiering (nasiko_event_store::chat_messages joins chat_sessions for it). Scope it
-- through the session's row, as flow_participants is scoped through its flow.
SELECT pg_temp.scoped_view('chat_messages', pg_temp.scoped(
    'm.id, m.session_id, s.user_id, m.role, m.has_file_parts, m.timestamp,
     m.input_tokens, m.output_tokens, m.model, m.duration_ms, m.cost_usd,
     m.usage_estimated, m.trace_id, m.cache_read_tokens, m.cache_creation_tokens',
    'public.chat_messages m JOIN public.chat_sessions s ON s.session_id = m.session_id',
    's.user_id', 's.user_id IS NULL'));

-- ── daily rollup ─────────────────────────────────────────────────────────────
SELECT pg_temp.scoped_view('token_savings_daily', pg_temp.scoped(
    'day, user_id, agent_id, layer, program, provider, model, context_tier,
     rows, saved_input_tokens, saved_output_tokens, calibrated_tokens,
     uncalibrated_tokens, raw_cost_usd, priced_cost_usd, unpriced_tokens',
    'public.token_savings_daily', 'user_id', 'user_id IS NULL'));

-- ── usernames ────────────────────────────────────────────────────────────────
-- The views above name a user by user_id only; this one gives the username, and nothing else from
-- `users`. A user always has an id, so there are no rows of no user.
SELECT pg_temp.scoped_view('users', pg_temp.scoped(
    'id AS user_id, username',
    'public.users', 'id', 'false'));

DROP FUNCTION pg_temp.scoped_view(text, text[]);
DROP FUNCTION pg_temp.scoped(text, text, text, text);

-- ── read grant ───────────────────────────────────────────────────────────────
GRANT SELECT ON ALL TABLES IN SCHEMA insights TO insights_ro;
