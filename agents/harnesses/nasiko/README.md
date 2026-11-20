# Nasiko harness image

Runs `nasiko-harness acp` (crate `harness-rs`) behind `harness-shim`, served at
`ws://<host>:7000/acp`. Image: `nasiko/harness-nasiko:<tag>`. Like the other harness images it
also carries `harness-supervisor`.

Per-session env: `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `NASIKO_HARNESS_MODEL`,
`NASIKO_HARNESS_READ_ONLY` (`1` when the agent's HITL toggle is on).
