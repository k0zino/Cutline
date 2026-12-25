"""Local regression for caption targeting, timing, merge, scan failures and render reuse."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
from verify_studio import BINARY, FFMPEG, req, wait_turn


def main():
    with tempfile.TemporaryDirectory(prefix="cutline-captions-") as tmp:
        root = Path(tmp)
        src = root / "clips"
        src.mkdir()
        for name, frames in (("a", 810), ("b", 90)):
            subprocess.run([FFMPEG, "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                            "color=black:s=320x180:r=30000/1001", "-f", "lavfi", "-i",
                            "anullsrc=r=48000:cl=stereo", "-frames:v", str(frames), "-c:v",
                            "libx264", "-c:a", "aac", str(src / f"{name}.mp4")], check=True)
        (src / "broken.mp4").write_bytes(b"invalid")
        env = dict(os.environ, CUTLINE_DATA=str(root / "db"), CUTLINE_RUNTIME="responses",
                   CUTLINE_PORT="0", OPENAI_API_KEY="")
        with subprocess.Popen([str(BINARY)], env=env, stdout=subprocess.PIPE, text=True) as server:
            try:
                origin = server.stdout.readline().strip().split()[-1]
                state, _ = req(origin, "/api/projects", {}, 201)
                url = f"/api/projects/{state['id']}"
                folder = root / "db" / "projects" / state["id"]
                bound, _ = req(origin, url + "/workspace", {"action": "bind", "path": str(src)})
                assert "broken.mp4" in bound["summary"]["skipped_errors"][0], bound["summary"]
                a, b = bound["project"]["assets"]
                current = None

                def edit(action, **data):
                    nonlocal current
                    req(origin, url + "/edits", dict(expected_revision=current, action=action, **data), 202)
                    done = wait_turn(origin, url)
                    assert done["turns"][-1]["status"] == "done", done["turns"][-1]
                    current = done["current"]
                    return done["revisions"][-1]

                def movie(rev):
                    return folder / "revisions" / rev["id"] / "preview.mp4"

                for asset, count in ((a, 270), (b, 2)):
                    edit("append", selection=dict(asset_id=asset["id"], start_frame=0, end_frame=asset["frames"]))
                    segments = [dict(id=i + 1, text=f"TEST {i}", start_frame=i * 3 + 1, end_frame=i * 3 + 3,
                                     start_ms=i * 100 + 33, end_ms=i * 100 + 100) for i in range(count)]
                    (folder / "media" / (asset["id"] + ".transcript.json")).write_text(json.dumps(
                        dict(engine="test", duration_ms=count * 100, segments=segments)))
                first = edit("generate_captions", asset_id=a["id"])
                assert len(first["captions"]) == 270, len(first["captions"])
                merged = edit("generate_captions", asset_id=b["id"])
                assert len(merged["captions"]) == 272 and merged["captions"][:270] == first["captions"]
                assert merged["frames"] == 900
                srt, _ = req(origin, url + f"/versions/{current}/srt")
                assert srt.count(b"-->") == 272
                # Decode every frame. Two white-on-black caption frames, then one clear frame.
                pixels = subprocess.check_output([FFMPEG, "-v", "error", "-i", str(movie(merged)),
                    "-an", "-vf", "crop=320:64:0:116,format=gray", "-f", "rawvideo", "-"])
                stride = 320 * 64
                assert len(pixels) == 900 * stride
                mismatch = [i for i in range(900)
                            if (max(pixels[i*stride:(i+1)*stride]) > 110) != (i < 816 and i % 3 != 0)]
                assert not mismatch, (len(mismatch), mismatch[:20])
                c = merged["captions"][260]
                selected = dict(revision_id=current, caption_id=c["id"],
                                start_frame=c["start_frame"], end_frame=c["end_frame"])
                req(origin, url + "/edits", dict(expected_revision=current, action="remove_range",
                    selection=selected), 400)
                removed = edit("remove_caption", selection=selected)
                assert removed["frames"] == merged["frames"] and removed["clips"] == merged["clips"]
                assert len(removed["captions"]) == 271
                restored = edit("generate_captions", asset_id=a["id"])
                assert len(restored["captions"]) == 272
                assert movie(restored).read_bytes() == movie(merged).read_bytes()
                refreshed = edit("generate_captions", asset_id=b["id"], caption_mode="replace")
                assert refreshed["captions"][:270] == restored["captions"][:270]
                assert len(refreshed["captions"]) == 272
                rebuilt = edit("generate_captions", asset_id=b["id"], caption_mode="rebuild")
                assert len(rebuilt["captions"]) == 272
                excessive = [dict(start_frame=0, end_frame=1, text="limit")] * 4097
                req(origin, url + "/edits", dict(expected_revision=current, action="captions",
                    captions=excessive), 400)
                assert req(origin, url)[0]["current"] == current
                print("Caption checks passed, 272 captions, 900 NTSC frames. Shared output:",
                      movie(restored).samefile(movie(merged)))
            finally:
                server.terminate()
                server.wait(timeout=10)


if __name__ == "__main__":
    main()
