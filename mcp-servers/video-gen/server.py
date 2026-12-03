#!/usr/bin/env python3
"""Production-ready Video Generation MCP Server (Streamable HTTP / JSON-RPC 2.0).

Exposes 4 deterministic tools:
  - render_slide_clip
  - concat_videos
  - probe_video
  - extract_frame

Endpoints:
  - POST /mcp (and POST /) : MCP Streamable HTTP JSON-RPC 2.0
  - GET  /health           : Health check
"""

from __future__ import annotations

import base64
import io
import json
import os
import subprocess
import tempfile
import textwrap
import uuid
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

PROTOCOL_VERSION = "2025-03-26"
SERVER_NAME = "video-gen-mcp"
SERVER_VERSION = "1.0.0"

DEFAULT_WIDTH = 1920
DEFAULT_HEIGHT = 1080
DEFAULT_FPS = 24
DEFAULT_DURATION_S = 5.0
DEFAULT_BG_COLOR = "#0F172A"
DEFAULT_ACCENT_COLOR = "#38BDF8"
DEFAULT_FADE_S = 0.4

# Resource bounds: a single call may not ask for unbounded CPU/memory.
MAX_WIDTH = 3840
MAX_HEIGHT = 2160
MAX_FPS = 60
MAX_DURATION_S = 120.0
MAX_BODY_BYTES = 8 * 1024 * 1024
SUBPROCESS_TIMEOUT_S = float(os.environ.get("VIDEO_GEN_TIMEOUT_S", "300"))


def _root() -> Path:
    """All file paths a tool touches must live under this directory."""
    return Path(os.environ.get("VIDEO_GEN_ROOT", tempfile.gettempdir())).resolve()


class ToolValidationError(ValueError):
    """Raised when tool arguments fail validation."""


class ToolExecutionError(RuntimeError):
    """Raised when ffmpeg/ffprobe or rendering fails."""


def confine_path(path_str: str, root: Path | None = None) -> str:
    """Resolves `path_str` (relative paths are taken from the root) and refuses
    anything outside the root, including `..` and symlink escapes."""
    base = (root or _root()).resolve()
    p = Path(path_str)
    resolved = (p if p.is_absolute() else base / p).resolve()
    if not resolved.is_relative_to(base):
        raise ToolValidationError(f"path is outside the allowed root: {path_str}")
    return str(resolved)


def check_render_bounds(width: int, height: int, fps: int, duration_s: float) -> None:
    if width > MAX_WIDTH or height > MAX_HEIGHT:
        raise ToolValidationError(f"width/height must be <= {MAX_WIDTH}x{MAX_HEIGHT}")
    if fps > MAX_FPS:
        raise ToolValidationError(f"fps must be <= {MAX_FPS}")
    if duration_s > MAX_DURATION_S:
        raise ToolValidationError(f"duration_s must be <= {MAX_DURATION_S}")


# ---------------------------------------------------------------------------
# Tool schemas
# ---------------------------------------------------------------------------

