import importlib.util
import json
import os
import shutil
import tempfile
import unittest
from pathlib import Path

SERVER_PATH = Path(__file__).resolve().parent.parent / "server.py"
spec = importlib.util.spec_from_file_location("video_gen_server", SERVER_PATH)
assert spec and spec.loader
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)


def _has_pil() -> bool:
    try:
        import PIL  # noqa: F401
        return True
    except ImportError:
        return False


def _has_ffmpeg() -> bool:
    return shutil.which("ffmpeg") is not None and shutil.which("ffprobe") is not None


class TestJsonRpcDispatch(unittest.TestCase):
    def test_initialize(self) -> None:
        resp = server.handle_jsonrpc_message({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26"},
        })
        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertEqual(resp["id"], 1)
        self.assertEqual(resp["result"]["serverInfo"]["name"], "video-gen-mcp")
        self.assertIn("tools", resp["result"]["capabilities"])

    def test_notifications_initialized_returns_none(self) -> None:
        resp = server.handle_jsonrpc_message({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        })
        self.assertIsNone(resp)

    def test_ping(self) -> None:
        resp = server.handle_jsonrpc_message({"jsonrpc": "2.0", "id": 2, "method": "ping"})
        self.assertEqual(resp, {"jsonrpc": "2.0", "id": 2, "result": {}})

    def test_tools_list(self) -> None:
        resp = server.handle_jsonrpc_message({"jsonrpc": "2.0", "id": 3, "method": "tools/list"})
        assert resp is not None
        names = [t["name"] for t in resp["result"]["tools"]]
        self.assertEqual(names, ["render_slide_clip", "concat_videos", "probe_video", "extract_frame"])

    def test_unknown_tool_returns_invalid_params(self) -> None:
        resp = server.handle_jsonrpc_message({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "nonexistent", "arguments": {}},
        })
        assert resp is not None
        self.assertIn("error", resp)
        self.assertEqual(resp["error"]["code"], -32602)

    def test_validation_error_sets_is_error_true(self) -> None:
        resp = server.handle_jsonrpc_message({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "render_slide_clip", "arguments": {"output_path": "", "title": "Hi"}},
        })
        assert resp is not None
        self.assertTrue(resp["result"]["isError"])


class TestCommandBuilders(unittest.TestCase):
    def test_build_render_ffmpeg_cmd(self) -> None:
        cmd = server.build_render_ffmpeg_cmd(
            output_path="/tmp/out.mp4",
            width=1280,
            height=720,
            fps=30,
            duration_s=4.0,
            fade_s=0.5,
        )
        self.assertEqual(cmd[0], "ffmpeg")
        self.assertIn("1280x720", cmd)
        self.assertIn("yuv420p", cmd)
        self.assertIn("fade=t=in:st=0:d=0.500,fade=t=out:st=3.500:d=0.500", cmd)
        self.assertEqual(cmd[-1], "/tmp/out.mp4")

    def test_build_render_ffmpeg_cmd_validation(self) -> None:
        with self.assertRaises(server.ToolValidationError):
            server.build_render_ffmpeg_cmd("/tmp/out.mp4", width=32)

    def test_build_concat_ffmpeg_cmd(self) -> None:
        cmd = server.build_concat_ffmpeg_cmd("/tmp/list.txt", "/tmp/merged.mp4", reencode=False)
        self.assertIn("concat", cmd)
        self.assertIn("copy", cmd)

    def test_parse_probe_output(self) -> None:
        sample = json.dumps({
            "format": {"duration": "5.000000", "size": "12345"},
            "streams": [{"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080, "avg_frame_rate": "24/1"}],
        })
        parsed = server.parse_probe_output(sample)
        self.assertEqual(parsed["duration_s"], 5.0)
        self.assertEqual(parsed["width"], 1920)
        self.assertEqual(parsed["height"], 1080)
        self.assertEqual(parsed["codec"], "h264")
        self.assertEqual(parsed["fps"], 24.0)
        self.assertEqual(parsed["size_bytes"], 12345)


class TestEndToEnd(unittest.TestCase):
    @unittest.skipUnless(_has_ffmpeg() and _has_pil(), "ffmpeg/ffprobe and Pillow required")
    def test_render_probe_extract_e2e(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            clip_path = os.path.join(tmpdir, "slide.mp4")
            frame_path = os.path.join(tmpdir, "frame.png")

            render_resp = server.handle_jsonrpc_message({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "render_slide_clip",
                    "arguments": {
                        "output_path": clip_path,
                        "title": "Test Slide",
                        "subtitle": "Subtitle",
                        "bullets": ["Point A", "Point B"],
                        "duration_s": 1.0,
                        "width": 320,
                        "height": 240,
                        "fps": 12,
                        "fade_s": 0.1,
                    },
                },
            })
            assert render_resp is not None
            self.assertFalse(render_resp["result"]["isError"])
            self.assertTrue(os.path.exists(clip_path))

            probe_resp = server.handle_jsonrpc_message({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {"name": "probe_video", "arguments": {"input_path": clip_path}},
            })
            assert probe_resp is not None
            probe_data = json.loads(probe_resp["result"]["content"][0]["text"])
            self.assertEqual(probe_data["width"], 320)
            self.assertEqual(probe_data["height"], 240)
            self.assertEqual(probe_data["codec"], "h264")

            extract_resp = server.handle_jsonrpc_message({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "extract_frame",
                    "arguments": {
                        "input_path": clip_path,
                        "output_path": frame_path,
                        "timestamp_s": 0.5,
                        "return_base64": True,
                    },
                },
            })
            assert extract_resp is not None
            extract_data = json.loads(extract_resp["result"]["content"][0]["text"])
            self.assertTrue(os.path.exists(frame_path))
            self.assertTrue(len(extract_data["base64_png"]) > 0)


if __name__ == "__main__":
    unittest.main()
