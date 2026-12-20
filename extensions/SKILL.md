---
name: cutline-editing
description: High-craft multi-track video editing workflows and `cutline` CLI reference (cover design, Openverse audio search, procedural SFX synthesis, audio analysis/audition, shell media import, SRT/FCPXML export).
---

# Cutline Playbook & On-Demand CLI

## 1. Fast Low-Token Talking-Head Editing
1. `transcribe_audio(id="a1")` → inspect `#1 [fS..fE] text` lines.
2. In ONE `apply_edit` call:
   - Keep good lines via `keep_segments: { asset_id: "a1", segments: [1, 3, 5], punch_in: true }` (or remove retakes via `cut_segments`, or cut dead air via `trim_silences: { min_quiet_ms: 450 }`), AND
   - Generate synced subtitles automatically via `auto_captions: { max_chars: 18, highlight_keywords: ["..."] }`.
3. Tweak individual caption typos or highlights later via `caption_ops: [{ op: "patch", id: "cap4", text: "..." }]` with `proof: "none"`.

## 2. Unlimited Multi-Track Composition & Reframing
- Scan shots once with `view_frames(id="a1")`. For `9:16` vertical shorts, set `canvas: "9:16"` and per-clip `focus_x` (`0..100`).
- Stack as many visual layers as needed with `overlay_ops`:
  - `track: 1` (Track 2): B-roll (`mode: "full"` or `"split_top"` / `"split_bottom"`),
  - `track: 2` (Track 3): reaction cam / screen PiP (`mode: "pip"`, `gain_db: 0` if its audio should play, or default `-96` muted),
  - `track: 3` (Track 4): chart / logo graphic (`source: { kind: "image", id: "img1" }`).

## 3. On-Demand `cutline` Shell CLI (Run via `bash` / `powershell` in `work/`)
- **Import custom generated media (TTS, Manim/Matplotlib, denoised stems)**:
  ```sh
  cutline import video intro.mp4 --name "动画片头"
  cutline import sound voiceover.wav --name "旁白"
  cutline import artwork chart.png --name "数据图"
  ```
- **Audio analysis, Openverse search, procedural SFX & trial mix**:
  ```sh
  cutline audio analyze original current
  cutline audio search "whoosh transition" --cc-by
  cutline audio collect <credit_uuid>
  cutline audio synth "soft-whoosh" '[{"wave":"noise","at_ms":0,"duration_ms":380,"attack_ms":140,"start_hz":280,"end_hz":2600,"gain_db":-6}]'
  cutline audio audition current '{"source_gain_db":0,"duck_music":true,"cues":[{"sound_id":"s1","role":"effect","at_ms":1860,"sync_ms":140,"duration_ms":380,"gain_db":-8}]}'
  ```
  Then commit cues via `apply_edit(cue_ops=[...], duck_music=true)`.
- **Editable cover design**:
  ```sh
  cutline cover bg 16:9 "cinematic dark desk studio lighting, clean negative space on left"
  cutline cover preview '{"background":{"kind":"timeline","id":"current","frame":30},"ratio":"16:9","title":"多轨精剪指南","subtitle":"更快 · 更准","position":6}' --out cover_check.jpg
  cutline cover create '{"background":{"kind":"timeline","id":"current","frame":30},"ratio":"16:9","title":"多轨精剪指南","subtitle":"更快 · 更准","position":6}'
  ```
- **Export SRT subtitles or FCPXML**:
  ```sh
  cutline export srt subtitles.srt
  cutline export fcpxml timeline.fcpxml
  ```