TOOLS: list[dict[str, Any]] = [
    {
        "name": "render_slide_clip",
        "description": (
            "Render a deterministic MP4 slide clip (H.264 yuv420p) from structured "
            "title, optional subtitle, optional bullets, and optional inline SVG chart."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "output_path": {
                    "type": "string",
                    "description": "Destination MP4 file path.",
                },
                "duration_s": {
                    "type": "number",
                    "description": "Clip duration in seconds (default 5.0).",
                    "default": DEFAULT_DURATION_S,
                    "exclusiveMinimum": 0,
                },
                "title": {
                    "type": "string",
                    "description": "Main slide title.",
                },
                "subtitle": {
                    "type": "string",
                    "description": "Optional subtitle text.",
                },
                "bullets": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional list of bullet points.",
                },
                "svg_content": {
                    "type": "string",
                    "description": "Optional inline SVG markup rendered on the right side.",
                },
                "bg_color": {
                    "type": "string",
                    "description": "Background hex color (default #0F172A).",
                    "default": DEFAULT_BG_COLOR,
                },
                "accent_color": {
                    "type": "string",
                    "description": "Accent hex color (default #38BDF8).",
                    "default": DEFAULT_ACCENT_COLOR,
                },
                "fade_s": {
                    "type": "number",
                    "description": "Fade-in and fade-out duration in seconds (default 0.4).",
                    "default": DEFAULT_FADE_S,
                    "minimum": 0,
                },
                "width": {
                    "type": "integer",
                    "description": "Video width in pixels (default 1920).",
                    "default": DEFAULT_WIDTH,
                    "minimum": 64,
                },
                "height": {
                    "type": "integer",
                    "description": "Video height in pixels (default 1080).",
                    "default": DEFAULT_HEIGHT,
                    "minimum": 64,
                },
                "fps": {
                    "type": "integer",
                    "description": "Frames per second (default 24).",
                    "default": DEFAULT_FPS,
                    "minimum": 1,
                },
            },
            "required": ["output_path", "title"],
            "additionalProperties": False,
        },
    },
    {
        "name": "concat_videos",
        "description": "Concatenate multiple video files into a single MP4 using ffmpeg concat demuxer.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "input_paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "description": "Ordered list of input video paths.",
                },
                "output_path": {
                    "type": "string",
                    "description": "Destination MP4 file path.",
                },
                "reencode": {
                    "type": "boolean",
                    "description": "Re-encode to H.264 yuv420p instead of stream copy (default false).",
                    "default": False,
                },
            },
            "required": ["input_paths", "output_path"],
            "additionalProperties": False,
        },
    },
    {
        "name": "probe_video",
        "description": "Inspect a video file with ffprobe and return duration, dimensions, codec, fps, and size.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "input_path": {
                    "type": "string",
                    "description": "Path to video file.",
                },
            },
            "required": ["input_path"],
            "additionalProperties": False,
        },
    },
    {
        "name": "extract_frame",
        "description": "Extract a single PNG frame at timestamp_s from a video file.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "input_path": {
                    "type": "string",
                    "description": "Source video file path.",
                },
                "output_path": {
                    "type": "string",
                    "description": "Destination PNG file path.",
                },
                "timestamp_s": {
                    "type": "number",
                    "description": "Timestamp in seconds (default 0.0).",
                    "default": 0.0,
                    "minimum": 0,
                },
                "return_base64": {
                    "type": "boolean",
                    "description": "Include base64-encoded PNG in response (default false).",
                    "default": False,
                },
            },
            "required": ["input_path", "output_path"],
            "additionalProperties": False,
        },
    },
]


# ---------------------------------------------------------------------------
# Pure command builders & parsers
# ---------------------------------------------------------------------------

def build_render_ffmpeg_cmd(
    output_path: str,
    width: int = DEFAULT_WIDTH,
    height: int = DEFAULT_HEIGHT,
    fps: int = DEFAULT_FPS,
    duration_s: float = DEFAULT_DURATION_S,
    fade_s: float = DEFAULT_FADE_S,
) -> list[str]:
    """Build deterministic ffmpeg command reading raw RGB24 frames from stdin."""
    if width < 64 or height < 64:
        raise ToolValidationError("width and height must be >= 64")
    if fps < 1:
        raise ToolValidationError("fps must be >= 1")
    if duration_s <= 0:
        raise ToolValidationError("duration_s must be > 0")
    if fade_s < 0:
        raise ToolValidationError("fade_s must be >= 0")

    cmd = [
        "ffmpeg",
        "-y",
        "-f",
        "rawvideo",
        "-vcodec",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        f"{width}x{height}",
        "-r",
        str(fps),
        "-i",
        "pipe:0",
    ]

    vf_parts: list[str] = []
    effective_fade = min(fade_s, duration_s / 2.0)
    if effective_fade > 0:
        out_start = max(0.0, duration_s - effective_fade)
        vf_parts.append(f"fade=t=in:st=0:d={effective_fade:.3f}")
        vf_parts.append(f"fade=t=out:st={out_start:.3f}:d={effective_fade:.3f}")

    if vf_parts:
        cmd.extend(["-vf", ",".join(vf_parts)])

    cmd.extend(
        [
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "medium",
            "-movflags",
            "+faststart",
            output_path,
        ]
    )
    return cmd


def build_concat_ffmpeg_cmd(
    list_file_path: str,
    output_path: str,
    reencode: bool = False,
) -> list[str]:
    """Build ffmpeg concat demuxer command."""
    cmd = [
        "ffmpeg",
        "-y",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        list_file_path,
    ]
    if reencode:
        cmd.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-movflags", "+faststart"])
    else:
        cmd.extend(["-c", "copy"])
    cmd.append(output_path)
    return cmd


