#!/usr/bin/env python3
"""Offline Cutline acceptance: real media and FilmCraft, local Responses and Pi fixtures."""

import base64
import cmath
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import queue
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("CUTLINE_BIN", ROOT / "target/debug/cutline"))
FILMCRAFT = os.environ.get("FILMCRAFT_CLI") or shutil.which("filmcraft-cli") or shutil.which("filmcraft.cli")
TICKS = 8_467_200_000  # 30 fps


def ask_tool(name, parameters, call_id):
    return {"type": "function_call", "name": name, "call_id": call_id, "arguments": json.dumps(parameters)}


class Model(BaseHTTPRequestHandler):
    problems = queue.Queue()
    waiting = threading.Event()
    release = threading.Event()
    background = None

    def log_message(self, *_args):
        pass

    def do_POST(self):
        try:
            assert self.headers["Authorization"] == "Bearer isolated-fixture"
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/v1/images/generations":
                assert body["prompt"].endswith("湖面留白") and body["n"] == 1 and body["size"] == "1024x1536"
                assert "image" not in body
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps({"data": [{"b64_json": self.background}]}).encode())
                return
            assert self.path == "/v1/responses"
            assert body["stream"] and body["store"] is False
            assert {item["name"] for item in body["tools"]} == {
                "inspect_project", "view_frames", "transcribe_audio", "apply_edit",
            }
            assert "#cutline:a1:" in body["instructions"]
            output, reply = self.next_output(body["input"])
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if reply:
                for delta in (reply[:4], reply[4:]):
                    self.event({"type": "response.output_text.delta", "delta": delta})
                output = [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": reply}]}]
            self.event({"type": "response.completed", "response": {"output": output}})
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as error:
            self.problems.put(error)
            self.send_error(500)

    def event(self, value):
        # Deliberately split the body in the middle of a multibyte character.
        data = ("data: " + json.dumps(value, ensure_ascii=False) + "\r\n\r\n").encode()
        split = next((i for i, byte in enumerate(data) if byte >= 0xC0), 9) + 1
        self.wfile.write(data[:split])
        self.wfile.flush()
        self.wfile.write(data[split:])
        self.wfile.flush()

    def next_output(self, items):
        last_user = max(i for i, item in enumerate(items) if item.get("role") == "user")
        prompt = items[last_user]["content"]
        if prompt == "等待停止请求":
            self.waiting.set()
            self.release.wait(12)
            return [], "已经结束"
        if prompt.startswith("帮我检查这份草稿"):
            draft = json.loads(prompt.split("[Attached mix draft: ")[1].removesuffix("]"))
            assert draft["mix"]["source_gain_db"] == -8 and len(draft["mix"]["cues"]) == 2
            assert draft["revision_id"] == self.mix_revision
            assert "Current Timeline: v4 " in items[last_user - 1]["content"]
            return [], "收到两段声音。"
        second = "12 帧" in prompt
        removal = "删除这段" in prompt
        outputs = [item["output"] for item in items[last_user + 1:] if item["type"] == "function_call_output"]
        if prompt.startswith("先给我几个方向"):
            assert "1. source a1 frames 60..90" in prompt and "2. source a1 frames 0..60" in prompt
            if not outputs:
                return [ask_tool("synthesize_audio", {}, "not_advertised")], None
            failure = json.loads(outputs[0][0]["text"])
            assert not failure["ok"] and failure["error"] == "此工具无法使用", failure
            return [], "可以[先放结尾](#cutline:a1:60-90)，也可以[顺着讲](#cutline:a1:0-60)。"
        if not outputs:
            return [ask_tool("inspect_project", {"detail": "json"}, "call_inspect")], None

        context = json.loads(outputs[0][0]["text"])
        source = context["assets"][0]["asset_id"]
        if removal:
            active = context["current_revision"]
            assert prompt.endswith("[Attached selection: timeline v2 frames 50..70 (end exclusive)]"), prompt
            target, identity, frames = "timeline", active["id"], [50, 69]
            operations = [{"op": "remove_range", "start_frame": 50, "end_frame": 70}]
            expected = active["id"]
        elif second:
            active = context["current_revision"]
            assert prompt.endswith("[Attached selection: timeline v1 (clip c2) frames 60..120 (end exclusive)]"), prompt
            assert active["clips"][1]["id"] != active["clips"][0]["id"]
            target, identity, frames = "timeline", active["id"], [60, 119]
            operations = [{"op": "trim_end", "clip_id": "c2", "frames": 12}]
            expected = active["id"]
        else:
            assert context["current_revision"] is None
            assert prompt.endswith("[Attached selection: source a1 frames 0..60 (end exclusive)]"), prompt
            target, identity, frames = "source", source, [0, 59]
            operations = [{"op": "append", "asset_id": source, "in_frame": 0, "out_frame": 60}] * 2
            expected = None

        if len(outputs) == 1:
            return [ask_tool("view_frames", {"target": target, "id": identity, "frames": frames}, "call_frames")], None
        assert f"frames {frames} @ 30.00fps" in outputs[1][0]["text"], outputs[1][0]
        assert len(outputs[1]) == len(frames) + 1
        for image in outputs[1][1:]:
            assert image["type"] == "input_image"
            jpg = base64.b64decode(image["image_url"].removeprefix("data:image/jpeg;base64,"), validate=True)
            assert jpg.startswith(b"\xff\xd8") and jpg.endswith(b"\xff\xd9")
        if len(outputs) == 2:
            return [ask_tool("apply_edit", {"operations": operations, "expected_revision": expected}, "call_edit")], None
        version, length = (3, 88) if removal else (2, 108) if second else (1, 120)
        assert f"Current Timeline: v{version} ({length}f " in outputs[2][0]["text"], outputs[2][0]
        if removal:
            return [], "已删除选区。"
        return [], "已剪好第一版。" if not second else "已把第二处的结尾剪短 12 帧。"


def studio():
    """Exercise the audio/cover CLI handlers through Pi's authenticated bridge."""
    def call(tool, **params):
        result, _ = request(os.environ["CUTLINE_URL"],
                            f"/api/projects/{os.environ['CUTLINE_PROJECT_ID']}/internal/tool",
                            {"tool": tool, "arguments": params},
                            headers={"X-Cutline-Internal-Token": os.environ["CUTLINE_INTERNAL_TOKEN"]})
        assert result["ok"], result
        if tool in ("preview_cover", "create_cover"):
            image = result["content"][1]
            assert image["mimeType"] == "image/jpeg" and base64.b64decode(image["data"]).startswith(b"\xff\xd8")
        return json.loads(result["content"][0]["text"])

    video = call("inspect_project")["current_revision"]["id"]
    result = call("analyze_audio", target="timeline", id=video, start_ms=500, duration_ms=1200)
    assert abs(result["analysis"]["duration_ms"] - 1200) < 3
    sound = call("synthesize_audio", name="两声提示", layers=[
        dict(wave="sine", at_ms=i*200, duration_ms=300, attack_ms=10, start_hz=hz, end_hz=hz, gain_db=-6)
        for i, hz in enumerate([610, 840])
    ])
    assert sound["analysis"]["duration_ms"] == 500
    mix = dict(source_gain_db=-6, duck_music=True, cues=[
        dict(sound_id=sound["sound_id"], role=role, at_ms=at, duration_ms=500, gain_db=-5, fade_out_ms=50)
        for role, at in [("music", 500), ("effect", 2200)]
    ])
    result = call("audition_mix", revision_id=video, mix=mix, start_ms=1900, duration_ms=1000)
    assert not result["committed"] and result["analysis"]["true_peak_db"] < 0
    assert 2200 <= result["analysis"]["strongest_ms"] < 2700
    assert result["analysis"]["duration_ms"] == 1000 and result["start_ms"] == 1900
    result = call("apply_edit", expected_revision=video, operations=[], mix=mix)
    assert result["verified"] and result["revision"]["parent"] == video
    image = call("generate_background", prompt="湖面留白", ratio="3:4")["image"]
    preview = call("preview_cover", background=dict(kind="image", id=image["id"]),
                   ratio="3:4", title="水面", subtitle="REFLECTION", font="serif")
    assert not preview["saved"]
    saved = call("create_cover", **preview["design"])
    assert saved["saved"]
    for result in (preview, saved):
        assert (result["width"], result["height"]) == (1080, 1440)


def mock_pi():
    for line in sys.stdin:
        cmd = json.loads(line)
        kind = cmd["type"]
        if kind == "get_state":
            print(json.dumps(dict(type="extension_ui_request", method="setStatus", statusKey="cutline:approval", statusText="ready-v1")))
        data = {"model": {"provider": "local", "id": "fixture"}, "models": []}
        print(json.dumps(dict(id=cmd.get("id"), type="response", command=kind, success=True, data=data)), flush=True)
        if kind == "prompt":
            studio()
            print(json.dumps(dict(type="agent_settled", aborted=False)), flush=True)


def run_server(data, url, pi=None):
    return subprocess.Popen([str(BINARY)], env={
        **os.environ, "CUTLINE_DATA": str(data), "CUTLINE_PORT": "0", "FILMCRAFT_CLI": FILMCRAFT,
        "CUTLINE_ENGINE": "filmcraft", "CUTLINE_RUNTIME": "pi" if pi else "responses", "CUTLINE_PI": str(pi or ""),
        "CUTLINE_RESPONSES_URL": url, "OPENAI_API_KEY": "isolated-fixture", "CUTLINE_MODEL": "filmcraft-acceptance",
    }, stdout=subprocess.PIPE, text=True, cwd=ROOT)


def address(server):
    line = server.stdout.readline()
    assert re.fullmatch(r"Cutline: http://127\.0\.0\.1:\d+\n", line), line
    return line.split()[-1]


def request(origin, path, data=None, expected=200, headers=None):
    fields = dict(headers or {})
    if data is not None:
        fields["X-Cutline-Client"] = "local"
        if isinstance(data, dict):
            fields["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
    try:
        response = urlopen(Request(origin + path, data=data, headers=fields), timeout=15)
    except HTTPError as error:
        assert error.code == expected, (path, error.code, error.read())
        return None, error.headers
    with response:
        assert response.status == expected, (path, response.status)
        if response.headers.get_content_type() == "application/json":
            return json.load(response), response.headers
        return response.read(), response.headers


def wait_turn(origin, project):
    started = time.monotonic()
    while time.monotonic() - started < 75:
        if not Model.problems.empty():
            raise Model.problems.get()
        state, _ = request(origin, project)
        if state["turns"][-1]["status"] != "running":
            return state
        time.sleep(.12)
    raise AssertionError("Timed out waiting for the edit")


def timeline(directory, clip_ranges, source_ins=None):
    command = [FILMCRAFT, "--project", str(directory / "timeline.fcproj"), "inspect", "sequence"]
    sequence = json.loads(subprocess.check_output(command))
    assert sequence["durationFrames"] == clip_ranges[-1][1]
    video = sequence["video"][0]["items"]
    audio = sequence["audio"][0]["items"]
    for track in (video, audio):
        assert [(c["start"], c["end"], c["sourceIn"], c["sourceOut"]) for c in track] == [
            (start * TICKS, end * TICKS, offset * TICKS, (offset + end - start) * TICKS)
            for (start, end), offset in zip(clip_ranges, source_ins or [0] * len(clip_ranges), strict=True)
        ]
    assert [clip["link"] for clip in video] == [clip["link"] for clip in audio]


def verify(origin, work, data):
    html, _ = request(origin, "/")
    assert b"<title>Cutline" in html
    config, _ = request(origin, "/api/status")
    assert config["model_ready"] and all(config["engines"].values()), config
    assert "isolated-fixture" not in json.dumps(config)
    request(origin, "/api/model", {"action": "set", "model": " ", "key": "invalid"}, expected=400)
    changed, _ = request(origin, "/api/model", {"action": "set", "model": "alternate", "key": "test-private-key"})
    assert changed["model"] == "alternate" and "test-private-key" not in json.dumps(changed)
    assert request(origin, "/api/model", {"action": "reset"})[0] == config
    request(origin, "/api/projects", {}, expected=403, headers={"Origin": "https://example.test"})
    project, _ = request(origin, "/api/projects", {"name": "重复素材验收"}, expected=201)
    url = "/api/projects/" + project["id"]
    request(origin, url + "/name", {"name": "   "}, expected=400)
    request(origin, url + "/name", {"name": " 剪辑验收 "})
    path = work / "source.mp4"
    ffmpeg = os.environ.get("FFMPEG", "ffmpeg")
    subprocess.run([
        ffmpeg, "-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=3",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=3",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", str(path),
    ], check=True)
    form = (b'--cutline-fixture\r\nContent-Disposition: form-data; name="file"; filename="source.mp4"\r\n'
            b"Content-Type: video/mp4\r\n\r\n" + path.read_bytes() + b"\r\n--cutline-fixture--\r\n")
    imported, _ = request(origin, url + "/assets", form, headers={"Content-Type": "multipart/form-data; boundary=cutline-fixture"})
    assert imported["assets"][0]["frames"] == 90

    source = imported["assets"][0]["id"]
    strip, _ = request(origin, f"{url}/timeline/asset/{source}")
    assert len(strip["thumbnails"]) == 16 and all(base64.b64decode(s).startswith(b"\xff\xd8") for s in strip["thumbnails"])
    assert len(strip["peaks"]) == 512 and max(strip["peaks"]) == 255
    source_range = {"asset_id": source, "start_frame": 0, "end_frame": 60}
    request(origin, url + "/turns", {"text": "放两遍", "selection": {**source_range, "end_frame": 91}}, expected=400)
    request(origin, url + "/turns", {"text": "把这段放两遍，保留原声。", "selection": source_range}, expected=202)
    state = wait_turn(origin, url)
    assert state["turns"][-1]["status"] == "done", state["turns"][-1]
    first, = state["revisions"]
    assert first["frames"] == 120 and len(first["clips"]) == 2
    first_url = f"{url}/versions/{first['id']}/video"
    original, _ = request(origin, first_url)
    cover, headers = request(origin, f"{url}/versions/{first['id']}/poster")
    assert headers.get_content_type() == "image/jpeg" and cover.startswith(b"\xff\xd8")
    partial, headers = request(origin, first_url, headers={"Range": "bytes=0-31"}, expected=206)
    assert partial == original[:32] and headers["Content-Range"].startswith("bytes 0-31/")
    native = data / "projects" / project["id"] / "revisions"
    timeline(native / first["id"], [(0, 60), (60, 120)])

    selection = {"revision_id": first["id"], "clip_id": first["clips"][1]["id"], "start_frame": 60, "end_frame": 120}
    request(origin, url + "/turns", {"text": "把这里的结尾剪短 12 帧。", "selection": {**selection, "start_frame": 59}}, expected=400)
    request(origin, url + "/turns", {"text": "把这里的结尾剪短 12 帧。", "selection": selection}, expected=202)
    state = wait_turn(origin, url)
    assert state["turns"][-1]["status"] == "done", state["turns"][-1]
    second = state["revisions"][-1]
    assert state["current"] == second["id"] and second["parent"] == first["id"] and second["focus_frame"] == 108
    assert second["frames"] == 108 and second["clips"][0] == first["clips"][0]
    assert second["clips"][1] == {**first["clips"][1], "out_frame": 48}
    timeline(native / second["id"], [(0, 60), (60, 108)])

    exported, headers = request(origin, f"{url}/versions/{second['id']}/video?download=true")
    assert headers["Content-Disposition"] == 'attachment; filename="cutline-v2.mp4"'
    assert exported == (native / second["id"] / "preview.mp4").read_bytes()
    decoded = subprocess.check_output([
        ffmpeg, "-v", "error", "-i", str(native / second["id"] / "preview.mp4"),
        "-map", "0:a:0", "-f", "s16le", "pipe:1",
    ])
    assert len(decoded) > 200_000 and any(decoded)

    cross_cut = {"revision_id": second["id"], "clip_id": None, "start_frame": 50, "end_frame": 70}
    request(origin, url + "/turns", {"text": "删除这段", "selection": cross_cut}, expected=202)
    state = wait_turn(origin, url)
    third = state["revisions"][-1]
    assert third["parent"] == second["id"] and third["frames"] == 88 and third["focus_frame"] == 50
    assert [c["id"] for c in third["clips"]] == [c["id"] for c in second["clips"]]
    timeline(native / third["id"], [(0, 50), (50, 88)], [0, 10])
    request(origin, url + "/current", {"expected_revision": third["id"], "revision": second["id"]})
    request(origin, url + "/current", {"expected_revision": first["id"], "revision": first["id"]}, expected=409)
    undone, _ = request(origin, url + "/current", {"expected_revision": second["id"], "revision": first["id"]})
    assert undone["current"] == first["id"] and request(origin, first_url)[0] == original

    tail = {**source_range, "start_frame": 60, "end_frame": 90}
    request(origin, url + "/turns", {"text": "重复", "selection": tail, "additional_selections": [tail]}, expected=400)
    request(origin, url + "/turns", {"text": "先给我几个方向", "selection": tail,
                                     "additional_selections": [source_range]}, expected=202)
    ideas = wait_turn(origin, url)
    reply = ideas["turns"][-1]
    assert reply["status"] == "done" and "#cutline:a1:60-90" in reply["reply"], reply
    assert reply["selection"] == tail and reply["additional_selections"] == [source_range]
    assert ideas["current"] == first["id"] and len(ideas["revisions"]) == 3 and not ideas["sounds"]
    Model.background = base64.b64encode(cover).decode()
    return url


def verify_studio(origin, url):
    request(origin, url + "/turns", {"text": "合成提示音并混音，再用生图模型做竖版封面"}, expected=202)
    studio = wait_turn(origin, url)
    assert studio["turns"][-1]["status"] == "done", studio["turns"][-1]
    assert studio["covers"][0]["turn_id"] == studio["turns"][-1]["id"]
    Model.mix_revision = studio["current"]


def check_second_tone(ffmpeg, path, cue_ms):
    # The 840 Hz layer starts 200 ms into the cue. A digest alone misses
    # cases where both the audition and export lose the same tail to ducking.
    pcm = subprocess.check_output([ffmpeg, "-v", "error", "-i", str(path), "-map", "0:a",
                                   "-ar", "48000", "-ac", "1", "-f", "s16le", "-"])
    samples = struct.unpack_from("<2400h", pcm, (cue_ms + 250) * 48 * 2)
    amplitude = 2 * abs(sum(x * cmath.exp(-2j * cmath.pi * 840 * i / 48000)
                            for i, x in enumerate(samples))) / len(samples)
    assert amplitude > 500, f"missing second tone in ducked cue at {cue_ms} ms: {amplitude:.1f}"


def verify_mix(origin, url, work, data):
    studio, _ = request(origin, url)
    first = studio["revisions"][0]
    ffmpeg = os.environ.get("FFMPEG", "ffmpeg")
    native = data / "projects" / studio["id"] / "revisions"
    cover, _ = request(origin, f"{url}/versions/{first['id']}/poster")
    mixed = studio["revisions"][-1]
    assert len(studio["revisions"]) == 4 and len(mixed["mix"]["cues"]) == 2
    assert mixed["frames"] == first["frames"] and mixed["clips"] == first["clips"]
    def digest(revision, stream):
        return subprocess.check_output([ffmpeg, "-v", "error", "-i", str(native / revision["id"] / "preview.mp4"),
                                        "-map", "0:" + stream, "-c", "copy", "-f", "md5", "-"])
    assert digest(first, "v") == digest(mixed, "v") and digest(first, "a") != digest(mixed, "a")
    trial, headers = request(origin, f"{url}/versions/{mixed['id']}/audition", mixed["mix"])
    assert headers.get_content_type() == "audio/mp4" and trial[4:8] == b"ftyp"
    (work / "trial.m4a").write_bytes(trial)
    audio_digest = subprocess.check_output([ffmpeg, "-v", "error", "-i", str(work / "trial.m4a"),
                                             "-map", "0:a", "-c", "copy", "-f", "md5", "-"])
    assert audio_digest == digest(mixed, "a"), "trial mix must not reapply the previous mix"
    check_second_tone(ffmpeg, work / "trial.m4a", 500)
    # Also exercise a cue ending on the very last sample of the dry timeline.
    cue = mixed["mix"]["cues"][0]
    ending, _ = request(origin, f"{url}/versions/{first['id']}/audition",
                        {**mixed["mix"], "cues": [{**cue, "at_ms": 3500}]})
    (work / "ending.m4a").write_bytes(ending)
    check_second_tone(ffmpeg, work / "ending.m4a", 3500)
    assert len(request(origin, url)[0]["revisions"]) == 4
    draft = {"revision_id": mixed["id"], "mix": {**mixed["mix"], "source_gain_db": -8}}
    request(origin, url + "/turns", {"text": "帮我检查这份草稿", "mix_draft": {**draft, "revision_id": first["id"]}}, expected=409)
    request(origin, url + "/turns", {"text": "帮我检查这份草稿", "mix_draft": draft}, expected=202)
    checked = wait_turn(origin, url)
    assert checked["turns"][-1]["reply"] == "收到两段声音。" and checked["current"] == mixed["id"]
    request(origin, url + "/edits", {"action": "mix", "expected_revision": mixed["id"],
            "mix": {"cues": [{**cue, "duration_ms": 501}]}}, expected=400)
    request(origin, url + "/edits", {"action": "mix", "expected_revision": mixed["id"], "mix": {"cues": []}}, expected=202)
    restored = wait_turn(origin, url)["revisions"][-1]
    assert digest(restored, "a") == digest(first, "a"), "removing a mix must restore the dry stream"
    jpg, headers = request(origin, f"{url}/covers/{studio['covers'][0]['id']}?download=true")
    assert headers.get_content_type() == "image/jpeg" and "cutline-cover-1.jpg" in headers["Content-Disposition"]
    assert jpg != cover and jpg.startswith(b"\xff\xd8")
    request(origin, url + "/current", {"expected_revision": restored["id"], "revision": first["id"]})

    running, _ = request(origin, url + "/turns", {"text": "等待停止请求"}, expected=202)
    assert Model.waiting.wait(5)
    request(origin, f"{url}/turns/{running['turns'][-1]['id']}/stop", {}, expected=202)
    stopped = wait_turn(origin, url)
    assert stopped["turns"][-1]["status"] == "stopped" and stopped["current"] == first["id"]
    Model.release.set()
    return first["id"]


def offline_edits(origin, url, first, db):
    assert not request(origin, "/api/status")[0]["model_ready"]
    state, _ = request(origin, url)
    assert state["current"] == first and len(state["revisions"]) == 5 and state["name"] == "剪辑验收"
    assert len(state["sounds"]) == 1 and len(state["covers"]) == 1
    assert request(origin, f"{url}/sounds/{state['sounds'][0]['id']}")[0].startswith(b"fLaC")
    design = dict(state["covers"][0]["design"], title="改字", ratio="16:9", background=dict(kind="timeline", id=first, frame=119))
    request(origin, url + "/covers", {**design, "background": {**design["background"], "frame": 120}}, expected=400)
    preview = base64.b64decode(request(origin, url + "/covers/preview", design)[0])
    assert preview.startswith(b"\xff\xd8") and len(request(origin, url)[0]["covers"]) == 1
    saved, _ = request(origin, url + "/covers", design)
    assert saved["current"] == first and len(saved["covers"]) == 2 and saved["covers"][0]["design"]["title"] == "水面"
    assert state["turns"][1]["selection"]["revision_id"] == first
    native = db / "projects" / state["id"] / "revisions"
    source = state["assets"][0]["id"]
    request(origin, url + "/current", {"expected_revision": first, "revision": None})

    def edit(parent, action, selection):
        body = {"expected_revision": parent, "action": action, "selection": selection}
        request(origin, url + "/edits", body, expected=202)
        state = wait_turn(origin, url)
        turn = state["turns"][-1]
        assert turn["status"] == "done" and turn["model"] is None, turn
        version = state["revisions"][-1]
        assert version["actor"] == "user" and version["parent"] == parent and version["id"] == state["current"]
        return version

    cut = edit(None, "append", {"asset_id": source, "start_frame": 10, "end_frame": 80})
    timeline(native / cut["id"], [(0, 70)], [10])
    clip = cut["clips"][0]
    middle = {"revision_id": cut["id"], "start_frame": 20, "end_frame": 40, "clip_id": clip["id"]}
    request(origin, url + "/edits", {"expected_revision": first, "action": "remove_range", "selection": middle}, expected=409)
    request(origin, url + "/edits", {"expected_revision": cut["id"], "action": "remove_range",
            "selection": {**middle, "start_frame": 0, "end_frame": 70}}, expected=400)
    split = edit(cut["id"], "remove_range", middle)
    assert split["clips"][0]["id"] == clip["id"] != split["clips"][1]["id"]
    assert split["frames"] == 50 and split["focus_frame"] == 20
    timeline(native / split["id"], [(0, 20), (20, 50)], [10, 50])
    kept = edit(split["id"], "keep_range", {"revision_id": split["id"], "start_frame": 5, "end_frame": 35, "clip_id": None})
    timeline(native / kept["id"], [(0, 15), (15, 30)], [15, 50])
    assert len(request(origin, f"{url}/timeline/version/{kept['id']}")[0]["thumbnails"]) == 16

    def upload(route, filename, content):
        form = (f'--local\r\nContent-Disposition: form-data; name="file"; filename="{filename}"\r\n'
                'Content-Type: application/octet-stream\r\n\r\n').encode() + content + b"\r\n--local--\r\n"
        return request(origin, f"{url}/{route}", form, headers={"Content-Type": "multipart/form-data; boundary=local"})[0]

    local = upload("artwork", "image.jpg", preview)
    assert len(local["artwork"]) == 2 and local["artwork"][-1]["model"] is None
    local = upload("sounds", "chime.flac", request(origin, f"{url}/sounds/{state['sounds'][0]['id']}")[0])
    sound = local["sounds"][-1]
    assert sound["analysis"]["duration_ms"] == 500 and sound["credit"] is None
    mix = dict(cues=[dict(sound_id=sound["id"], at_ms=1200, sync_ms=300, role="effect", duration_ms=500, gain_db=-7)])
    request(origin, url + "/current", {"expected_revision": kept["id"], "revision": cut["id"]})
    request(origin, url + "/edits", {"expected_revision": cut["id"], "action": "mix", "mix": mix}, expected=202)
    mixed = wait_turn(origin, url)["revisions"][-1]
    assert mixed["focus_frame"] == 36
    # The start of the sweep is in the deleted section, but its sync point
    # survives on the right-hand piece, 667 ms earlier on the new timeline.
    followed = edit(mixed["id"], "remove_range", {**middle, "revision_id": mixed["id"]})
    effect, = followed["mix"]["cues"]
    assert effect["at_ms"] == 533 and effect["sync_ms"] == 300
    assert (native / followed["id"] / "original.m4a").is_file()
    removed = edit(followed["id"], "keep_range", {"revision_id": followed["id"], "start_frame": 0, "end_frame": 20})
    assert not removed["mix"]["cues"]


def stop_server(server):
    if server.poll() is None:
        server.terminate()
        server.wait(timeout=10)
    server.stdout.close()


def main():
    if not FILMCRAFT or not BINARY.is_file():
        raise SystemExit("Build Cutline first and set FILMCRAFT_CLI to the installed CLI.")
    with tempfile.TemporaryDirectory(prefix="cutline-check-") as temp:
        work = Path(temp)
        db = work / "data"
        with ThreadingHTTPServer(("127.0.0.1", 0), Model) as model:
            threading.Thread(target=model.serve_forever, daemon=True).start()
            provider = f"http://127.0.0.1:{model.server_port}/v1/responses"
            server = run_server(db, provider)
            try:
                path = verify(address(server), work, db)
            finally:
                stop_server(server)
            # The four Responses tools do not include the CLI audio/cover handlers.
            pi = work / "fixture-pi"
            pi.write_text(f"#!/usr/bin/env python3\nimport runpy\nrunpy.run_path({str(Path(__file__).resolve())!r})['mock_pi']()\n")
            pi.chmod(0o700)
            server = run_server(db, provider, pi)
            try:
                verify_studio(address(server), path)
            finally:
                stop_server(server)
            server = run_server(db, provider)
            try:
                first = verify_mix(address(server), path, work, db)
            finally:
                Model.release.set()
                stop_server(server)
            server = subprocess.Popen([str(BINARY)], env={
                **os.environ, "CUTLINE_DATA": str(db), "CUTLINE_PORT": "0", "FILMCRAFT_CLI": FILMCRAFT,
                "CUTLINE_ENGINE": "filmcraft", "CUTLINE_RUNTIME": "responses",
                "OPENAI_API_KEY": "", "CUTLINE_RESPONSES_URL": provider,
            }, stdout=subprocess.PIPE, text=True, cwd=ROOT)
            try:
                offline_edits(address(server), path, first, db)
            finally:
                stop_server(server)
                model.shutdown()
    print("Cutline acceptance passed: agent 120 → 108 → 88, offline 70 → 50 → 30, sound synthesis, trial mix, dry restore, covers, thumbnails, waveform, export, undo, stop, restart.")


if __name__ == "__main__":
    main()
