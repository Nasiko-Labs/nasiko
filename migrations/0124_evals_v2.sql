-- Replay evals as the Evals section shows them: a dataset and its runs are one "eval" with a
-- name, built and checked in stages a person can follow.
--
-- - `eval_datasets.name`, `email_me`: what the person called the eval, and whether they asked to
--   be told when its tasks are ready (stored; this server sends no mail).
-- - `eval_tasks.stage` gains `gate`: the task's image is built and its tests are being checked,
--   so building the code and checking the tests show as two steps.
-- - `eval_jobs.started_at`: when the job's current claim began, so the time a build has left is
--   estimated from how long this person's earlier steps took.
-- - `eval_jobs.session_id`: a harvest job for one session only (retrying a session that could
--   not be read).
--
-- cold: compatible (none of these tables is tiered)

ALTER TABLE eval_datasets
    ADD COLUMN name TEXT,
    ADD COLUMN email_me BOOLEAN NOT NULL DEFAULT true;

ALTER TABLE eval_tasks DROP CONSTRAINT eval_tasks_stage_check;
ALTER TABLE eval_tasks ADD CONSTRAINT eval_tasks_stage_check
    CHECK (stage IN ('rewrite', 'build', 'gate', 'screen', 'review', 'done'));

ALTER TABLE eval_jobs
    ADD COLUMN started_at TIMESTAMPTZ,
    ADD COLUMN session_id TEXT;
