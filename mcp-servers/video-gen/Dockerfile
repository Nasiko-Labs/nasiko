FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 \
    python3-pil \
    python3-cairosvg \
    ffmpeg \
    fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --shell /bin/bash appuser

WORKDIR /app
COPY server.py /app/server.py
RUN chown -R appuser:appuser /app

USER appuser

# Listen on all interfaces so sibling containers can reach the server.
# VIDEO_GEN_TOKEN must be supplied at runtime (never baked into the image):
#   docker run -e VIDEO_GEN_TOKEN=... <image>
# When set, requests need `Authorization: Bearer <token>`.
ENV HOST=0.0.0.0 \
    VIDEO_GEN_TOKEN=""
EXPOSE 8080

CMD ["python3", "/app/server.py"]