def build_probe_ffprobe_cmd(input_path: str) -> list[str]:
    """Build ffprobe JSON inspection command."""
    return [
        "ffprobe",
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        input_path,
    ]


def build_extract_frame_cmd(
    input_path: str,
    output_path: str,
    timestamp_s: float = 0.0,
) -> list[str]:
    """Build ffmpeg single-frame PNG extraction command."""
    if timestamp_s < 0:
        raise ToolValidationError("timestamp_s must be >= 0")
    return [
        "ffmpeg",
        "-y",
        "-ss",
        f"{timestamp_s:.3f}",
        "-i",
        input_path,
        "-frames:v",
        "1",
        output_path,
    ]


def parse_probe_output(raw_json: str) -> dict[str, Any]:
    """Parse ffprobe JSON output into normalized metadata."""
    data = json.loads(raw_json)
    fmt = data.get("format", {})
    streams = data.get("streams", [])
    video_stream = next((s for s in streams if s.get("codec_type") == "video"), {})

    fps = 0.0
    rate_str = video_stream.get("avg_frame_rate") or video_stream.get("r_frame_rate") or "0/1"
    if "/" in rate_str:
        num_s, den_s = rate_str.split("/", 1)
        try:
            num, den = float(num_s), float(den_s)
            if den != 0:
                fps = round(num / den, 3)
        except ValueError:
            fps = 0.0

    duration_raw = fmt.get("duration") or video_stream.get("duration") or 0
    size_raw = fmt.get("size") or 0

    return {
        "duration_s": round(float(duration_raw), 3),
        "width": int(video_stream.get("width", 0)),
        "height": int(video_stream.get("height", 0)),
        "codec": video_stream.get("codec_name", ""),
        "fps": fps,
        "size_bytes": int(size_raw),
    }


def format_concat_list(input_paths: list[str]) -> str:
    """Format safe ffmpeg concat demuxer file contents."""
    lines = []
    for p in input_paths:
        escaped = p.replace("'", "'\\''")
        lines.append(f"file '{escaped}'")
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# Slide rendering (Pillow + optional CairoSVG)
# ---------------------------------------------------------------------------

def _load_font(size: int, bold: bool = False) -> Any:
    from PIL import ImageFont

    candidates = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf" if bold else "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/Library/Fonts/Arial.ttf",
    ]
    for path in candidates:
        if os.path.exists(path):
            try:
                return ImageFont.truetype(path, size=size)
            except OSError:
                continue
    return ImageFont.load_default()


def _render_svg_to_image(svg_content: str, target_w: int, target_h: int) -> Any:
    from PIL import Image, ImageDraw

    try:
        import cairosvg  # type: ignore

        png_bytes = cairosvg.svg2png(
            bytestring=svg_content.encode("utf-8"),
            output_width=target_w,
            output_height=target_h,
        )
        return Image.open(io.BytesIO(png_bytes)).convert("RGBA")
    except Exception:
        # Fallback placeholder panel when cairosvg is unavailable or SVG fails
        img = Image.new("RGBA", (target_w, target_h), (30, 41, 59, 255))
        draw = ImageDraw.Draw(img)
        draw.rectangle([2, 2, target_w - 3, target_h - 3], outline=(56, 189, 248, 255), width=3)
        font = _load_font(28)
        draw.text((24, 24), "SVG Chart", fill=(226, 232, 240, 255), font=font)
        return img


