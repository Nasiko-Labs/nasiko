-- Daily totals of tiered tool calls (TECH-2026-050 INS-12). Until now a tool call that
-- moved to Lance left nothing in Postgres, so a count over a long range had to scan Lance.
-- Tiering now rolls each `tool_calls` batch up here in the transaction that deletes its
-- hot rows (nasiko_event_store `finish_tool_calls_batch`). Kept forever, like the other
-- rollups. Nil UUID / '' stand for NULL so every key column can sit in the primary key.
-- The TRD's `mcp_server` key is `tool_kind`: tool_calls records no server.
CREATE TABLE tool_calls_daily (
    day          DATE   NOT NULL,
    user_id      UUID   NOT NULL,
    agent_id     UUID   NOT NULL,
    agent_name   TEXT   NOT NULL,
    tool_kind    TEXT   NOT NULL,
    tool_name    TEXT   NOT NULL,
    status       TEXT   NOT NULL,
    calls        BIGINT NOT NULL DEFAULT 0,
    failures     BIGINT NOT NULL DEFAULT 0,
    -- failures: status 'error' (platform agents), 'failed' or 'timed_out' (coding agents).
    -- total_ms / timed_calls is the mean duration: a call without a duration adds to neither.
    total_ms     BIGINT NOT NULL DEFAULT 0,
    timed_calls  BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (day, user_id, agent_id, agent_name, tool_kind, tool_name, status)
);
CREATE INDEX idx_tool_calls_daily_user_day ON tool_calls_daily (user_id, day);

-- The tool_calls batches tiered before this migration: deleted from Postgres with no
-- rollup. Tiering reads each one back from Lance, adds it to tool_calls_daily and removes
-- it from this list in one transaction (nasiko_event_store `backfill_tool_calls_daily`);
-- an empty list costs one indexless read a run. A batch still `writing` is not listed:
-- its recovery rolls it up like any new batch.
CREATE TABLE tool_calls_daily_backfill (
    batch_id UUID PRIMARY KEY
);
INSERT INTO tool_calls_daily_backfill (batch_id)
    SELECT batch_id FROM tier_batches WHERE table_name = 'tool_calls' AND state = 'live';

-- Tiered days only, in the three parts of the other insights views (0142): the caller's own rows,
-- every row, the rows of no user. The nil keys map back to NULL in the output only, so that the
-- index still matches user_id. Hot rows are insights.tool_calls.
CREATE VIEW insights.tool_calls_daily WITH (security_barrier) AS
    SELECT day,
           NULLIF(user_id, '00000000-0000-0000-0000-000000000000'::uuid) AS user_id,
           NULLIF(agent_id, '00000000-0000-0000-0000-000000000000'::uuid) AS agent_id,
           agent_name, NULLIF(tool_kind, '') AS tool_kind, tool_name, status,
           calls, failures, total_ms, timed_calls
      FROM public.tool_calls_daily
     WHERE user_id = ANY (insights.own_users())
       AND NOT (user_id = '00000000-0000-0000-0000-000000000000'::uuid)
       AND current_setting('insights.scope_all', true) IS DISTINCT FROM '1'
    UNION ALL
    SELECT day,
           NULLIF(user_id, '00000000-0000-0000-0000-000000000000'::uuid) AS user_id,
           NULLIF(agent_id, '00000000-0000-0000-0000-000000000000'::uuid) AS agent_id,
           agent_name, NULLIF(tool_kind, '') AS tool_kind, tool_name, status,
           calls, failures, total_ms, timed_calls
      FROM public.tool_calls_daily
     WHERE current_setting('insights.scope_all', true) = '1'
    UNION ALL
    SELECT day,
           NULLIF(user_id, '00000000-0000-0000-0000-000000000000'::uuid) AS user_id,
           NULLIF(agent_id, '00000000-0000-0000-0000-000000000000'::uuid) AS agent_id,
           agent_name, NULLIF(tool_kind, '') AS tool_kind, tool_name, status,
           calls, failures, total_ms, timed_calls
      FROM public.tool_calls_daily
     WHERE user_id = '00000000-0000-0000-0000-000000000000'::uuid
       AND current_setting('insights.unattributed', true) = '1'
       AND current_setting('insights.scope_all', true) IS DISTINCT FROM '1';
GRANT SELECT ON insights.tool_calls_daily TO insights_ro;
