---
name: cutline-editing
description: High-craft video editing workflows in Cutline combining storyboard scanning, speech transcription, non-destructive multi-track edits (B-roll, jump-cut punch-ins, captions, vertical reframe, transitions, sound design), and shell escape hatches.
---

# Cutline High-Craft Editing Playbook

## 1. Talking-Head / Vlog / Tutorial Editing (口播精剪)
1. Call `transcribe_audio(target="source", id=asset_id)` to obtain frame-aligned sentences and word timestamps (and `analyze_audio` for `quiet_ms` breath gaps).
2. Identify retakes, filler words, and dead air (> 500 ms pauses). Keep 3–5 frames of natural breath before/after speech so cuts feel crisp without clipping syllables.
3. Build the cut via `apply_edit` (`append` clean takes or `remove_range` bad segments).
4. **Hide jump cuts like a pro editor**: Alternate `scale: 1.0` and `scale: 1.12` (adjusted `focus_x`/`focus_y` on the speaker's eyes) across adjacent jump-cut clips!
5. **Generate readable captions**: Turn the kept transcript lines into concise `captions` (<= 16–20 CJK chars per card, `style: "subtitle"`, `highlight` key phrase) aligned to the new timeline frames.
6. **Add B-roll & visual hooks**: Place supporting footage or imported graphics on `overlays` (`mode: "full"` or `"pip"`, `fade_frames: 6`) while keeping V1 dialogue continuous underneath.
7. Review the automatic proof strip returned by `apply_edit` to verify framing and subtitle readability.

## 2. Reframing Landscape to Vertical Shorts (16:9 → 9:16)
1. Run `view_storyboard` to locate where the subject sits horizontally across each shot.
2. In `apply_edit`, set `canvas: "9:16"` and set `focus_x` (0 = left, 50 = center, 100 = right) per clip so the subject stays framed cleanly without black bars.
3. Add a bold opening hook (`captions` with `style: "title"`, `position: "center"` or `"top"`, first 2–3 seconds) and inspect the returned proof strip.

## 3. Music & SFX Rhythm Editing
1. Inspect picture cuts and dry audio loudness (`analyze_audio(target="original", id=revision_id)`).
2. Use `search_audio` + `collect_audio`, `synthesize_audio`, or `import_media` (for custom shell-generated audio).
3. Align riser/whoosh peaks to visual cuts with `at_ms = cut_ms - peak_offset_ms`, `sync_ms = peak_offset_ms`. Enable `duck_music: true` under dialogue.
4. Call `audition_mix` around critical transitions before committing with `apply_edit(operations=[], mix=...)`.

## 4. Shell Escape Hatch (When You Need Custom Media)
For TTS voiceovers, vocal separation, Manim/Matplotlib charts, or custom FFmpeg visual effects:
1. Generate the asset inside `work/` using `bash` (macOS/Linux) or `powershell` (Windows).
2. Register it with `import_media(kind="video"|"sound"|"artwork", path="...")`.
3. Place it non-destructively via `apply_edit` (`clips`, `overlays`, or `mix`).