def render_slide_image(
    title: str,
    subtitle: str | None = None,
    bullets: list[str] | None = None,
    svg_content: str | None = None,
    bg_color: str = DEFAULT_BG_COLOR,
    accent_color: str = DEFAULT_ACCENT_COLOR,
    width: int = DEFAULT_WIDTH,
    height: int = DEFAULT_HEIGHT,
) -> bytes:
    """Render a slide frame and return raw RGB24 bytes."""
    from PIL import Image, ImageDraw

    img = Image.new("RGB", (width, height), bg_color)
    draw = ImageDraw.Draw(img)

    # Top accent bar
    bar_h = max(8, height // 120)
    draw.rectangle([0, 0, width, bar_h], fill=accent_color)

    margin_x = int(width * 0.06)
    cursor_y = int(height * 0.10)
    text_max_w = int(width * (0.48 if svg_content else 0.88))

    title_font = _load_font(max(24, int(height * 0.055)), bold=True)
    sub_font = _load_font(max(18, int(height * 0.032)), bold=False)
    bullet_font = _load_font(max(16, int(height * 0.028)), bold=False)

    # Wrap title
    wrap_chars = max(18, int(text_max_w / (max(24, int(height * 0.055)) * 0.55)))
    for line in textwrap.wrap(title, width=wrap_chars):
        draw.text((margin_x, cursor_y), line, fill="#F8FAFC", font=title_font)
        cursor_y += int(height * 0.075)

    if subtitle:
        cursor_y += int(height * 0.01)
        sub_wrap = max(24, int(text_max_w / (max(18, int(height * 0.032)) * 0.52)))
        for line in textwrap.wrap(subtitle, width=sub_wrap):
            draw.text((margin_x, cursor_y), line, fill=accent_color, font=sub_font)
            cursor_y += int(height * 0.048)

    if bullets:
        cursor_y += int(height * 0.035)
        b_wrap = max(24, int((text_max_w - 40) / (max(16, int(height * 0.028)) * 0.52)))
        for item in bullets:
            wrapped = textwrap.wrap(item, width=b_wrap) or [""]
            for idx, line in enumerate(wrapped):
                prefix = "• " if idx == 0 else "  "
                draw.text((margin_x + 12, cursor_y), f"{prefix}{line}", fill="#E2E8F0", font=bullet_font)
                cursor_y += int(height * 0.044)
            cursor_y += int(height * 0.012)

    if svg_content:
        chart_w = int(width * 0.38)
        chart_h = int(height * 0.68)
        chart_x = int(width * 0.56)
        chart_y = int(height * 0.16)
        svg_img = _render_svg_to_image(svg_content, chart_w, chart_h)
        img.paste(svg_img, (chart_x, chart_y), svg_img)

    return img.tobytes()


# ---------------------------------------------------------------------------
# Tool execution
# ---------------------------------------------------------------------------

def _ensure_parent_dir(path_str: str) -> None:
    parent = Path(path_str).parent
    if str(parent):
        parent.mkdir(parents=True, exist_ok=True)


def _run_subprocess(cmd: list[str], stdin_bytes: bytes | None = None) -> subprocess.CompletedProcess[bytes]:
    try:
        proc = subprocess.run(
            cmd,
            input=stdin_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
            timeout=SUBPROCESS_TIMEOUT_S,
        )
    except FileNotFoundError as exc:
        raise ToolExecutionError(f"Required binary not found: {cmd[0]}") from exc
    except subprocess.TimeoutExpired as exc:
        raise ToolExecutionError(f"{cmd[0]} timed out after {SUBPROCESS_TIMEOUT_S}s") from exc
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise ToolExecutionError(f"{cmd[0]} failed (exit {proc.returncode}): {err}")
    return proc


def tool_render_slide_clip(args: dict[str, Any]) -> dict[str, Any]:
    output_path = args.get("output_path")
    title = args.get("title")
    if not isinstance(output_path, str) or not output_path.strip():
        raise ToolValidationError("output_path must be a non-empty string")
    if not isinstance(title, str) or not title.strip():
        raise ToolValidationError("title must be a non-empty string")

    duration_s = float(args.get("duration_s", DEFAULT_DURATION_S))
    fade_s = float(args.get("fade_s", DEFAULT_FADE_S))
    width = int(args.get("width", DEFAULT_WIDTH))
    height = int(args.get("height", DEFAULT_HEIGHT))
    fps = int(args.get("fps", DEFAULT_FPS))
    subtitle = args.get("subtitle")
    bullets = args.get("bullets")
    svg_content = args.get("svg_content")
    bg_color = str(args.get("bg_color", DEFAULT_BG_COLOR))
    accent_color = str(args.get("accent_color", DEFAULT_ACCENT_COLOR))

    if bullets is not None and (not isinstance(bullets, list) or not all(isinstance(b, str) for b in bullets)):
        raise ToolValidationError("bullets must be a list of strings")

    output_path = confine_path(output_path)
    check_render_bounds(width, height, fps, duration_s)
    cmd = build_render_ffmpeg_cmd(
        output_path=output_path,
        width=width,
        height=height,
        fps=fps,
        duration_s=duration_s,
        fade_s=fade_s,
    )
    _ensure_parent_dir(output_path)

    frame_bytes = render_slide_image(
        title=title,
        subtitle=subtitle,
        bullets=bullets,
        svg_content=svg_content,
        bg_color=bg_color,
        accent_color=accent_color,
        width=width,
        height=height,
    )
    total_frames = max(1, int(round(duration_s * fps)))

    # stdout/stderr go to a file, never an unread pipe: ffmpeg filling a 64 KB
    # pipe buffer while we block on stdin would deadlock both processes.
    with tempfile.TemporaryFile() as err_file:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=err_file,
        )
        assert proc.stdin is not None
        try:
            for _ in range(total_frames):
                proc.stdin.write(frame_bytes)
            proc.stdin.close()
        except BrokenPipeError:
            pass
        try:
            rc = proc.wait(timeout=SUBPROCESS_TIMEOUT_S)
        except subprocess.TimeoutExpired as exc:
            proc.kill()
            proc.wait()
            raise ToolExecutionError(f"ffmpeg timed out after {SUBPROCESS_TIMEOUT_S}s") from exc
        err_file.seek(0)
        stderr = err_file.read()[-8192:]
    if rc != 0:
        raise ToolExecutionError(f"ffmpeg failed (exit {rc}): {stderr.decode('utf-8', errors='replace').strip()}")

    return {
        "output_path": output_path,
        "duration_s": duration_s,
        "width": width,
        "height": height,
        "fps": fps,
        "frames": total_frames,
    }


