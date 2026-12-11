-- Agent X-ray (PRD 009): what a static check of an agent's source found, before it was built.
--
-- One report per check, written for every source way in (zip upload, clone, GitHub import, source
-- update, a build without deploy, and the catalog's zip, repository and registry imports) once the
-- source is unpacked and before the image is built, so a build page never shows a build without one.
-- An agent that arrives as an image (`nasiko push`, a deploy by image through `POST /api/containers`,
-- a registry image import, a seed or internal agent) is checked from its image's layers; an external agent gets a report of what registering
-- or syncing it saw at its address.
-- After a deploy, the live check adds what it saw to the same report. A check that could not finish (an error, the time limit) still
-- writes a row, with `error` set and no `report`: X-ray never fails or delays a build.
--
-- `report` is the whole `nasiko_xray::schema::XrayReport`, as the API returns it. The findings are
-- also kept one per row, so they can be counted by rule across agents without reading every report.
CREATE TABLE agent_xray_reports (
    id           UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id     UUID        NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    -- NULL for a check with no build behind it (an image or an external agent).
    build_id     UUID        REFERENCES agent_builds(id) ON DELETE SET NULL,
    -- `upload`, `clone`, `update`, `registry`, `build`, `push`, `deploy`, `seed` or `external`.
    way_in       TEXT        NOT NULL,
    -- The report's verdict (`can_run_confirmed`, `can_run_unconfirmed`, `cannot_run`,
    -- `partly_checked`); NULL when the check did not finish.
    verdict      TEXT,
    language     TEXT,
    rule_version TEXT        NOT NULL,
    report       JSONB,
    -- The report as the user reads it (`nasiko_xray::render::render_report`).
    summary      TEXT,
    error        TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT agent_xray_reports_finished_or_failed CHECK ((report IS NULL) = (error IS NOT NULL))
);

-- The latest report of an agent.
CREATE INDEX agent_xray_reports_agent_idx ON agent_xray_reports (agent_id, created_at DESC);
-- One report per build: a retried build job replaces its report rather than adding one.
CREATE UNIQUE INDEX agent_xray_reports_build_idx ON agent_xray_reports (build_id) WHERE build_id IS NOT NULL;

CREATE TABLE agent_xray_findings (
    report_id UUID NOT NULL REFERENCES agent_xray_reports(id) ON DELETE CASCADE,
    -- The finding's place in the report, from 0.
    position  INT  NOT NULL,
    rule_id   TEXT NOT NULL,
    -- `pass`, `gap` or `unknown`.
    outcome   TEXT NOT NULL,
    -- `source`, `image` or `after_deploy`.
    stage     TEXT NOT NULL,
    PRIMARY KEY (report_id, position)
);

-- How often each rule fires, across agents.
CREATE INDEX agent_xray_findings_rule_idx ON agent_xray_findings (rule_id, outcome);
