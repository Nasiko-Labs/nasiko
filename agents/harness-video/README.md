# `harness_video` — Video Producer A2A Agent

Deployable Nasiko Rust harness A2A agent (`harness_video:0.1.0`) equipped with `ffmpeg`, `Pillow`, `CairoSVG`, and `video_kit.py` for producing 1080p animated slides, SVG chart overlays, and stitched MP4 videos.

## Build the static `nasiko-harness` binary

From the repo root (`oss/`):

```bash
cargo zigbuild --release --target x86_64-unknown-linux-musl -p nasiko-harness
cp target/x86_64-unknown-linux-musl/release/nasiko-harness agents/harness-video/nasiko-harness
```

## Build, Push & Deploy with Nasiko

```bash
cd agents/harness-video
nasiko push --tag harness_video:0.1.0 .
nasiko deploy --agent harness_video:0.1.0
```

## Using `video_kit.py`

`video_kit.py` is installed at `/usr/local/lib/video_kit.py` with `PYTHONPATH=/usr/local/lib`.

### Python API

```python
import video_kit

video_kit.render_slide(
    output_path="slide1.mp4",
    title="Q4 Revenue Growth",
    subtitle="Year-over-year performance",
    bullets=["ARR up 42% YoY", "Net retention 118%"],
    duration_s=5.0,
)
video_kit.concat_clips(["slide1.mp4", "slide2.mp4"], "final.mp4")
info = video_kit.probe("final.mp4")
video_kit.extract_frame("final.mp4", timestamp_s=2.5, out_png="qa.png")
```

### CLI

```bash
python3 -m video_kit render-slide --out slide1.mp4 --title "Hello" --bullet "Point 1" --bullet "Point 2"
python3 -m video_kit concat --out final.mp4 slide1.mp4 slide2.mp4
python3 -m video_kit probe final.mp4
python3 -m video_kit extract-frame final.mp4 --at 2.5 --out qa.png
```
