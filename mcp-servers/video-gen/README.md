# Video Generation MCP Server

Lightweight Python 3 Streamable HTTP MCP server for deterministic slide video rendering, concatenation, probing, and frame extraction.

## Endpoints

- `POST /mcp` (and `POST /`) — MCP JSON-RPC 2.0 (`initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`)
- `GET /health` — Health check

## Tools

| Tool | Description | Required Args |
|---|---|---|
| `render_slide_clip` | Render MP4 slide clip (H.264 `yuv420p`, default 1920x1080 @ 24fps) with optional subtitle, bullets, and inline SVG chart | `output_path`, `title` |
| `concat_videos` | Concatenate MP4 clips using `ffmpeg -f concat` | `input_paths`, `output_path` |
| `probe_video` | Inspect video metadata (`duration_s`, `width`, `height`, `codec`, `fps`, `size_bytes`) via `ffprobe` | `input_path` |
| `extract_frame` | Extract PNG frame at `timestamp_s` (optional `return_base64: true`) | `input_path`, `output_path` |

## Local Run

```bash
PORT=8080 python3 server.py
```

Verify health:

```bash
curl http://localhost:8080/health
```

## Docker Build & Run

```bash
docker build -t video-gen-mcp .
docker run --rm -p 8080:8080 video-gen-mcp
```

## Register with Nasiko MCP Gateway

Register the server URL (`http://<host>:8080/mcp`) as an MCP connector in Nasiko (`POST /api/mcp/connectors`), or upload the directory/zip via `POST /api/mcp/connectors/upload`. The server listens on `0.0.0.0:$PORT` (default `8080`) and serves Streamable HTTP at `/mcp`.

## Tests

```bash
python3 -m unittest discover -s tests -v
```
