# Platform harness image: Codex behind the ACP-over-WebSocket shim.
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
ARG CODEX_VERSION=0.172.0
ARG CODEX_ACP_VERSION=2.13.0
RUN npm install -g @openai/codex@${CODEX_VERSION} @agentclientprotocol/codex-acp@${CODEX_ACP_VERSION}
# The adapter drives a Codex app server. Without this it would start the copy npm resolved for it
# among its own dependencies, a version this image does not pin.
ENV CODEX_PATH=/usr/local/bin/codex

# Every mode below Full access runs Codex without its own sandbox and asks before acting
# (patch-modes.mjs says why); the build fails when the adapter no longer has the modes it patches.
COPY patch-modes.mjs /tmp/patch-modes.mjs
RUN node /tmp/patch-modes.mjs "$(npm root -g)/@agentclientprotocol/codex-acp/dist/index.js" \
    && rm /tmp/patch-modes.mjs
# The adapter's own default is its Auto review mode, where Codex's model answers its own approval
# requests. Nasiko puts a session in its mode on every turn; this is where an unaligned one starts.
ENV INITIAL_AGENT_MODE=workspace-write

# The model catalog Codex reads, so a model outside Codex's own list gets no "Model metadata not
# found" warning in every reply (model-catalog.mjs says how). Built from the bundled catalog and
# base instructions of the Codex the adapter runs (CODEX_VERSION's release tag): bumping
# CODEX_VERSION means bumping both digests with it.
ARG CODEX_MODELS_SHA256=d50b6749506d97e5f334dbabcb666eb1689f423cf3e88cfabdcf3c536b873068
ARG CODEX_PROMPT_SHA256=ac8ae107a0d72fe3476b430afb161ea4e67da2e446d778aefc44828160559807
COPY model-catalog.mjs /tmp/model-catalog.mjs
RUN set -eu; \
    src="https://raw.githubusercontent.com/openai/codex/rust-v${CODEX_VERSION}/codex-rs/models-manager"; \
    curl -fsSL "$src/models.json" -o /tmp/models.json; \
    curl -fsSL "$src/prompt.md" -o /tmp/prompt.md; \
    echo "${CODEX_MODELS_SHA256}  /tmp/models.json" | sha256sum -c -; \
    echo "${CODEX_PROMPT_SHA256}  /tmp/prompt.md" | sha256sum -c -; \
    mkdir -p /opt/codex /etc/codex; \
    node /tmp/model-catalog.mjs /tmp/models.json /tmp/prompt.md /opt/codex/models.json; \
    printf 'model_catalog_json = "/opt/codex/models.json"\n' > /etc/codex/config.toml; \
    rm /tmp/model-catalog.mjs /tmp/models.json /tmp/prompt.md

# The commands Codex runs without asking (read-only.rules says which), in Codex's system config
# layer: root-owned and outside the session's HOME, so the agent cannot change them.
COPY read-only.rules /etc/codex/rules/read-only.rules

COPY harness-shim /usr/local/bin/harness-shim
# One shim per session in a shared pod; a provider using it overrides the command (ENTRYPOINT stays the shim).
COPY harness-supervisor /usr/local/bin/harness-supervisor

ENV HOME=/workspace/home
# No update-check opt-out is needed: the upgrade notice belongs to Codex's interactive terminal UI,
# which never runs here (the adapter starts `codex app-server`). The provider and model arrive per
# session as the server's harness profile: a `config.toml` the shim writes to `~/.codex` before the
# harness starts (Codex derives its home from the session's HOME), so nothing is baked here.
WORKDIR /workspace
# Debian's nobody:nogroup, the uid the sandbox providers use; they own the /workspace mount.
USER 65534:65534

EXPOSE 7000
ENV HARNESS_CMD="codex-acp"
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s CMD curl -fsS http://127.0.0.1:7000/healthz || exit 1
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/harness-shim"]
