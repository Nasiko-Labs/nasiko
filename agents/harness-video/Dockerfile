# Nasiko Rust harness as a deployable A2A video producer agent.
# Build context needs a prebuilt static `nasiko-harness` (x86_64-unknown-linux-musl),
# e.g. `cargo zigbuild --release --target x86_64-unknown-linux-musl -p nasiko-harness`.
FROM python:3.12-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        ffmpeg \
        fonts-dejavu-core \
        libcairo2 \
        tini \
    && pip install --no-cache-dir pillow cairosvg \
    && rm -rf /var/lib/apt/lists/*

COPY nasiko-harness /usr/local/bin/nasiko-harness
COPY AgentCard.json /app/AgentCard.json
COPY video_kit.py /usr/local/lib/video_kit.py

ENV HOME=/workspace/home \
    NASIKO_HARNESS_WORKSPACE=/workspace \
    PYTHONPATH=/usr/local/lib
# OPENAI_BASE_URL, OPENAI_API_KEY, NASIKO_HARNESS_MODEL are injected at deploy time.
RUN mkdir -p /workspace && chown 65534:65534 /workspace
WORKDIR /workspace
USER 65534:65534

EXPOSE 8000
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/nasiko-harness", "a2a", "--listen", "0.0.0.0:8000"]