def tool_concat_videos(args: dict[str, Any]) -> dict[str, Any]:
    input_paths = args.get("input_paths")
    output_path = args.get("output_path")
    reencode = bool(args.get("reencode", False))

    if not isinstance(input_paths, list) or not input_paths or not all(isinstance(p, str) and p for p in input_paths):
        raise ToolValidationError("input_paths must be a non-empty list of strings")
    if not isinstance(output_path, str) or not output_path.strip():
        raise ToolValidationError("output_path must be a non-empty string")
    input_paths = [confine_path(p) for p in input_paths]
    output_path = confine_path(output_path)
    for p in input_paths:
        if not os.path.exists(p):
            raise ToolValidationError(f"Input file does not exist: {p}")

    _ensure_parent_dir(output_path)
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False, encoding="utf-8") as tmp:
        tmp.write(format_concat_list(input_paths))
        list_path = tmp.name

    try:
        cmd = build_concat_ffmpeg_cmd(list_path, output_path, reencode=reencode)
        _run_subprocess(cmd)
    finally:
        try:
            os.unlink(list_path)
        except OSError:
            pass

    return {
        "output_path": output_path,
        "input_count": len(input_paths),
        "reencode": reencode,
    }


def tool_probe_video(args: dict[str, Any]) -> dict[str, Any]:
    input_path = args.get("input_path")
    if not isinstance(input_path, str) or not input_path.strip():
        raise ToolValidationError("input_path must be a non-empty string")
    input_path = confine_path(input_path)
    if not os.path.exists(input_path):
        raise ToolValidationError(f"Input file does not exist: {input_path}")

    cmd = build_probe_ffprobe_cmd(input_path)
    proc = _run_subprocess(cmd)
    return parse_probe_output(proc.stdout.decode("utf-8"))


def tool_extract_frame(args: dict[str, Any]) -> dict[str, Any]:
    input_path = args.get("input_path")
    output_path = args.get("output_path")
    timestamp_s = float(args.get("timestamp_s", 0.0))
    return_base64 = bool(args.get("return_base64", False))

    if not isinstance(input_path, str) or not input_path.strip():
        raise ToolValidationError("input_path must be a non-empty string")
    if not isinstance(output_path, str) or not output_path.strip():
        raise ToolValidationError("output_path must be a non-empty string")
    input_path = confine_path(input_path)
    output_path = confine_path(output_path)
    if not os.path.exists(input_path):
        raise ToolValidationError(f"Input file does not exist: {input_path}")

    _ensure_parent_dir(output_path)
    cmd = build_extract_frame_cmd(input_path, output_path, timestamp_s=timestamp_s)
    _run_subprocess(cmd)

    result: dict[str, Any] = {
        "output_path": output_path,
        "timestamp_s": timestamp_s,
    }
    if return_base64:
        with open(output_path, "rb") as f:
            result["base64_png"] = base64.b64encode(f.read()).decode("ascii")
    return result


