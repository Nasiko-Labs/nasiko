# claude-code harness image

Runs `claude-agent-acp` (`@agentclientprotocol/claude-agent-acp`, ACP over stdio) behind `harness-shim`, which serves it at
`ws://<host>:7000/acp`. Image: `nasiko/harness-claude-code:<tag>`.

Versions are build args (`CLAUDE_CODE_VERSION`, `CLAUDE_AGENT_ACP_VERSION`), pinned in the Dockerfile and in
`just build-harness-images` (`2.1.337` and `0.115.1`). The adapter drives the Claude Code CLI its own
`@anthropic-ai/claude-agent-sdk` ships, which needs Claude Code 2.1.326 or later; `CLAUDE_CODE_VERSION` is that same
release, so the `claude` on PATH matches it. Like the other harness images it also carries `harness-supervisor`.
See [../README.md](../README.md) for the shim contract and build steps.
