# Platform harness image: Nasiko's own harness behind the ACP-over-WebSocket shim.
# Build via `just build-harness-images`, which places prebuilt static `harness-shim`,
# `harness-supervisor` and `nasiko-harness` binaries in this build context.
FROM debian:bookworm-slim

# curl exists only for the HEALTHCHECK below; tini reaps backgrounded grandchildren.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates curl openssh-client tini \
    && rm -rf /var/lib/apt/lists/*

COPY harness-shim /usr/local/bin/harness-shim
COPY harness-supervisor /usr/local/bin/harness-supervisor
COPY nasiko-harness /usr/local/bin/nasiko-harness

ENV HOME=/workspace/home
# OPENAI_BASE_URL, OPENAI_API_KEY, NASIKO_HARNESS_MODEL and NASIKO_HARNESS_READ_ONLY arrive
# per session (base env + the server's harness profile), never baked here.
WORKDIR /workspace
USER 65534:65534

EXPOSE 7000
ENV HARNESS_CMD="nasiko-harness acp"
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s CMD curl -fsS http://127.0.0.1:7000/healthz || exit 1
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/harness-shim"]
