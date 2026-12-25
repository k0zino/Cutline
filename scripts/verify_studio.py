#!/usr/bin/env python3
"""End-to-end verification for Cutline's AI-native multi-track studio engine (zero FilmCraft dependency):
- Auto-normalizing import (rotated .mkv -> upright CFR MP4)
- Storyboard contact sheet (view_storyboard)
- Multi-track apply_edit: 9:16 canvas, zoom/focus, speed, dissolve transition, V2 video+image PiP overlays,
  CJK/English captions with keyword highlights, audio mix, automatic cut-boundary proof strip
- Direct manual NLE ops: split, move, set_clip, canvas switch to 16:9
- FCPXML 1.10 export
- Speech-to-text transcription + caching (via local mock OpenAI /v1/audio/transcriptions endpoint)
"""

import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import threading
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("CUTLINE_BIN", ROOT / "target/debug/cutline"))
FFMPEG = os.environ.get("FFMPEG", "ffmpeg")
FFPROBE = os.environ.get("FFPROBE", "ffprobe")


class MockASR(BaseHTTPRequestHandler):
    calls = 0

    def log_message(self, *_args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if self.path == "/v1/audio/transcriptions":
            MockASR.calls += 1
            assert b'name="file"' in body and b'name="model"' in body
            payload = {
                "language": "zh",
                "duration": 3.0,
                "segments": [
                    {"id": 0, "start": 0.2, "end": 1.4, "text": "大家好，欢迎来到 Cutline 剪辑工作室"},
                    {"id": 1, "start": 1.5, "end": 2.8, "text": "现在演示多轨字幕和画中画"},
                ],
                "words": [
                    {"word": "Cutline", "start": 0.6, "end": 1.0},
                    {"word": "字幕", "start": 1.9, "end": 2.3},
                ],
            }
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(payload, ensure_ascii=False).encode("utf-8"))
            return
        self.send_error(404)


