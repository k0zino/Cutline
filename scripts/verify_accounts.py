#!/usr/bin/env python3
"""Isolated account and local Codex regression tests. No live model calls."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import uuid

from verify_pi import FFMPEG, req, start_server, stop_server, wait_turn


CODEX = r'''#!/usr/bin/env python3
import json, sys, os
from pathlib import Path
assert sys.argv[1:] == ["app-server","--listen","stdio://","--forced-login-method","chatgpt"]
assert not os.environ.get("OPENAI_API_KEY")
def send(**msg):
    print(json.dumps(msg),flush=True)
def read():
    return json.loads(input())
def reply(msg, **result):
    send(id=msg["id"], result=result)
def tool(i, name, **args):
    send(id=i, method="item/tool/call", params=dict(threadId="t", callId=str(i),tool=name,arguments=args))
    answer=read()
    assert answer["id"] == i
    return answer["result"]
reply(read(), userAgent="fixture")
assert read()["method"] == "initialized"
account=read()
assert account["method"] == "account/read" and not account["params"]["refreshToken"]
mode=(Path.home()/"mode").read_text()
reply(account,account=dict(type="apiKey" if mode=="key" else "chatgpt",email="private@example.invalid"))
if mode=="key": sys.exit()
msg=read()
if msg["method"] == "model/list":
    reply(msg,data=[dict(id="mock",displayName="Fixture",inputModalities=["text","image"],
        supportedReasoningEfforts=[dict(reasoningEffort="high")],isDefault=True),dict(id="hidden",hidden=True)])
    sys.exit()
p=msg["params"]
assert msg["method"]=="thread/start" and p["isolatedDynamicTools"] and p["sandbox"]=="read-only"
assert p["ephemeral"] and p["environments"]==[] and p["modelProvider"]=="openai"
assert "剪辑测试" not in json.dumps(p,ensure_ascii=False)
assert {t["name"] for t in p["dynamicTools"]} == {"inspect_project","view_frames","apply_edit","transcribe_audio"}
reply(msg,thread=dict(id="t",ephemeral=True),isolatedDynamicTools=mode!="legacy",modelProvider="openai",model="mock")
msg=read()
assert msg["method"]=="turn/start" and "剪辑测试" in msg["params"]["input"][0]["text"]
assert msg["params"]["effort"]=="high"
reply(msg,turn=dict(id="turn"))
if mode=="stop":
    (Path.home()/"turn-running").touch()
    input()
    sys.exit()
assert not tool(11,"bash",command="exit 0")["success"]
assert tool(12,"inspect_project")["success"]
frames=tool(13,"view_frames",target="source",id="a1",frames=[2])
assert frames["success"] and any(c["type"]=="inputImage" and c["imageUrl"].startswith("data:image/jpeg;base64,") for c in frames["contentItems"])
edit=tool(14,"apply_edit",expected_revision=None,operations=[dict(op="append",asset_id="a1",in_frame=0,out_frame=20)])
assert edit["success"],edit["contentItems"][0]["text"][:210]
send(method="item/agentMessage/delta",params=dict(threadId="t",itemId="x",delta="剪辑完成"))
send(method="item/completed",params=dict(threadId="t",item=dict(type="agentMessage",id="x",text="剪辑完成")))
send(method="turn/completed",params=dict(threadId="t",turn=dict(status="completed")))
'''

PI = r'''#!/usr/bin/env python3
import json,os,sys,time
from pathlib import Path
root=Path.home()
saved=root/"saved"
if sys.argv[1]=="auth":
    if sys.argv[2]=="check":
        assert "--credentials" not in sys.argv and "--no-refresh" in sys.argv
        print(json.dumps(dict(authType="api_key" if (root/"metered").exists() else "oauth")))
        sys.exit()
    assert sys.stdin.isatty() and sys.stdout.isatty()
    if sys.argv[2]=="logout":
        saved.unlink(missing_ok=True)
    else:
        provider=sys.argv[3]
        if provider=="google-ai-ultra":
            (root/"waiting").touch()
            time.sleep(45)
        if "--api-key" in sys.argv:
            assert all("test-secret" not in arg for arg in sys.argv)
            assert sys.stdin.buffer.read(12)==b"test-secret\r"
        print("not-for-the-client",flush=True)
        saved.write_text(provider)
    sys.exit()
provider=saved.read_text() if saved.exists() else None
model=dict(provider=provider or "unknown",id="test" if provider else "unknown",input=["text","image"])
for line in sys.stdin:
    msg=json.loads(line)
    data={"model":model} if msg["type"]=="get_state" else {"models":[model] if provider else []}
    print(json.dumps(dict(type="response",id=msg["id"],success=True,data=data)),flush=True)
'''


def executable(path, src):
    path.write_text(src)
    path.chmod(0o700)
    return str(path)


@contextmanager
def server(tmp, pi):
    env = {
        "HOME": str(tmp), "TMPDIR": str(tmp), "CUTLINE_DATA": str(tmp / "data"),
        "CUTLINE_CODEX": executable(tmp / "codex", CODEX), "CUTLINE_PI": pi,
        "PI_CODING_AGENT_DIR": str(tmp / "agent"), "PI_OFFLINE": "1",
    }
    proc, url = start_server(env, isolated=True)
    try:
        yield url
    finally:
        stop_server(proc)


def login(provider, **extra):
    return dict(action="login", id=str(uuid.uuid4()), provider=provider, **extra)


def test_accounts(tmp, pi, real=False):
    path = "/api/accounts"
    with server(tmp, pi) as url:
        assert not req(url, "/api/status")[0]["model_ready"]
        options = req(url, "/api/models")[0]["accounts"]
        assert options["codex"] and "openai" in options["browser"] and "google-ai-ultra" in options["browser"]
        req(url, path, login("--help"), 400)
        req(url, path, login("google-ai-ultra", key="test-secret"), 400)
        req(url, path, login("deepseek", key="!unexpected"), 400)
        req(url, path, login("deepseek", key="test-secret"), 403, {"Origin": "https://example.invalid"})
        if not real:
            waiting = login("google-ai-ultra")
            with ThreadPoolExecutor() as pool:
                result = pool.submit(req, url, path, waiting, 400)
                deadline = time.monotonic() + 6
                while not (tmp / "waiting").exists():
                    assert time.monotonic() < deadline
                    time.sleep(.05)
                req(url, path, login("openai"), 400)
                req(url, path, dict(action="cancel", id=str(uuid.uuid4())))
                assert not result.done()
                req(url, path, dict(action="cancel", id=waiting["id"]))
                result.result(timeout=3)
            catalog, _ = req(url, path, login("openai"))
            assert catalog["openai_auth"] == "oauth"
            req(url, path, login("openai", key="test-secret"), 400)
            req(url, "/api/model", dict(action="set", provider="openai", model="test"))
            (tmp / "metered").touch()
            project, _ = req(url, "/api/projects", {"name": "计费检查"}, 201)
            purl = "/api/projects/" + project["id"]
            req(url, purl + "/turns", {"text": "请勿切换到按量计费"}, 202)
            assert "登录方式已变化" in wait_turn(url, purl)["turns"][-1]["notice"]
            assert req(url, path, dict(action="refresh"))[0]["openai_auth"] == "api_key"
            assert not req(url, "/api/status")[0]["model_ready"]
    with server(tmp, pi) as url:
        if not real:
            assert req(url, "/api/models")[0]["openai_auth"] == "api_key"
            assert not req(url, "/api/status")[0]["model_ready"]
            req(url, path, dict(action="logout", provider="openai"))
        catalog, headers = req(url, path, login("deepseek", key="test-secret"))
        assert "no-store" in headers["Cache-Control"]
        assert "test-secret" not in str(catalog) and "not-for-the-client" not in str(catalog)
        model = catalog["models"][-1]
        assert model["provider"] == "deepseek"
        status, _ = req(url, "/api/model", dict(action="set", provider="deepseek", model=model["id"]))
        assert status["model_ready"]
    with server(tmp, pi) as url:
        assert req(url, "/api/status")[0]["model"] == model["id"]
        assert not req(url, path, dict(action="logout", provider="deepseek"))[0]["models"]
        assert not req(url, "/api/status")[0]["model_ready"]
        assert not (tmp / "data/model-choice.json").exists()


def test_codex(tmp, pi):
    mode = tmp / "mode"
    mode.write_text("key")
    with server(tmp, pi) as url:
        req(url, "/api/codex/models", {}, 400)
        mode.write_text("ok")
        models, _ = req(url, "/api/codex/models", {})
        assert len(models) == 1 and "private@" not in str(models)
        req(url, "/api/model", dict(action="codex", model="hidden"), 400)
        status, _ = req(url, "/api/model", dict(action="codex", model="mock", thinking_level="high"))
        assert status["runtime"] == "codex" and status["model_ready"]
    mode.write_text("key")
    (tmp / "saved").write_text("deepseek")
    with server(tmp, pi) as url:
        assert not req(url, "/api/status")[0]["model_ready"]
        assert req(url, "/api/models")[0]["provider"] == "deepseek"
    mode.write_text("ok")
    (tmp / "saved").unlink()
    with server(tmp, pi) as url:
        assert req(url, "/api/status")[0]["runtime"] == "codex"
        project, _ = req(url, "/api/projects", {"name":"样片"}, 201)
        path = "/api/projects/" + project["id"]
        video = tmp / "source.mp4"
        subprocess.run([FFMPEG, "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                        "-t", "1", "-c:v", "libx264", str(video)], check=True)
        form = (b'--cut\r\nContent-Disposition: form-data; name="file"; filename="source.mp4"\r\n'
                b"Content-Type: video/mp4\r\n\r\n" + video.read_bytes() + b"\r\n--cut--\r\n")
        req(url, path + "/assets", form, headers={"Content-Type":"multipart/form-data; boundary=cut"})
        for name in ("legacy", "stop", "ok"):
            mode.write_text(name)
            started, _ = req(url, path + "/turns", {"text":"剪辑测试"}, 202)
            if name == "stop":
                deadline = time.monotonic() + 6
                while not (tmp / "turn-running").exists():
                    assert time.monotonic() < deadline
                    time.sleep(.05)
                req(url, f"{path}/turns/{started['turns'][-1]['id']}/stop", {}, 202)
            turn = wait_turn(url, path)["turns"][-1]
            if name == "legacy":
                assert turn["status"] == "failed" and "隔离" in turn["notice"] and not turn["steps"], turn
            elif name == "stop":
                assert turn["status"] == "stopped" and not turn["steps"], turn
            else:
                assert turn["status"] == "done" and turn["reply"] == "剪辑完成" and turn["revision"], turn
                assert [step["status"] for step in turn["steps"]] == ["failed", "done", "done", "done"]
        assert req(url, "/api/model", dict(action="reset"))[0]["runtime"] == "pi"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        pi = executable(tmp / "pi", PI)
        test_accounts(tmp, pi)
        test_codex(tmp, pi)
    print("Account and Codex fixtures passed: isolation, cancel, secret handling, model restore, frames and edit.")
    real_pi = os.getenv("CUTLINE_PI") or shutil.which("pi")
    if real_pi:
        with tempfile.TemporaryDirectory() as directory:
            test_accounts(Path(directory), real_pi, real=True)
        print("Real Pi: disposable offline key, catalog, restart and logout passed.")
