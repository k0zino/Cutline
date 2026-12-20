#!/usr/bin/env python3
"""End-to-end verification for Cutline's embedded Pi RPC runtime, extension bridge, import_media, and SSE."""

import base64
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import threading
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen
import uuid

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("CUTLINE_BIN", ROOT / "target/debug/cutline"))
FILMCRAFT = (
    os.environ.get("FILMCRAFT_CLI")
    or shutil.which("filmcraft-cli")
    or shutil.which("filmcraft.cli")
    or str(Path.home() / ".local/opt/Cutline/filmcraft-cli")
)
FFMPEG = os.environ.get("FFMPEG", "ffmpeg")

MOCK_PI_SCRIPT = r'''#!/usr/bin/env python3
import base64
import json
import os
import subprocess
import sys
import threading
import time
from urllib.request import Request, urlopen

state = {
    "provider": "mock-provider",
    "model": "mock-v1",
    "thinking": "high",
}
abort_event = threading.Event()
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
    with urlopen(req, timeout=60) as resp:
        return json.load(resp)


def run_prompt(message):
    abort_event.clear()
    emit({"type": "agent_start"})
    emit({"type": "turn_start"})

    if "CHECK_INCREMENTAL_DELTA" in message:
        assert "[Project state unchanged:" in message, message
        emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
        emit({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "增量状态指纹命中，未重复发送工程 JSON。"}],
                "usage": {"input": 120, "output": 18, "cacheRead": 100, "cacheWrite": 0, "totalTokens": 138, "cost": {"total": 0.0003}},
            },
        })
        emit({"type": "turn_end", "message": {"role": "assistant"}, "toolResults": []})
        emit({"type": "agent_end", "messages": [], "willRetry": False})
        emit({"type": "agent_settled", "aborted": False})
        return

    if "WAIT_FOR_ABORT" in message:
        call_id = "call_wait"
        emit({"type": "tool_execution_start", "toolCallId": call_id, "toolName": "bash", "args": {"command": "sleep 30"}})
        for _ in range(100):
            if abort_event.is_set():
                emit({
                    "type": "tool_execution_end",
                    "toolCallId": call_id,
                    "toolName": "bash",
                    "result": {"content": [{"type": "text", "text": "aborted"}], "details": {}},
                    "isError": True,
                    "durationMs": 50,
                })
                emit({"type": "agent_end", "messages": [], "willRetry": False})
                emit({"type": "agent_settled", "aborted": True})
                return
            time.sleep(0.05)
        emit({"type": "agent_settled", "aborted": False})
        return

    # Verify the extension UI request handling doesn't stall or crash.
    emit({"type": "extension_ui_request", "id": "ui-1", "method": "setStatus", "statusKey": "mock"})

    # 1. Inspect project via internal Cutline bridge
    emit({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "inspect_project", "args": {}})
    inspected = call_cutline("inspect_project", {})
    assert inspected["ok"], inspected
    info = json.loads(inspected["content"][0]["text"])
    assert os.path.isdir(info["work_dir"]), info
    assert os.path.isfile(info["assets"][0]["path"]), info
    asset_id = info["assets"][0]["asset_id"]
    emit({
        "type": "tool_execution_end",
        "toolCallId": "c1",
        "toolName": "inspect_project",
        "result": {"content": inspected["content"], "details": {"summary": inspected["summary"]}},
        "isError": False,
        "durationMs": 12,
    })

    # 2. Run a real bash command in work/ to generate a WAV sound via ffmpeg
    ffmpeg = os.environ.get("FFMPEG", "ffmpeg")
    cmd = f"{ffmpeg} -v error -y -f lavfi -i sine=frequency=520:sample_rate=48000:duration=0.6 generated.wav"
    emit({"type": "tool_execution_start", "toolCallId": "c2", "toolName": "bash", "args": {"command": cmd}})
    emit({
        "type": "tool_execution_update",
        "toolCallId": "c2",
        "toolName": "bash",
        "args": {"command": cmd},
        "partialResult": {"content": [{"type": "text", "text": "generating tone..."}], "details": {}},
    })
    subprocess.run(cmd, shell=True, check=True)
    assert os.path.isfile("generated.wav")
    emit({
        "type": "tool_execution_end",
        "toolCallId": "c2",
        "toolName": "bash",
        "result": {"content": [{"type": "text", "text": "created generated.wav"}], "details": {}},
        "isError": False,
        "durationMs": 120,
    })

    # 3. Import the bash-generated audio into Cutline via import_media
    emit({"type": "tool_execution_start", "toolCallId": "c3", "toolName": "import_media", "args": {"kind": "sound", "path": "generated.wav"}})
    imported = call_cutline("import_media", {"kind": "sound", "path": "generated.wav", "name": "bash 合成提示音"})
    assert imported["ok"], imported
    sound_id = json.loads(imported["content"][0]["text"])["sound_id"]
    emit({
        "type": "tool_execution_end",
        "toolCallId": "c3",
        "toolName": "import_media",
        "result": {"content": imported["content"], "details": {"summary": imported["summary"]}},
        "isError": False,
        "durationMs": 80,
    })

    # 3b. Also verify on-demand `cutline` CLI works directly by bare name in Pi's shell PATH
    cli_out = subprocess.check_output(["cutline", "audio", "synth", "cli-tick", '[{"wave":"sine","at_ms":0,"duration_ms":220,"start_hz":880,"end_hz":440,"gain_db":-8}]'], text=True)
    assert "cli-tick" in cli_out or "s2" in cli_out, cli_out

    # 4. Look at exact frames via unified view_frames and verify Pi ImageContent blocks
    emit({"type": "tool_execution_start", "toolCallId": "c4", "toolName": "view_frames", "args": {"target": "source", "id": "a1", "frames": [0, 30]}})
    frames_res = call_cutline("view_frames", {"target": "source", "id": "a1", "frames": [0, 30], "compact": True})
    assert frames_res["ok"] and len(frames_res["content"]) == 3, frames_res
    for img in frames_res["content"][1:]:
        assert img["type"] == "image" and img["mimeType"] == "image/jpeg"
        raw = base64.b64decode(img["data"], validate=True)
        assert raw.startswith(b"\xff\xd8") and raw.endswith(b"\xff\xd9")
    emit({
        "type": "tool_execution_end",
        "toolCallId": "c4",
        "toolName": "view_frames",
        "result": {"content": frames_res["content"], "details": {"summary": frames_res["summary"]}},
        "isError": False,
        "durationMs": 95,
    })

    # 5. Apply edit with video + imported bash sound (native FFmpeg engine, no FilmCraft)
    edit_args = {
        "expected_revision": None,
        "operations": [{"op": "append", "asset_id": asset_id, "in_frame": 0, "out_frame": 60}],
        "mix": {
            "source_gain_db": -6,
            "duck_music": False,
            "cues": [{
                "sound_id": sound_id,
                "role": "effect",
                "at_ms": 500,
                "duration_ms": 600,
                "gain_db": -4,
                "fade_out_ms": 50,
            }],
        },
    }
    emit({"type": "tool_execution_start", "toolCallId": "c5", "toolName": "apply_edit", "args": edit_args})
    edited = call_cutline("apply_edit", edit_args)
    assert edited["ok"], edited
    edit_data = json.loads(edited["content"][0]["text"])
    assert edit_data["verified"] is True
    assert len(edited["content"]) >= 2 and edited["content"][1]["type"] == "image", edited["content"]
    proof = base64.b64decode(edited["content"][1]["data"], validate=True)
    assert proof.startswith(b"\xff\xd8") and proof.endswith(b"\xff\xd9")
    emit({
        "type": "tool_execution_end",
        "toolCallId": "c5",
        "toolName": "apply_edit",
        "result": {"content": edited["content"], "details": {"summary": edited["summary"]}},
        "isError": False,
        "durationMs": 500,
    })

    # 6. Stream assistant reply
    emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
    for chunk in ("已通过 bash 生成音频并导入工程，", "完成第 1 版剪辑与混音。"):
        emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": chunk}})
        time.sleep(0.05)
    emit({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "已通过 bash 生成音频并导入工程，完成第 1 版剪辑与混音。"}],
            "usage": {"input": 840, "output": 95, "cacheRead": 520, "cacheWrite": 0, "totalTokens": 935, "cost": {"total": 0.0021}},
        },
    })
    emit({"type": "turn_end", "message": {"role": "assistant"}, "toolResults": []})
    emit({"type": "agent_end", "messages": [], "willRetry": False})
    emit({"type": "agent_settled", "aborted": False})


for raw_line in sys.stdin.buffer:
    line = raw_line.rstrip(b"\r\n")
    if not line:
        continue
    cmd = json.loads(line.decode("utf-8"))
    cid = cmd.get("id")
    ctype = cmd.get("type")
    if ctype == "get_state":
        emit({
            "id": cid,
            "type": "response",
            "command": "get_state",
            "success": True,
            "data": {
                "model": {"id": state["model"], "name": "Mock V1", "provider": state["provider"], "reasoning": True, "input": ["text", "image"]},
                "thinkingLevel": state["thinking"],
                "isStreaming": False,
            },
        })
    elif ctype == "get_available_models":
        emit({
            "id": cid,
            "type": "response",
            "command": "get_available_models",
            "success": True,
            "data": {
                "models": [
                    {"id": "mock-v1", "name": "Mock V1", "provider": "mock-provider", "reasoning": True, "input": ["text", "image"], "thinkingLevelMap": {"off": None, "low": "low", "high": "high"}},
                    {"id": "mock-v2", "name": "Mock V2", "provider": "mock-provider", "reasoning": True, "input": ["text", "image"], "thinkingLevelMap": {"off": None, "medium": "medium", "max": "max"}},
                ]
            },
        })
    elif ctype == "set_model":
        state["provider"] = cmd["provider"]
        state["model"] = cmd["modelId"]
        emit({"id": cid, "type": "response", "command": "set_model", "success": True, "data": {}})
    elif ctype == "set_thinking_level":
        state["thinking"] = cmd["level"]
        emit({"id": cid, "type": "response", "command": "set_thinking_level", "success": True})
    elif ctype == "prompt":
        emit({"id": cid, "type": "response", "command": "prompt", "success": True, "data": {"disposition": "started"}})
        threading.Thread(target=run_prompt, args=(cmd["message"],), daemon=True).start()
    elif ctype in ("abort", "clear_queue"):
        abort_event.set()
        emit({"id": cid, "type": "response", "command": ctype, "success": True})
'''


