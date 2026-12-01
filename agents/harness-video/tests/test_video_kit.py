import json
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(__file__), "..")))
import video_kit


class TestVideoKitPure(unittest.TestCase):
    def test_compute_slide_layout_no_chart(self):
        layout = video_kit.compute_slide_layout(1920, 1080, has_chart=False, num_bullets=3)
        self.assertEqual(layout.width, 1920)
        self.assertEqual(layout.height, 1080)
        self.assertIsNone(layout.chart_box)
        self.assertGreater(layout.bullets_max_width, 1500)

    def test_compute_slide_layout_with_chart(self):
        layout = video_kit.compute_slide_layout(1920, 1080, has_chart=True, num_bullets=4)
        self.assertIsNotNone(layout.chart_box)
        cx, cy, cw, ch = layout.chart_box
        self.assertGreater(cx, layout.bullets_x + layout.bullets_max_width)
        self.assertGreater(cw, 400)
        self.assertGreater(ch, 300)

    def test_compute_bullet_alphas_staggered(self):
        alphas_start = video_kit.compute_bullet_alphas(0, 180, 3, fade_in_frames=15)
        self.assertEqual(alphas_start, [0.0, 0.0, 0.0])

        alphas_end = video_kit.compute_bullet_alphas(179, 180, 3, fade_in_frames=15)
        self.assertEqual(alphas_end, [1.0, 1.0, 1.0])

    def test_build_render_ffmpeg_cmd(self):
        cmd = video_kit.build_render_ffmpeg_cmd("out.mp4", width=1280, height=720, fps=24)
        self.assertEqual(cmd[0], "ffmpeg")
        self.assertIn("1280x720", cmd)
        self.assertIn("24", cmd)
        self.assertIn("yuv420p", cmd)
        self.assertEqual(cmd[-1], "out.mp4")

    def test_build_concat_and_extract_cmds(self):
        c_cmd = video_kit.build_concat_ffmpeg_cmd("list.txt", "final.mp4")
        self.assertIn("concat", c_cmd)
        self.assertEqual(c_cmd[-1], "final.mp4")

        e_cmd = video_kit.build_extract_frame_cmd("final.mp4", 2.5, "qa.png")
        self.assertIn("2.500", e_cmd)
        self.assertEqual(e_cmd[-1], "qa.png")

    def test_parse_probe_output(self):
        sample = json.dumps(
            {
                "streams": [
                    {
                        "codec_type": "video",
                        "codec_name": "h264",
                        "width": 1920,
                        "height": 1080,
                        "r_frame_rate": "30/1",
                    }
                ],
                "format": {"duration": "5.000", "size": "123456"},
            }
        )
        parsed = video_kit.parse_probe_output(sample)
        self.assertEqual(parsed["width"], 1920)
        self.assertEqual(parsed["height"], 1080)
        self.assertEqual(parsed["codec"], "h264")
        self.assertEqual(parsed["fps"], 30.0)
        self.assertEqual(parsed["duration"], 5.0)
        self.assertEqual(parsed["size_bytes"], 123456)

    def test_cli_parser(self):
        parser = video_kit.build_cli_parser()
        args = parser.parse_args(
            [
                "render-slide",
                "--out",
                "s.mp4",
                "--title",
                "Title",
                "--bullet",
                "A",
                "--bullet",
                "B",
                "--duration",
                "3.5",
            ]
        )
        self.assertEqual(args.command, "render-slide")
        self.assertEqual(args.out, "s.mp4")
        self.assertEqual(args.bullet, ["A", "B"])
        self.assertEqual(args.duration, 3.5)


class TestVideoKitE2E(unittest.TestCase):
    @unittest.skipUnless(
        shutil.which("ffmpeg") and shutil.which("ffprobe"),
        "ffmpeg/ffprobe not installed locally",
    )
    def test_render_and_probe_if_pil_available(self):
        try:
            import PIL  # noqa: F401
        except ImportError:
            self.skipTest("Pillow not installed locally")

        with tempfile.TemporaryDirectory() as tmp:
            out_mp4 = os.path.join(tmp, "test.mp4")
            video_kit.render_slide(
                output_path=out_mp4,
                title="Test Slide",
                subtitle="Unit test",
                bullets=["One", "Two"],
                duration_s=1.0,
                fps=10,
                width=640,
                height=360,
            )
            info = video_kit.probe(out_mp4)
            self.assertEqual(info["width"], 640)
            self.assertEqual(info["height"], 360)
            self.assertEqual(info["codec"], "h264")
            self.assertGreater(info["size_bytes"], 0)


if __name__ == "__main__":
    unittest.main()
