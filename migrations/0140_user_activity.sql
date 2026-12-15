-- What each person did, newest first, for "Handled today" on the phone and any other surface that shows a person
-- their own day (NAS-2073). One row per action that changed something: a request decided or dismissed, a problem
-- marked handled, an agent restarted, a provider synced or given a new key. Written by the endpoints themselves
-- (`oss/server/src/activity.rs`), from any surface: `device_id` is the paired phone when a phone did it.
--
-- Only names and ids: never an answer's text, a key, or anything the action carried. A row is the person's own and
-- only they read it (`GET /api/me/activity`). Kept 30 days, pruned on write.
CREATE TABLE user_activity (
    id          BIGSERIAL PRIMARY KEY,
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id   UUID,
    kind        TEXT NOT NULL,
    subject_id  TEXT NOT NULL,
    subject     TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX user_activity_user_time ON user_activity (user_id, created_at DESC);