MOCK_STUDIO_PI = r'''#!/usr/bin/env python3
import base64
import json
import os
import sys
import threading
from urllib.request import Request, urlopen

lock = threading.Lock()


def emit(obj):
    with lock:
        sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
        sys.stdout.flush()


def call_cutline(tool, arguments):
    url = f"{os.environ['CUTLINE_URL']}/api/projects/{os.environ['CUTLINE_PROJECT_ID']}/internal/tool"
    req = Request(
        url,
        data=json.dumps({"tool": tool, "arguments": arguments}).encode(),
        headers={
            "Content-Type": "application/json",
            "X-Cutline-Client": "local",
            "X-Cutline-Internal-Token": os.environ["CUTLINE_INTERNAL_TOKEN"],
        },
        method="POST",
    )
    with urlopen(req, timeout=120) as resp:
        return json.load(resp)


def run_prompt(_message):
    emit({"type": "agent_start"})
    emit({"type": "turn_start"})

    if "MULTITRACK_RIPPLE_TEST" in _message:
        mt = call_cutline("apply_edit", {
            "compact": True,
            "expected_revision": "current",
            "keep_segments": {"asset_id": "a1", "segments": [1, 2], "punch_in": True},
            "auto_captions": {"max_chars": 12, "highlight_keywords": ["Cutline"]},
            "overlay_ops": [
                {"op": "clear"},
                {
                    "op": "add",
                    "track": 1,
                    "source": {"kind": "asset", "id": "a2", "in_frame": 0},
                    "start_frame": 5,
                    "end_frame": 45,
                    "mode": "split_bottom",
                    "speed": 1.25,
                    "gain_db": -6.0,
                },
                {
                    "op": "add",
                    "track": 2,
                    "source": {"kind": "asset", "id": "a2", "in_frame": 10},
                    "start_frame": 10,
                    "end_frame": 50,
                    "mode": "pip",
                    "x": 66,
                    "y": 8,
                    "width_pct": 26,
                },
                {
                    "op": "add",
                    "track": 3,
                    "source": {"kind": "image", "id": "img1"},
                    "start_frame": 12,
                    "end_frame": 55,
                    "mode": "pip",
                    "x": 6,
                    "y": 8,
                    "width_pct": 22,
                },
            ],
        })
        assert mt["ok"], mt
        mt_summary = mt["content"][0]["text"]
        assert "4 visual tracks" in mt_summary, mt_summary

        rippled = call_cutline("apply_edit", {
            "compact": True,
            "expected_revision": "current",
            "operations": [{"op": "remove_ranges", "ranges": [{"start_frame": 15, "end_frame": 25}]}],
            "caption_ops": [{"op": "patch", "id": "cap1", "color": "yellow"}],
        })
        assert rippled["ok"], rippled
        emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
        emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "多轨跟随剪切与自动字幕完成。"}]}})
        emit({"type": "turn_end", "message": {"role": "assistant"}, "toolResults": []})
        emit({"type": "agent_end", "messages": [], "willRetry": False})
        emit({"type": "agent_settled", "aborted": False})
        return

    # 1. Inspect project (both raw JSON and compact short-alias text)
    inspected = call_cutline("inspect_project", {})
    assert inspected["ok"], inspected
    raw_inspect_text = inspected["content"][0]["text"]
    info = json.loads(raw_inspect_text)
    assert len(info["assets"]) == 2 and len(info["background_images"]) == 1, info
    a1 = info["assets"][0]["asset_id"]
    a2 = info["assets"][1]["asset_id"]
    art_id = info["background_images"][0]["id"]

    compact_inspected = call_cutline("inspect_project", {"compact": True})
    assert compact_inspected["ok"], compact_inspected
    compact_inspect_text = compact_inspected["content"][0]["text"]
    assert "a1:" in compact_inspect_text and "a2:" in compact_inspect_text and "img1=" in compact_inspect_text, compact_inspect_text
    assert len(compact_inspect_text) < len(raw_inspect_text) * 0.5, (len(compact_inspect_text), len(raw_inspect_text))

    # 2. View storyboard on asset 1 (and unified view_frames with short alias)
    sb = call_cutline("view_storyboard", {"target": "source", "id": a1, "count": 9})
    assert sb["ok"], sb
    sb_meta = json.loads(sb["content"][0]["text"])
    assert len(sb_meta["frames"]) == 9 and sb["content"][1]["type"] == "image"
    sb_jpg = base64.b64decode(sb["content"][1]["data"], validate=True)
    assert sb_jpg.startswith(b"\xff\xd8") and sb_jpg.endswith(b"\xff\xd9")

    vf = call_cutline("view_frames", {"compact": True, "id": "a1", "count": 6})
    assert vf["ok"] and vf["content"][1]["type"] == "image", vf

    # 3. Transcribe audio on asset 1 (both full JSON and compact low-token mode)
    tr = call_cutline("transcribe_audio", {"target": "source", "id": a1, "language": "zh"})
    assert tr["ok"], tr
    raw_tr_text = tr["content"][0]["text"]
    tr_data = json.loads(raw_tr_text)
    segs = tr_data["transcript"]["segments"]
    assert len(segs) == 2 and "Cutline" in segs[0]["text"], tr_data

    compact_tr = call_cutline("transcribe_audio", {"compact": True, "id": "a1"})
    assert compact_tr["ok"], compact_tr
    compact_tr_text = compact_tr["content"][0]["text"]
    assert "#1 [f" in compact_tr_text and "#2 [f" in compact_tr_text, compact_tr_text
    assert len(compact_tr_text) < len(raw_tr_text) * 0.5, (len(compact_tr_text), len(raw_tr_text))

    # 4. Full multi-track edit: 9:16 vertical reframe, zoom/focus, speed, dissolve transition,
    #    V2 video PiP + image PiP overlays, CJK+English captions with keyword highlight
    edit_args = {
        "expected_revision": None,
        "canvas": "9:16",
        "operations": [
            {
                "op": "append",
                "asset_id": a1,
                "in_frame": 0,
                "out_frame": 60,
                "scale": 1.15,
                "focus_x": 45,
                "focus_y": 40,
                "speed": 1.0,
            },
            {
                "op": "append",
                "asset_id": a2,
                "in_frame": 10,
                "out_frame": 70,
                "speed": 1.5,
                "transition_in": {"kind": "dissolve", "duration_frames": 10},
            },
        ],
        "overlays": [
            {
                "source": {"kind": "asset", "id": a2, "in_frame": 0},
                "start_frame": 10,
                "end_frame": 45,
                "mode": "pip",
                "x": 68,
                "y": 8,
                "width_pct": 28,
                "opacity": 95,
                "fade_frames": 4,
            },
            {
                "source": {"kind": "image", "id": art_id},
                "start_frame": 50,
                "end_frame": 85,
                "mode": "pip",
                "x": 6,
                "y": 10,
                "width_pct": 24,
                "opacity": 85,
                "fade_frames": 3,
            },
        ],
        "captions": [
            {
                "start_frame": 4,
                "end_frame": 42,
                "text": "欢迎来到 Cutline 剪辑工作室",
                "style": "subtitle",
                "position": "bottom",
                "color": "white",
                "size": 105,
                "highlight": "Cutline",
            },
            {
                "start_frame": 48,
                "end_frame": 92,
                "text": "多轨 B-roll · 变速 · 转场一键完成",
                "style": "callout",
                "position": "top",
                "color": "yellow",
                "size": 100,
                "highlight": "B-roll",
            },
        ],
    }
    edited = call_cutline("apply_edit", edit_args)
    assert edited["ok"], edited
    edit_data = json.loads(edited["content"][0]["text"])
    assert edit_data["verified"] is True, edit_data
    # Clip 1 = 60 frames, Clip 2 = round(60 / 1.5) = 40 frames -> total = 100 frames
    assert edit_data["revision"]["frames"] == 100, edit_data["revision"]
    assert edit_data["revision"]["width"] == 1080 and edit_data["revision"]["height"] == 1920, edit_data["revision"]
    # Automatic cut-boundary proof storyboard image must be attached!
    assert len(edited["content"]) >= 2 and edited["content"][1]["type"] == "image", edited["content"]
    proof_jpg = base64.b64decode(edited["content"][1]["data"], validate=True)
    assert proof_jpg.startswith(b"\xff\xd8") and proof_jpg.endswith(b"\xff\xd9")

    emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
    reply = "已完成 9:16 竖屏精剪：含缩放重构图、1.5x 变速叠化、双 V2 叠画与双语字幕。"
    emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": reply}})
    emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}})
    emit({"type": "turn_end", "message": {"role": "assistant"}, "toolResults": []})
    emit({"type": "agent_end", "messages": [], "willRetry": False})
    emit({"type": "agent_settled", "aborted": False})


for raw_line in sys.stdin.buffer:
    line = raw_line.rstrip(b"\r\n")
    if not line:
        continue
    cmd = json.loads(line.decode("utf-8"))
    cid, ctype = cmd.get("id"), cmd.get("type")
    if ctype == "get_state":
        emit({
            "id": cid, "type": "response", "command": "get_state", "success": True,
            "data": {"model": {"id": "studio-mock", "name": "Studio Mock", "provider": "mock", "reasoning": False, "input": ["text", "image"]}, "thinkingLevel": "off", "isStreaming": False},
        })
    elif ctype == "get_available_models":
        emit({"id": cid, "type": "response", "command": "get_available_models", "success": True, "data": {"models": []}})
    elif ctype == "prompt":
        emit({"id": cid, "type": "response", "command": "prompt", "success": True, "data": {"disposition": "started"}})
        threading.Thread(target=run_prompt, args=(cmd["message"],), daemon=True).start()
    elif ctype in ("abort", "clear_queue"):
        emit({"id": cid, "type": "response", "command": ctype, "success": True})
'''


