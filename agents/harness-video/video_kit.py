"""Reusable 1080p animated slide & video helper module + CLI for harness_video."""

from __future__ import annotations

import argparse
import io
import json
import os
import subprocess
import tempfile
from dataclasses import dataclass
from typing import Any, Dict, List, Optional, Sequence, Tuple


DEFAULT_WIDTH = 1920
DEFAULT_HEIGHT = 1080
DEFAULT_FPS = 30
DEFAULT_DURATION_S = 6.0
DEFAULT_BG_COLOR = (15, 23, 42)  # #0F172A
DEFAULT_FG_COLOR = (248, 250, 252)  # #F8FAFC
DEFAULT_ACCENT_COLOR = (56, 189, 248)  # #38BDF8
DEFAULT_MUTED_COLOR = (148, 163, 184)  # #94A3B8


@dataclass(frozen=True)
class SlideLayout:
    width: int
    height: int
    margin_x: int
    title_y: int
    subtitle_y: int
    bullets_x: int
    bullets_y: int
    bullet_line_height: int
    bullets_max_width: int
    chart_box: Optional[Tuple[int, int, int, int]]
    footer_y: int
    progress_bar_height: int


def compute_slide_layout(
    width: int = DEFAULT_WIDTH,
    height: int = DEFAULT_HEIGHT,
    has_chart: bool = False,
    num_bullets: int = 0,
) -> SlideLayout:
    """Pure layout calculation for a 16:9 slide."""
    margin_x = int(width * 0.065)
    title_y = int(height * 0.09)
    subtitle_y = int(height * 0.19)
    bullets_y = int(height * 0.30)
    footer_y = int(height * 0.92)
    progress_bar_height = max(4, int(height * 0.006))

    available_h = max(120, footer_y - bullets_y - int(height * 0.05))
    bullet_line_height = min(96, max(48, available_h // max(1, num_bullets or 1)))

    if has_chart:
        bullets_max_width = int(width * 0.44)
        chart_x = margin_x + bullets_max_width + int(width * 0.04)
        chart_w = width - chart_x - margin_x
        chart_h = int(height * 0.54)
        chart_y = bullets_y
        chart_box: Optional[Tuple[int, int, int, int]] = (chart_x, chart_y, chart_w, chart_h)
    else:
        bullets_max_width = width - 2 * margin_x
        chart_box = None

    return SlideLayout(
        width=width,
        height=height,
        margin_x=margin_x,
        title_y=title_y,
        subtitle_y=subtitle_y,
        bullets_x=margin_x,
        bullets_y=bullets_y,
        bullet_line_height=bullet_line_height,
        bullets_max_width=bullets_max_width,
        chart_box=chart_box,
        footer_y=footer_y,
        progress_bar_height=progress_bar_height,
    )


def compute_bullet_alphas(
    frame_idx: int,
    total_frames: int,
    num_bullets: int,
    fade_in_frames: int = 15,
) -> List[float]:
    """Pure animation curve: staggered alpha [0.0, 1.0] for each bullet."""
    if num_bullets <= 0:
        return []
    reveal_window = max(1, int(total_frames * 0.65))
    step = max(1, reveal_window // num_bullets)
    alphas: List[float] = []
    for i in range(num_bullets):
        start = fade_in_frames // 2 + i * step
        if frame_idx < start:
            alphas.append(0.0)
        elif frame_idx >= start + fade_in_frames:
            alphas.append(1.0)
        else:
            alphas.append((frame_idx - start) / float(max(1, fade_in_frames)))
    return alphas


def build_render_ffmpeg_cmd(
    output_path: str,
    width: int = DEFAULT_WIDTH,
    height: int = DEFAULT_HEIGHT,
    fps: int = DEFAULT_FPS,
    crf: int = 23,
    preset: str = "ultrafast",
) -> List[str]:
    """Pure command builder for piping raw RGB24 frames to ffmpeg H.264."""
    return [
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
        "-",
        "-an",
        "-c:v",
        "libx264",
        "-threads",
        "2",
        "-x264-params",
        "rc-lookahead=10:sync-lookahead=0",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        str(crf),
        "-preset",
        preset,
        "-movflags",
        "+faststart",
        output_path,
    ]


def build_concat_ffmpeg_cmd(concat_list_path: str, output_path: str) -> List[str]:
    """Pure command builder for ffmpeg concat demuxer."""
    return [
        "ffmpeg",
        "-y",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        concat_list_path,
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        output_path,
    ]


def build_extract_frame_cmd(path: str, timestamp_s: float, out_png: str) -> List[str]:
    """Pure command builder for extracting a single PNG frame."""
    return [
        "ffmpeg",
        "-y",
        "-ss",
        f"{max(0.0, timestamp_s):.3f}",
        "-i",
        path,
        "-frames:v",
        "1",
        out_png,
    ]


def build_probe_cmd(path: str) -> List[str]:
    """Pure command builder for ffprobe JSON output."""
    return [
        "ffprobe",
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        path,
    ]


def parse_probe_output(raw_json: str, size_bytes: Optional[int] = None) -> Dict[str, Any]:
    """Pure parser for ffprobe JSON output."""
    data = json.loads(raw_json)
    streams = data.get("streams", [])
    video_stream = next((s for s in streams if s.get("codec_type") == "video"), {})
    fmt = data.get("format", {})

    fps_raw = video_stream.get("r_frame_rate", "0/1")
    fps = 0.0
    if isinstance(fps_raw, str) and "/" in fps_raw:
        num, den = fps_raw.split("/", 1)
        if float(den) != 0:
            fps = round(float(num) / float(den), 3)
    elif fps_raw:
        fps = float(fps_raw)

    duration = float(fmt.get("duration") or video_stream.get("duration") or 0.0)
    return {
        "duration": round(duration, 3),
        "width": int(video_stream.get("width") or 0),
        "height": int(video_stream.get("height") or 0),
        "codec": video_stream.get("codec_name") or "",
        "fps": fps,
        "size_bytes": int(size_bytes if size_bytes is not None else (fmt.get("size") or 0)),
    }


def _load_font(size: int, bold: bool = False):
    from PIL import ImageFont

    candidates = (
        [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ]
        if bold
        else [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ]
    )
    for path in candidates:
        if os.path.exists(path):
            try:
                return ImageFont.truetype(path, size=size)
            except OSError:
                pass
    return ImageFont.load_default()


def _blend_color(
    fg: Tuple[int, int, int],
    bg: Tuple[int, int, int],
    alpha: float,
) -> Tuple[int, int, int]:
    a = max(0.0, min(1.0, alpha))
    return (
        int(bg[0] + (fg[0] - bg[0]) * a),
        int(bg[1] + (fg[1] - bg[1]) * a),
        int(bg[2] + (fg[2] - bg[2]) * a),
    )


def _rasterize_svg(svg_content: str, target_w: int, target_h: int):
    import cairosvg
    from PIL import Image

    png_bytes = cairosvg.svg2png(
        bytestring=svg_content.encode("utf-8"),
        output_width=target_w,
        output_height=target_h,
    )
    return Image.open(io.BytesIO(png_bytes)).convert("RGBA")


def render_slide(
    output_path: str,
    title: str,
    subtitle: str = "",
    bullets: Optional[Sequence[str]] = None,
    svg_chart: Optional[str] = None,
    footer: str = "",
    duration_s: float = DEFAULT_DURATION_S,
    fps: int = DEFAULT_FPS,
    width: int = DEFAULT_WIDTH,
    height: int = DEFAULT_HEIGHT,
    bg_color: Tuple[int, int, int] = DEFAULT_BG_COLOR,
    fg_color: Tuple[int, int, int] = DEFAULT_FG_COLOR,
    accent_color: Tuple[int, int, int] = DEFAULT_ACCENT_COLOR,
) -> str:
    """Render an animated 1080p MP4 slide and pipe raw frames directly to ffmpeg."""
    from PIL import Image, ImageDraw

    bullet_list = list(bullets or [])
    layout = compute_slide_layout(
        width=width,
        height=height,
        has_chart=bool(svg_chart and layout_has_space(width, height)),
        num_bullets=len(bullet_list),
    )
    total_frames = max(1, int(round(duration_s * fps)))
    fade_frames = max(1, min(total_frames // 3, int(0.5 * fps)))

    title_font = _load_font(64, bold=True)
    subtitle_font = _load_font(34, bold=False)
    bullet_font = _load_font(32, bold=False)
    footer_font = _load_font(22, bold=False)

    chart_img = None
    if svg_chart and layout.chart_box is not None:
        _, _, cw, ch = layout.chart_box
        chart_img = _rasterize_svg(svg_chart, cw, ch)

    cmd = build_render_ffmpeg_cmd(output_path, width=width, height=height, fps=fps)
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdin is not None

    try:
        for frame_idx in range(total_frames):
            img = Image.new("RGB", (width, height), bg_color)
            draw = ImageDraw.Draw(img)

            global_alpha = min(1.0, (frame_idx + 1) / float(fade_frames))
            title_col = _blend_color(fg_color, bg_color, global_alpha)
            sub_col = _blend_color(accent_color, bg_color, global_alpha)
            muted_col = _blend_color(DEFAULT_MUTED_COLOR, bg_color, global_alpha)

            draw.text((layout.margin_x, layout.title_y), title, font=title_font, fill=title_col)
            if subtitle:
                draw.text((layout.margin_x, layout.subtitle_y), subtitle, font=subtitle_font, fill=sub_col)

            alphas = compute_bullet_alphas(frame_idx, total_frames, len(bullet_list), fade_in_frames=fade_frames)
            for idx, (text, alpha) in enumerate(zip(bullet_list, alphas)):
                if alpha <= 0.01:
                    continue
                y = layout.bullets_y + idx * layout.bullet_line_height
                b_col = _blend_color(fg_color, bg_color, alpha)
                dot_col = _blend_color(accent_color, bg_color, alpha)
                draw.ellipse((layout.bullets_x, y + 12, layout.bullets_x + 12, y + 24), fill=dot_col)
                draw.text((layout.bullets_x + 28, y), text, font=bullet_font, fill=b_col)

            if chart_img is not None and layout.chart_box is not None and global_alpha > 0.05:
                cx, cy, _, _ = layout.chart_box
                img.paste(chart_img, (cx, cy), chart_img)

            if footer:
                draw.text((layout.margin_x, layout.footer_y), footer, font=footer_font, fill=muted_col)

            progress = (frame_idx + 1) / float(total_frames)
            bar_w = int(width * progress)
            draw.rectangle(
                (0, height - layout.progress_bar_height, bar_w, height),
                fill=accent_color,
            )

            proc.stdin.write(img.tobytes())
    finally:
        proc.stdin.close()
        stderr = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
        rc = proc.wait()
        if rc != 0:
            raise RuntimeError(f"ffmpeg render failed (exit {rc}): {stderr}")

    return output_path


def layout_has_space(width: int, height: int) -> bool:
    return width >= 640 and height >= 360


def concat_clips(input_paths: Sequence[str], output_path: str) -> str:
    """Concatenate MP4 clips using ffmpeg concat demuxer."""
    if not input_paths:
        raise ValueError("input_paths must not be empty")
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as tf:
        for p in input_paths:
            abs_p = os.path.abspath(p).replace("'", "'\\''")
            tf.write(f"file '{abs_p}'\n")
        list_path = tf.name
    try:
        cmd = build_concat_ffmpeg_cmd(list_path, output_path)
        res = subprocess.run(cmd, capture_output=True, text=True)
        if res.returncode != 0:
            raise RuntimeError(f"ffmpeg concat failed (exit {res.returncode}): {res.stderr}")
    finally:
        if os.path.exists(list_path):
            os.remove(list_path)
    return output_path


def probe(path: str) -> Dict[str, Any]:
    """Probe video metadata using ffprobe."""
    cmd = build_probe_cmd(path)
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"ffprobe failed (exit {res.returncode}): {res.stderr}")
    size_bytes = os.path.getsize(path) if os.path.exists(path) else 0
    return parse_probe_output(res.stdout, size_bytes=size_bytes)


def extract_frame(path: str, timestamp_s: float, out_png: str) -> str:
    """Extract a single PNG frame at timestamp_s for visual QA."""
    cmd = build_extract_frame_cmd(path, timestamp_s, out_png)
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"ffmpeg extract_frame failed (exit {res.returncode}): {res.stderr}")
    return out_png


def build_cli_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="video_kit", description="1080p animated slide & video toolkit")
    sub = parser.add_subparsers(dest="command", required=True)

    p_render = sub.add_parser("render-slide", help="Render an animated slide MP4")
    p_render.add_argument("--out", required=True, help="Output MP4 path")
    p_render.add_argument("--title", required=True, help="Slide title")
    p_render.add_argument("--subtitle", default="", help="Slide subtitle")
    p_render.add_argument("--bullet", action="append", default=[], help="Bullet item (repeatable)")
    p_render.add_argument("--svg-file", default=None, help="Optional SVG chart file path")
    p_render.add_argument("--footer", default="", help="Footer text")
    p_render.add_argument("--duration", type=float, default=DEFAULT_DURATION_S, help="Duration in seconds")
    p_render.add_argument("--fps", type=int, default=DEFAULT_FPS, help="Frames per second")

    p_concat = sub.add_parser("concat", help="Concatenate MP4 clips")
    p_concat.add_argument("--out", required=True, help="Output MP4 path")
    p_concat.add_argument("inputs", nargs="+", help="Input MP4 paths")

    p_probe = sub.add_parser("probe", help="Probe video metadata as JSON")
    p_probe.add_argument("path", help="Video file path")

    p_frame = sub.add_parser("extract-frame", help="Extract a PNG frame for QA")
    p_frame.add_argument("path", help="Video file path")
    p_frame.add_argument("--at", type=float, default=1.0, help="Timestamp in seconds")
    p_frame.add_argument("--out", required=True, help="Output PNG path")

    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_cli_parser()
    args = parser.parse_args(argv)

    if args.command == "render-slide":
        svg_content = None
        if args.svg_file:
            with open(args.svg_file, "r", encoding="utf-8") as f:
                svg_content = f.read()
        render_slide(
            output_path=args.out,
            title=args.title,
            subtitle=args.subtitle,
            bullets=args.bullet,
            svg_chart=svg_content,
            footer=args.footer,
            duration_s=args.duration,
            fps=args.fps,
        )
        print(args.out)
        return 0

    if args.command == "concat":
        concat_clips(args.inputs, args.out)
        print(args.out)
        return 0

    if args.command == "probe":
        print(json.dumps(probe(args.path), indent=2))
        return 0

    if args.command == "extract-frame":
        extract_frame(args.path, args.at, args.out)
        print(args.out)
        return 0

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
