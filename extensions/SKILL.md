---
name: cutline-editing
description: Practical workflows for inspecting video/audio footage with bash + ffmpeg/whisper and applying frame-accurate edits in Cutline.
---

# Cutline Footage Inspection & Editing Workflows

## 1. Speech / Dialogue Editing (口播与对白剪辑)
When the user asks to cut by spoken content (remove stumbles/retakes/pauses, keep a topic, or align B-roll to spoken lines):
1. Get the media file path and `frame_rate` (`num`/`den`) from the current project state or `inspect_project`.
2. Check available ASR tools in the shell (`bash` on macOS/Linux: `command -v whisper whisper-cli faster-whisper python3`; `powershell` on Windows: `Get-Command whisper, whisper-cli, faster-whisper, python -ErrorAction SilentlyContinue`).
3. Extract a 16 kHz mono WAV into `work/` if needed and run transcription with word- or segment-level timestamps saved to `work/transcript.json`.
4. Convert timestamps (seconds) to exact project frames:
   - `frame = round(seconds * rate.num / rate.den)`
   - Leave a small natural breath margin (typically 2-6 frames) around cuts so speech doesn't clip harshly; cross-check with `analyze_audio` (`quiet_ms`) if precision matters.
5. Verify visual cut boundaries with `look_at_frames`, then commit via `apply_edit` (`remove_range`, `keep_range`, or `append` sequence).

## 2. Fast Visual Overview of Long Clips (长素材全局扫片)
When a source clip is long and `suggested_sample_frames` alone aren't enough to decide pacing:
1. Generate a compact contact sheet in `work/sheet.jpg` with `ffmpeg` burning frame numbers or timestamps into each tile (e.g., 4x4 grid).
2. View `work/sheet.jpg` with `read` to understand the full visual arc in one glance.
3. Follow up with `look_at_frames` on the exact candidate frames around your chosen in/out points.

## 3. Creating or Preprocessing Media in Bash
If you generate or transform media in `work/` (e.g., TTS narration, noise reduction, music trimming, normalizing a rotated/VFR video, rendering a custom graphic):
1. Ensure videos are CFR MP4/MOV (`-pix_fmt yuv420p -c:v libx264 -c:a aac`) with `start_pts` starting at 0 and rotation baked in.
2. Call `import_media` with `kind: "video" | "sound" | "artwork"` and the path in `work/`.
3. Use the returned `asset_id` / `sound_id` / `image.id` in `apply_edit` or `create_cover`.
