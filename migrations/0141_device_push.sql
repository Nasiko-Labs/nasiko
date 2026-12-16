-- Push notifications to paired phones (NAS-1839).
--
-- A phone registers the address its platform's push service gave it (an APNs device token or
-- an FCM registration token). `push_service` says which service, and for Apple which
-- environment: a TestFlight or App Store build talks to production APNs, an Xcode debug build
-- to the sandbox. Revoking the device clears both (`router/devices.rs`).
ALTER TABLE user_devices
    ADD COLUMN push_token            TEXT,
    ADD COLUMN push_service          TEXT CHECK (push_service IN ('apns', 'apns_sandbox', 'fcm')),
    ADD COLUMN push_token_updated_at TIMESTAMPTZ,
    ADD CONSTRAINT chk_user_devices_push_pair
        CHECK ((push_token IS NULL) = (push_service IS NULL));

-- The push sweeper (`push/sweeper.rs`) is the outbox: a request is announced once
-- (`pushed_at`), and once it leaves `pending` the phones are told to take the notification
-- down and update the badge (`push_cleared_at`). A request that nobody could be told about
-- gets both stamps at once, so neither pass looks at it again.
ALTER TABLE hitl_requests
    ADD COLUMN pushed_at       TIMESTAMPTZ,
    ADD COLUMN push_cleared_at TIMESTAMPTZ;

CREATE INDEX idx_hitl_push_new ON hitl_requests (created_at)
    WHERE status = 'pending' AND pushed_at IS NULL;
CREATE INDEX idx_hitl_push_clear ON hitl_requests (updated_at)
    WHERE pushed_at IS NOT NULL AND push_cleared_at IS NULL AND status <> 'pending';