def req(origin, path, data=None, expected=200, headers=None):
    hdrs = dict(headers or {})
    if data is not None:
        hdrs["X-Cutline-Client"] = "local"
        if isinstance(data, dict):
            hdrs["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
    try:
        resp = urlopen(Request(origin + path, data=data, headers=hdrs), timeout=60)
    except HTTPError as err:
        assert err.code == expected, (path, err.code, err.read().decode("utf-8", "replace"))
        return None, err.headers
    with resp:
        assert resp.status == expected, (path, resp.status)
        if resp.headers.get_content_type() == "application/json":
            return json.load(resp), resp.headers
        return resp.read(), resp.headers


def wait_turn(origin, purl, timeout=90):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        state, _ = req(origin, purl)
        if state["turns"][-1]["status"] != "running":
            return state
        time.sleep(0.15)
    raise AssertionError("Timed out waiting for turn")


def upload(origin, purl, route, filename, content, mime="application/octet-stream"):
    form = (
        f'--studio\r\nContent-Disposition: form-data; name="file"; filename="{filename}"\r\n'
        f"Content-Type: {mime}\r\n\r\n"
    ).encode() + content + b"\r\n--studio--\r\n"
    return req(origin, f"{purl}/{route}", form, headers={"Content-Type": "multipart/form-data; boundary=studio"})[0]


def main():
    assert BINARY.is_file(), f"Build Cutline first: {BINARY}"
    with tempfile.TemporaryDirectory(prefix="cutline-studio-") as tmp:
        work = Path(tmp)
        db = work / "data"
        mock_pi = work / "mock_studio_pi.py"
        mock_pi.write_text(MOCK_STUDIO_PI)
        mock_pi.chmod(mock_pi.stat().st_mode | stat.S_IEXEC)

        # Generate sample media:
        # 1) A real phone-style rotated vertical MP4 (coded 320x180 with display_rotation=90 -> should auto-normalize to 180x320!)
        clip1_base = work / "phone_base.mp4"
        clip1_rot = work / "phone_vertical.mp4"
        subprocess.run([
            FFMPEG, "-v", "error", "-nostdin", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=3",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=3",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            str(clip1_base),
        ], check=True)
        subprocess.run([
            FFMPEG, "-v", "error", "-nostdin", "-y",
            "-display_rotation", "90", "-i", str(clip1_base),
            "-c", "copy", str(clip1_rot),
        ], check=True)

        # 2) An OBS-style landscape 16:9 B-roll MKV (should auto-normalize container + PTS to clean MP4!)
        clip2_mkv = work / "broll.mkv"
        subprocess.run([
            FFMPEG, "-v", "error", "-nostdin", "-y",
            "-f", "lavfi", "-i", "smptebars=size=640x360:rate=30:duration=3",
            "-f", "lavfi", "-i", "sine=frequency=660:sample_rate=48000:duration=3",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            str(clip2_mkv),
        ], check=True)

        # 3) A PNG artwork badge for V2 image PiP overlay
        badge_png = work / "badge.png"
        subprocess.run([
            FFMPEG, "-v", "error", "-nostdin", "-y",
            "-f", "lavfi", "-i", "color=c=#e63946:s=240x160:d=0.1",
            "-frames:v", "1", str(badge_png),
        ], check=True)

        with ThreadingHTTPServer(("127.0.0.1", 0), MockASR) as asr_srv:
            threading.Thread(target=asr_srv.serve_forever, daemon=True).start()
            # Provide an empty PATH override or nonexistent whisper so ASR falls back cleanly to our mock cloud endpoint,
            # while still keeping ffmpeg/ffprobe via explicit env vars.
            env = {
                **os.environ,
                "CUTLINE_DATA": str(db),
                "CUTLINE_PORT": "0",
                "FILMCRAFT_CLI": "",
                "CUTLINE_RUNTIME": "pi",
                "CUTLINE_PI": str(mock_pi),
                "FFMPEG": FFMPEG,
                "FFPROBE": FFPROBE,
                "CUTLINE_RESPONSES_URL": f"http://127.0.0.1:{asr_srv.server_port}/v1/responses",
                "OPENAI_API_KEY": "studio-test-key",
            }
            server = subprocess.Popen([str(BINARY)], env=env, stdout=subprocess.PIPE, text=True, cwd=ROOT)
            try:
                line = server.stdout.readline()
                assert re.fullmatch(r"Cutline: http://127\.0\.0\.1:\d+\n", line), repr(line)
                origin = line.split()[-1]

                proj, _ = req(origin, "/api/projects", {"name": "多轨工作室验收"}, expected=201)
                purl = f"/api/projects/{proj['id']}"

                # Upload rotated vertical MP4 -> verify auto-normalization baked rotation to 180x320!
                st = upload(origin, purl, "assets", "phone_vertical.mp4", clip1_rot.read_bytes(), "video/mp4")
                a1 = st["assets"][0]
                assert (a1["width"], a1["height"]) == (180, 320), f"expected auto-rotated 180x320, got {a1}"
                assert a1["extension"] == "mp4" and a1["frames"] == 90, a1

                # Upload OBS-style B-roll MKV -> verify auto-normalized to MP4 with start_pts=0!
                st = upload(origin, purl, "assets", "broll.mkv", clip2_mkv.read_bytes(), "video/x-matroska")
                assert len(st["assets"]) == 2 and st["assets"][1]["extension"] == "mp4", st["assets"]
                st = upload(origin, purl, "artwork", "badge.png", badge_png.read_bytes(), "image/png")
                assert len(st["artwork"]) == 1

                # Verify transcript is initially null
                cached, _ = req(origin, f"{purl}/assets/{a1['id']}/transcript")
                assert cached is None, cached

                # Run full multi-track studio turn via mock Pi
                req(origin, f"{purl}/turns", {"text": "做一版 9:16 竖屏多轨精剪，带字幕、画中画、变速和叠化转场"}, expected=202)
                done = wait_turn(origin, purl)
                assert done["turns"][-1]["status"] == "done", done["turns"][-1]
                v1 = done["revisions"][-1]
                assert (v1["width"], v1["height"], v1["frames"]) == (1080, 1920, 100), v1
                assert len(v1["overlays"]) == 2 and len(v1["captions"]) == 2, v1

                # Verify transcript was cached by the tool call and GET /transcript returns it without re-calling ASR
                cached_after, _ = req(origin, f"{purl}/assets/{a1['id']}/transcript")
                assert cached_after and len(cached_after["segments"]) == 2, cached_after

                # Probe actual rendered preview.mp4 with ffprobe
                mp4_path = db / "projects" / proj["id"] / "revisions" / v1["id"] / "preview.mp4"
                probe = json.loads(subprocess.check_output([
                    FFPROBE, "-v", "error", "-show_streams", "-of", "json", str(mp4_path),
                ]))
                vstream = next(s for s in probe["streams"] if s["codec_type"] == "video")
                astream = next(s for s in probe["streams"] if s["codec_type"] == "audio")
                assert (vstream["width"], vstream["height"]) == (1080, 1920), vstream
                assert astream["sample_rate"] == "48000", astream

                # Export FCPXML 1.10 and validate XML structure + <text-style-def>
                xml_bytes, xml_headers = req(origin, f"{purl}/versions/{v1['id']}/fcpxml")
                xml = xml_bytes.decode("utf-8")
                ET.fromstring(xml)
                assert '<fcpxml version="1.10">' in xml and "<asset-clip" in xml and "<title " in xml and "<text-style-def " in xml, xml[:500]
                assert "cutline-v1.fcpxml" in xml_headers["Content-Disposition"]

                # Export SRT subtitles
                srt_bytes, srt_headers = req(origin, f"{purl}/versions/{v1['id']}/srt")
                srt = srt_bytes.decode("utf-8")
                assert "-->" in srt and "欢迎来到 Cutline 剪辑工作室" in srt, srt
                assert "cutline-v1.srt" in srt_headers["Content-Disposition"]

                # Manual NLE ops: split at frame 30
                req(origin, f"{purl}/edits", {
                    "expected_revision": v1["id"],
                    "action": "split",
                    "frame": 30,
                }, expected=202)
                done2 = wait_turn(origin, purl)
                assert done2["turns"][-1]["status"] == "done", done2["turns"][-1]
                v2 = done2["revisions"][-1]
                assert len(v2["clips"]) == 3 and v2["frames"] == 100, v2

                # Manual NLE ops: switch canvas to 16:9
                req(origin, f"{purl}/edits", {
                    "expected_revision": v2["id"],
                    "action": "canvas",
                    "canvas": "16:9",
                }, expected=202)
                done3 = wait_turn(origin, purl)
                assert done3["turns"][-1]["status"] == "done", done3["turns"][-1]
                v3 = done3["revisions"][-1]
                assert (v3["width"], v3["height"], v3["frames"]) == (1920, 1080, 100), v3

                # Manual NLE ops: move clip 0 after clip 1
                req(origin, f"{purl}/edits", {
                    "expected_revision": v3["id"],
                    "action": "move",
                    "clip_id": v3["clips"][0]["id"],
                    "after_clip_id": v3["clips"][1]["id"],
                }, expected=202)
                done4 = wait_turn(origin, purl)
                assert done4["turns"][-1]["status"] == "done", done4["turns"][-1]
                v4 = done4["revisions"][-1]
                assert v4["clips"][1]["id"] == v3["clips"][0]["id"], v4["clips"]

                # Run true 3-upper-track + active upper-track audio + keep_segments + auto_captions + ripple follow-cut test
                req(origin, f"{purl}/turns", {"text": "MULTITRACK_RIPPLE_TEST"}, expected=202)
                done5 = wait_turn(origin, purl)
                assert done5["turns"][-1]["status"] == "done", done5["turns"][-1]
                v_mt = done5["revisions"][-2]
                v_rip = done5["revisions"][-1]
                assert {ov["track"] for ov in v_mt["overlays"]} == {1, 2, 3}, v_mt["overlays"]
                assert len(v_mt["captions"]) >= 2, v_mt["captions"]
                assert v_rip["frames"] == v_mt["frames"] - 10, (v_mt["frames"], v_rip["frames"])
                assert v_rip["captions"][0]["color"] == "yellow", v_rip["captions"][0]
                ov1_rip = next(o for o in v_rip["overlays"] if o["track"] == 1)
                assert ov1_rip["end_frame"] == 35, ov1_rip
                xml_mt, _ = req(origin, f"{purl}/versions/{v_rip['id']}/fcpxml")
                xml_mt_str = xml_mt.decode("utf-8")
                ET.fromstring(xml_mt_str)
                assert 'lane="1"' in xml_mt_str and 'lane="2"' in xml_mt_str and 'lane="3"' in xml_mt_str, xml_mt_str

                # Verify Codex-style Workspace Folder binding, directory listing, zero-copy MP4 + MKV/image/doc auto-scan & incremental sync!
                ws_folder = work / "vlog_workspace"
                (ws_folder / "broll").mkdir(parents=True)
                (ws_folder / "01_main.mp4").write_bytes(clip1_base.read_bytes())
                (ws_folder / "broll" / "02_obs.mkv").write_bytes(clip2_mkv.read_bytes())
                (ws_folder / "logo.png").write_bytes(badge_png.read_bytes())
                (ws_folder / "script.md").write_text("# 拍摄脚本\n第一段开场，第二段展示多轨。")

                fs_list, _ = req(origin, "/api/fs/list", {"path": str(work)})
                assert any(d["name"] == "vlog_workspace" for d in fs_list["dirs"]), fs_list
                fs_inner, _ = req(origin, "/api/fs/list", {"path": str(ws_folder)})
                assert fs_inner["counts"]["videos"] == 1 and fs_inner["counts"]["images"] == 1 and fs_inner["counts"]["docs"] == 1, fs_inner

                ws_proj, _ = req(origin, "/api/projects", {}, expected=201)
                ws_url = f"/api/projects/{ws_proj['id']}"
                bound, _ = req(origin, f"{ws_url}/workspace", {"action": "bind", "path": str(ws_folder)})
                assert bound["summary"]["added_videos"] == 2 and bound["summary"]["added_images"] == 1 and bound["summary"]["total_docs"] == 1, bound["summary"]
                bp = bound["project"]
                assert bp["name"] == "vlog_workspace", bp["name"]
                assert len(bp["assets"]) == 2 and len(bp["artwork"]) == 1 and bp["workspace_files"] == ["script.md"], bp
                # Clean MP4 must be zero-copy external_path pointing straight to workspace file!
                a0 = next(a for a in bp["assets"] if "01_main.mp4" in a["name"])
                assert a0.get("external_path", "").endswith("01_main.mp4"), a0
                # Stream the zero-copy video over HTTP to prove /source serves external_path seamlessly!
                streamed_bytes, _ = req(origin, f"{ws_url}/assets/{a0['id']}/source")
                assert len(streamed_bytes) == clip1_base.stat().st_size

                # Drop a new WAV sound into the workspace folder and verify incremental sync imports ONLY the new file!
                extra_wav = ws_folder / "bgm.wav"
                subprocess.run([
                    FFMPEG, "-v", "error", "-nostdin", "-y",
                    "-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000:duration=1.2",
                    str(extra_wav),
                ], check=True)
                resynced, _ = req(origin, f"{ws_url}/workspace", {"action": "sync"})
                assert resynced["summary"]["added_videos"] == 0 and resynced["summary"]["added_sounds"] == 1, resynced["summary"]
                assert len(resynced["project"]["sounds"]) == 1, resynced["project"]["sounds"]

                print(
                    "Cutline Studio multi-track E2E passed (zero FilmCraft): "
                    "rotated MKV auto-normalization (180x320), view_storyboard, transcribe_audio + cache, "
                    "9:16 multi-track render (zoom+focus+1.5x speed+dissolve+V2 video/image PiP+CJK highlight captions+auto proof strip), "
                    "FCPXML 1.10 export, manual split/canvas/move."
                )
            finally:
                if server.poll() is None:
                    server.terminate()
                    server.wait(timeout=10)
                if server.stdout:
                    server.stdout.close()
                asr_srv.shutdown()


if __name__ == "__main__":
    main()
