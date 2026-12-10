# Platform harness image: Claude Code behind the ACP-over-WebSocket shim.
# Build via `just build-harness-images`, which places prebuilt static
# `harness-shim` and `harness-supervisor` binaries in this build context.
FROM node:22-bookworm-slim

# curl exists only for the HEALTHCHECK below. Kubernetes ignores HEALTHCHECK; the provider
# probes /healthz itself. tini is the init process: the shim would otherwise be PID 1, and
# tokio only reaps its own child, so backgrounded grandchildren would become zombies.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates curl openssh-client tini \
    && rm -rf /var/lib/apt/lists/*

# Pinned to concrete releases (checked on npm); `just build-harness-images` passes the same pins.
# The adapter runs the Claude Code CLI its `@anthropic-ai/claude-agent-sdk` ships (0.3.337 carries
# Claude Code 2.1.337), not the one on PATH; CLAUDE_CODE_VERSION is that same release, so the
# `claude` a shell in the sandbox finds is the one the adapter drives.
ARG CLAUDE_CODE_VERSION=2.1.337
ARG CLAUDE_AGENT_ACP_VERSION=0.115.1
RUN npm install -g @anthropic-ai/claude-code@${CLAUDE_CODE_VERSION} @agentclientprotocol/claude-agent-acp@${CLAUDE_AGENT_ACP_VERSION}

# Claude Code's managed settings, which nothing in the session can override. The adapter runs
# Claude Code's own tools in the sandbox (nothing reaches Nasiko but the permission requests it
# sends), so what it asks about is what Nasiko can decide:
# - `defaultMode: default`: a session starts asking, not in Claude Code's own `auto`, where it
#   decides permissions itself, before Nasiko applies the session's mode.
# - `ask: ["Bash"]`: every command is asked about, even one Claude Code reads as harmless (`ls`).
# - bypass and Claude Code's `auto` mode off: the loosest mode it can be in is `acceptEdits`,
#   which edits the workspace without asking and asks about anything outside it.
COPY managed-settings.json /etc/claude-code/managed-settings.json
COPY harness-shim /usr/local/bin/harness-shim
# One shim per session in a shared pod; a provider using it overrides the command (ENTRYPOINT stays the shim).
COPY harness-supervisor /usr/local/bin/harness-supervisor

ENV HOME=/workspace/home
# The image is immutable; a self-update would only fail or drift from the pinned version.
ENV DISABLE_AUTOUPDATER=1
WORKDIR /workspace
# Debian's nobody:nogroup, the uid the sandbox providers use; they own the /workspace mount.
USER 65534:65534

EXPOSE 7000
ENV HARNESS_CMD="claude-agent-acp"
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s CMD curl -fsS http://127.0.0.1:7000/healthz || exit 1
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/harness-shim"]
