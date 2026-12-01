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
EXPOSE 8080

CMD ["python3", "/app/server.py"]