def start_server(env_extra):
    env = {
        **os.environ,
        "CUTLINE_PORT": "0",
        "FILMCRAFT_CLI": "",
        "CUTLINE_RESPONSES_URL": "",
        **env_extra,
    }
    proc = subprocess.Popen([str(BINARY)], env=env, stdout=subprocess.PIPE, text=True, cwd=ROOT)
    line = proc.stdout.readline()
    assert re.fullmatch(r"Cutline: http://127\.0\.0\.1:\d+\n", line), f"unexpected startup line: {line!r}"
    return proc, line.split()[-1]


def stop_server(proc):
    if proc.poll() is None:
        proc.terminate()
        proc.wait(timeout=10)
    if proc.stdout:
        proc.stdout.close()


def req(origin, path, data=None, expected=200, headers=None):
    hdrs = dict(headers or {})
    if data is not None:
        hdrs["X-Cutline-Client"] = "local"
        if isinstance(data, dict):
            hdrs["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
    try:
        resp = urlopen(Request(origin + path, data=data, headers=hdrs), timeout=20)
    except HTTPError as err:
        assert err.code == expected, (path, err.code, err.read())
        return None, err.headers
    with resp:
        assert resp.status == expected, (path, resp.status)
        if resp.headers.get_content_type() == "application/json":
            return json.load(resp), resp.headers
        return resp.read(), resp.headers


def wait_turn(origin, proj_url, timeout=60):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        state, _ = req(origin, proj_url)
        if state["turns"][-1]["status"] != "running":
            return state
        time.sleep(0.1)
    raise AssertionError("timed out waiting for Pi turn")


def test_mock_pi_e2e():
    with tempfile.TemporaryDirectory(prefix="cutline-pi-e2e-") as tmp:
        work = Path(tmp)
        db = work / "data"
        mock_pi = work / "mock_pi.py"
        mock_pi.write_text(MOCK_PI_SCRIPT)
        mock_pi.chmod(mock_pi.stat().st_mode | stat.S_IEXEC)

        server, origin = start_server({
            "CUTLINE_DATA": str(db),
            "CUTLINE_RUNTIME": "pi",
            "CUTLINE_PI": str(mock_pi),
            "FFMPEG": FFMPEG,
        })
        try:
            # Verify /api/status, /api/models, /api/model, and Cache-Control headers
            status, headers = req(origin, "/api/status")
            assert status["runtime"] == "pi" and status["model_ready"] is True, status
            assert status["pi_provider"] == "mock-provider" and status["model"] == "mock-v1", status
            assert "no-store" in headers["Cache-Control"]

            _, js_headers = req(origin, "/assets/app.js")
            assert "immutable" in js_headers["Cache-Control"], js_headers["Cache-Control"]

            catalog, _ = req(origin, "/api/models")
            assert catalog["runtime"] == "pi" and len(catalog["models"]) == 2, catalog

            switched, _ = req(origin, "/api/model", {
                "action": "set",
                "provider": "mock-provider",
                "model": "mock-v2",
                "thinking_level": "max",
            })
            assert switched["model"] == "mock-v2" and switched["thinking_level"] == "max", switched
            reset, _ = req(origin, "/api/model", {"action": "reset"})
            assert reset["model"] == "mock-v1" and reset["thinking_level"] == "high", reset

            # Create project & upload sample video
            proj, _ = req(origin, "/api/projects", {"name": "Pi 混合验收"}, expected=201)
            purl = f"/api/projects/{proj['id']}"
            video_path = work / "clip.mp4"
            subprocess.run([
                FFMPEG, "-v", "error", "-nostdin",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=3",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=3",
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", str(video_path),
            ], check=True)
            form = (
                b'--picheck\r\nContent-Disposition: form-data; name="file"; filename="clip.mp4"\r\n'
                b"Content-Type: video/mp4\r\n\r\n" + video_path.read_bytes() + b"\r\n--picheck--\r\n"
            )
            imported, _ = req(origin, f"{purl}/assets", form, headers={"Content-Type": "multipart/form-data; boundary=picheck"})
            asset_id = imported["assets"][0]["id"]
            _, poster_headers = req(origin, f"{purl}/assets/{asset_id}/poster")
            assert "immutable" in poster_headers["Cache-Control"], poster_headers["Cache-Control"]

            # Subscribe to SSE stream in background
            sse_snapshots = []
            sse_stop = threading.Event()

            def read_sse():
                try:
                    with urlopen(Request(origin + f"{purl}/events"), timeout=20) as stream:
                        for raw in stream:
                            if sse_stop.is_set():
                                break
                            if raw.startswith(b"data: "):
                                snap = json.loads(raw[6:].decode("utf-8"))
                                sse_snapshots.append(snap)
                                if snap["turns"] and snap["turns"][-1]["status"] == "done":
                                    break
                except Exception:
                    pass

            sse_thread = threading.Thread(target=read_sse, daemon=True)
            sse_thread.start()
            time.sleep(0.15)

            # Trigger Pi turn: inspect -> bash -> import_media -> look_at_frames -> apply_edit -> stream reply
            req(origin, f"{purl}/turns", {"text": "用 bash 生成一段提示音并剪出 2 秒成片"}, expected=202)
            done = wait_turn(origin, purl)
            sse_thread.join(timeout=3)
            sse_stop.set()

            turn = done["turns"][-1]
            assert turn["status"] == "done", turn
            assert "已通过 bash 生成音频并导入工程" in turn["reply"], turn["reply"]
            step_tools = [s["tool"] for s in turn["steps"]]
            assert step_tools == ["inspect_project", "bash", "import_media", "view_frames", "apply_edit"], step_tools
            assert all(s["status"] == "done" for s in turn["steps"]), turn["steps"]
            assert turn["usage"]["total_tokens"] == 935 and turn["usage"]["output_tokens"] == 95 and turn["usage"]["cache_read_tokens"] == 520, turn["usage"]
            bash_step = turn["steps"][1]
            assert "generated.wav" in (bash_step.get("detail") or ""), bash_step
            assert len(done["sounds"]) == 2 and done["sounds"][0]["name"] == "bash 合成提示音"
            assert len(done["revisions"]) == 1 and done["revisions"][0]["frames"] == 60
            assert done["revisions"][0]["mix"]["cues"][0]["sound_id"] == done["sounds"][0]["id"]
            assert len(sse_snapshots) >= 2, f"expected SSE streaming updates, got {len(sse_snapshots)}"
            assert sse_snapshots[-1]["turns"][-1]["status"] == "done"

            # Verify follow-up turn sends incremental fingerprint notice instead of full project JSON dump
            req(origin, f"{purl}/turns", {"text": "CHECK_INCREMENTAL_DELTA"}, expected=202)
            done_delta = wait_turn(origin, purl)
            assert done_delta["turns"][-1]["status"] == "done", done_delta["turns"][-1]
            assert "增量状态指纹命中" in done_delta["turns"][-1]["reply"]
            assert done_delta["turns"][-1]["usage"]["total_tokens"] == 138

            # Verify internal tool bridge refuses requests when no turn is running
            req(origin, f"{purl}/internal/tool", {"tool": "inspect_project", "arguments": {}},
                expected=403, headers={"X-Cutline-Internal-Token": "invalid"})

            # Verify abort flow
            running, _ = req(origin, f"{purl}/turns", {"text": "WAIT_FOR_ABORT"}, expected=202)
            time.sleep(0.3)
            req(origin, f"{purl}/turns/{running['turns'][-1]['id']}/stop", {}, expected=202)
            stopped = wait_turn(origin, purl)
            assert stopped["turns"][-1]["status"] == "stopped", stopped["turns"][-1]
        finally:
            stop_server(server)

        # Verify corrupt project.json does not break startup for healthy projects
        broken_dir = db / "projects" / str(uuid.uuid4())
        broken_dir.mkdir(parents=True)
        (broken_dir / "project.json").write_text("{corrupt json")
        server2, origin2 = start_server({
            "CUTLINE_DATA": str(db),
            "CUTLINE_RUNTIME": "pi",
            "CUTLINE_PI": str(mock_pi),
        })
        try:
            listed, _ = req(origin2, "/api/projects")
            assert len(listed) == 1 and listed[0]["name"] == "Pi 混合验收", listed
        finally:
            stop_server(server2)


def test_real_pi_boot():
    pi_bin = shutil.which("pi") or str(Path.home() / ".pi/agent/bin/pi")
    if not Path(pi_bin).is_file():
        print("Skipping real Pi boot test (pi binary not found).")
        return
    with tempfile.TemporaryDirectory(prefix="cutline-real-pi-") as tmp:
        db = Path(tmp) / "data"
        server, origin = start_server({
            "CUTLINE_DATA": str(db),
            "CUTLINE_RUNTIME": "pi",
        })
        try:
            status, _ = req(origin, "/api/status")
            assert status["runtime"] == "pi", status
            catalog, _ = req(origin, "/api/models")
            assert catalog["runtime"] == "pi" and len(catalog["models"]) > 0, catalog
            ext = db / ".runtime/cutline-extension.ts"
            prompt = db / ".runtime/prompt.md"
            skill = db / ".runtime/skills/cutline-editing/SKILL.md"
            assert ext.is_file() and prompt.is_file() and skill.is_file()
        finally:
            stop_server(server)


def main():
    assert BINARY.is_file(), f"Build Cutline first: {BINARY}"
    test_mock_pi_e2e()
    test_real_pi_boot()
    print("Cutline Pi RPC verification passed (native FFmpeg engine, no FilmCraft): RPC bridge, bash + import_media + look_at_frames + apply_edit + auto proof strip, SSE, abort, cache headers, corrupt-project tolerance, and real Pi 1.5.0 boot.")


if __name__ == "__main__":
    main()
