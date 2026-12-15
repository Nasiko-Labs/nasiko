-- When a signed-in session first looked up a pairing code (`POST /api/devices/pair/preview`).
--
-- The waiting phone reads it through its poll and says "found on your computer, confirm it there",
-- so the person sees their code arrived. It also tells someone who was sent a code by a stranger
-- that it is being looked at. Nothing else reads it. Existing rows were never previewed.
ALTER TABLE device_pairings ADD COLUMN previewed_at TIMESTAMPTZ;
