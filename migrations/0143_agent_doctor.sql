-- Doctor (PRD 009, Phase 2): what X-ray's Doctor proposed for a report, and what the developer chose.
--
-- Proposals are made for every source report while its files are unpacked: one per finding that is a
-- problem, of the kind its rule allows (`fix`, `draft`, `guide`). For a web upload or a GitHub import with a blocking
-- problem Doctor can fix, the files are kept in the platform's blob store for 24 hours
-- (`agent_doctor_kept_sources`), until the developer chooses: `manual` deletes them; `doctor` applies
-- the fixes to them, queues a normal build (`doctor_build_id`) and keeps the change as a patch
-- (`doctor_diff`), then deletes them. A GitHub import also gets a pull request with the change
-- (`doctor_pull_request_url`). A sweep deletes files no one chose for once their time is up.
ALTER TABLE agent_xray_reports
    ADD COLUMN choice          TEXT CHECK (choice IN ('doctor', 'manual')),
    ADD COLUMN chosen_by       UUID,
    ADD COLUMN chosen_at       TIMESTAMPTZ,
    ADD COLUMN doctor_build_id UUID REFERENCES agent_builds(id) ON DELETE SET NULL,
    ADD COLUMN doctor_diff     TEXT,
    -- A GitHub import's pull request with Doctor's change, or why it could not be opened.
    ADD COLUMN doctor_pull_request_url   TEXT,
    ADD COLUMN doctor_pull_request_error TEXT,
    ADD CONSTRAINT agent_xray_reports_chosen CHECK ((choice IS NULL) = (chosen_at IS NULL));

-- A report's kept files. No foreign key on purpose: a failed first upload deletes its agent, and its
-- reports with it, and the row must outlive them so the sweep still deletes the files.
CREATE TABLE agent_doctor_kept_sources (
    report_id  UUID        PRIMARY KEY,
    -- The files' key in the blob store (`private:xray-source:<report id>`).
    source_key TEXT        NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);

-- Where a GitHub import's files came from: Doctor's pull request starts at that commit and is
-- proposed for that branch.
CREATE TABLE agent_doctor_github_sources (
    build_id UUID PRIMARY KEY REFERENCES agent_builds(id) ON DELETE CASCADE,
    repo     TEXT NOT NULL,
    branch   TEXT NOT NULL,
    base_sha TEXT NOT NULL
);

-- Kept files to delete once their time is up.
CREATE INDEX agent_doctor_kept_sources_expiry_idx ON agent_doctor_kept_sources (expires_at);

CREATE TABLE agent_doctor_proposals (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    report_id   UUID        NOT NULL REFERENCES agent_xray_reports(id) ON DELETE CASCADE,
    -- The proposal's place among the report's proposals, from 0.
    position    INT         NOT NULL,
    rule_id     TEXT        NOT NULL,
    kind        TEXT        NOT NULL CHECK (kind IN ('fix', 'draft', 'guide')),
    -- The unified diff; NULL for a guide.
    diff        TEXT,
    -- The whole `nasiko_xray::doctor::Proposal`: its edits, steps and the finding it answers.
    proposal    JSONB       NOT NULL,
    status      TEXT        NOT NULL DEFAULT 'offered' CHECK (status IN ('offered', 'accepted', 'rejected')),
    decided_by  UUID,
    decided_at  TIMESTAMPTZ,
    UNIQUE (report_id, position)
);