TOOL_DISPATCH = {
    "render_slide_clip": tool_render_slide_clip,
    "concat_videos": tool_concat_videos,
    "probe_video": tool_probe_video,
    "extract_frame": tool_extract_frame,
}


# ---------------------------------------------------------------------------
# Pure JSON-RPC 2.0 dispatcher
# ---------------------------------------------------------------------------

def _jsonrpc_error(req_id: Any, code: int, message: str) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {"code": code, "message": message},
    }


def handle_jsonrpc_message(msg: Any) -> dict[str, Any] | None:
    """Process one JSON-RPC 2.0 request/notification. Returns None for notifications."""
    if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
        return _jsonrpc_error(None, -32600, "Invalid Request")

    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if not isinstance(method, str):
        return _jsonrpc_error(req_id, -32600, "Invalid Request: missing method")

    # Notifications have no id
    if method == "notifications/initialized" or req_id is None:
        return None

    if method == "initialize":
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            },
        }

    if method == "ping":
        return {"jsonrpc": "2.0", "id": req_id, "result": {}}

    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": TOOLS}}

    if method == "tools/call":
        if not isinstance(params, dict):
            return _jsonrpc_error(req_id, -32602, "Invalid params")
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if not isinstance(name, str) or name not in TOOL_DISPATCH:
            return _jsonrpc_error(req_id, -32602, f"Unknown tool: {name}")
        if not isinstance(arguments, dict):
            return _jsonrpc_error(req_id, -32602, "Tool arguments must be an object")

        try:
            output = TOOL_DISPATCH[name](arguments)
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps(output)}],
                    "isError": False,
                },
            }
        except (ToolValidationError, ToolExecutionError) as exc:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": str(exc)}],
                    "isError": True,
                },
            }

    return _jsonrpc_error(req_id, -32601, f"Method not found: {method}")


# ---------------------------------------------------------------------------
# HTTP server (Streamable HTTP + /health)
# ---------------------------------------------------------------------------

class McpHttpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return

    def _send_json(self, status: int, payload: Any, headers: dict[str, str] | None = None) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if headers:
            for k, v in headers.items():
                self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802
        if self.path.rstrip("/") == "/health":
            self._send_json(HTTPStatus.OK, {"status": "ok", "server": SERVER_NAME, "version": SERVER_VERSION})
            return
        self._send_json(HTTPStatus.NOT_FOUND, {"error": "Not found"})

    def do_POST(self) -> None:  # noqa: N802
        if self.path not in ("/mcp", "/"):
            self._send_json(HTTPStatus.NOT_FOUND, {"error": "Not found"})
            return

        token = os.environ.get("VIDEO_GEN_TOKEN")
        if token and self.headers.get("Authorization") != f"Bearer {token}":
            self._send_json(HTTPStatus.UNAUTHORIZED, {"error": "Unauthorized"})
            return

        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = -1
        if length < 0 or length > MAX_BODY_BYTES:
            self._send_json(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, _jsonrpc_error(None, -32600, "Bad Content-Length"))
            return
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._send_json(HTTPStatus.BAD_REQUEST, _jsonrpc_error(None, -32700, "Parse error"))
            return

        session_id = self.headers.get("Mcp-Session-Id") or str(uuid.uuid4())
        resp_headers = {"Mcp-Session-Id": session_id}

        resp = handle_jsonrpc_message(payload)
        if resp is None:
            self.send_response(HTTPStatus.ACCEPTED)
            self.send_header("Content-Length", "0")
            self.send_header("Mcp-Session-Id", session_id)
            self.end_headers()
            return

        self._send_json(HTTPStatus.OK, resp, headers=resp_headers)


def main() -> None:
    # Loopback by default; exposing it (HOST=0.0.0.0) should go with VIDEO_GEN_TOKEN.
    host = os.environ.get("HOST", "127.0.0.1")
    port = int(os.environ.get("PORT", "8080"))
    server = ThreadingHTTPServer((host, port), McpHttpHandler)
    print(f"{SERVER_NAME} listening on http://{host}:{port}/mcp", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
