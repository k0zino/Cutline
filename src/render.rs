//! Native cross-platform FFmpeg multi-track rendering engine, FCPXML 1.10 exporter, and SRT exporter.
//! Supports unlimited video/graphic tracks (zoom/focus/speed/audio gain/transitions/PiP/split-screen),
//! CJK RGBA caption overlays, de-clicked & crossfaded audio stems, and exact frame verification.
use std::{
    collections::{HashMap, HashSet},
    env,
    fmt::Write as _,
    path::Path,
    time::Duration,
};

use anyhow::Context;

use crate::{
    audio,
    filmcraft,
    media::{self, Engines, path_arg},
    process,
    project::{Caption, Clip, Overlay, OverlayMode, OverlaySource, Project, Revision, TransitionKind},
    store::Workspace,
    time::Rate,
};

mod captions;
mod reuse;
use captions::Layer;

const SINGLE_PASS_MAX_INPUTS: usize = 80;

pub async fn stage(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> anyhow::Result<tempfile::TempDir> {
    if let Some(parent) = project.current().filter(|parent| parent.visual_equals(revision)) {
        return audio::remix(engines, workspace, project, parent, revision).await;
    }

    // Optional legacy FilmCraft backend when explicitly opted in and timeline uses basic single-track only.
    if env::var("CUTLINE_ENGINE").ok().as_deref() == Some("filmcraft")
        && revision.overlays.is_empty()
        && revision.captions.is_empty()
        && revision.clips.iter().all(|c| !c.has_advanced_props())
    {
        return filmcraft::stage(engines, workspace, project, revision).await;
    }

    reuse::stage(engines, workspace, project, revision).await
}

async fn stage_ffmpeg(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> anyhow::Result<tempfile::TempDir> {
    let staged = tempfile::Builder::new()
        .prefix(".render-")
        .tempdir_in(workspace.dir.join("revisions"))?;
    let has_spine_audio = revision
        .clips
        .iter()
        .any(|c| c.gain_db > -95.9 && project.asset(c.asset_id).is_ok_and(|a| a.has_audio));
    let has_overlay_audio = revision.overlays.iter().any(|ov| ov.has_active_audio(project));
    let has_timeline_audio = has_spine_audio || has_overlay_audio;
    let movie = staged.path().join("preview.mp4");

    // Sort overlays deterministically by track (Z-order: track 1 first, higher tracks on top), then start_frame.
    let mut ordered_rev = revision.clone();
    ordered_rev.overlays.sort_by_key(|o| (o.track.max(1), o.start_frame, o.end_frame));

    let scratch = tempfile::Builder::new().prefix("cards-").tempdir_in(staged.path())?;
    let caption_files = captions::prepare(&ordered_rev, scratch.path()).await?;

    let total_inputs = ordered_rev.clips.len() + ordered_rev.overlays.len() + caption_files.len();
    if total_inputs <= SINGLE_PASS_MAX_INPUTS {
        // Fast single-pass render (zero intermediate re-encoding).
        render_single_pass(
            engines,
            workspace,
            project,
            &ordered_rev,
            has_spine_audio,
            has_timeline_audio,
            &caption_files,
            staged.path(),
            &movie,
        )
        .await?;
    } else {
        // Chunked render for very large timelines (up to 256 clips + 128 multi-track overlays + timed caption layers).
        let base_video = staged.path().join("v1-base.mp4");
        render_v1_chunked(engines, workspace, project, &ordered_rev, has_spine_audio, staged.path(), &base_video).await?;
        if ordered_rev.overlays.is_empty() && caption_files.is_empty() {
            tokio::fs::rename(&base_video, &movie).await?;
        } else {
            composite_layers(
                engines,
                workspace,
                project,
                &ordered_rev,
                has_spine_audio,
                has_timeline_audio,
                &base_video,
                &caption_files,
                staged.path(),
                &movie,
            )
            .await?;
            let _ = tokio::fs::remove_file(&base_video).await;
        }
    }

    drop(scratch);

    audio::finish_movie(engines, workspace, project, &ordered_rev, staged.path()).await?;
    let needs_audio = has_timeline_audio || !ordered_rev.mix.cues.is_empty();
    media::verify_export(engines, &movie, &ordered_rev, needs_audio).await?;

    let poster = media::extract(engines, &movie, staged.path(), &[0], ordered_rev.rate).await?.remove(0);
    tokio::fs::write(staged.path().join("poster.jpg"), poster).await?;
    Ok(staged)
}

#[allow(clippy::too_many_arguments)]
async fn render_single_pass(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_spine_audio: bool,
    has_timeline_audio: bool,
    captions: &[Layer],
    staged_dir: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-nostdin".into(),
    ];
    let mut graph = String::new();
    let mut next_input = 0usize;

    let (v_out, a_spine) = build_v1_graph(
        workspace,
        project,
        &revision.clips,
        revision.width,
        revision.height,
        revision.rate,
        revision.frames,
        has_spine_audio,
        &mut args,
        &mut graph,
        &mut next_input,
    )?;

    let (final_v, ov_audio_labels) = append_overlays_and_captions(
        workspace,
        project,
        revision,
        &v_out,
        captions,
        &mut args,
        &mut graph,
        &mut next_input,
    )?;

    let final_a = combine_timeline_audio(revision.rate, revision.frames, a_spine, ov_audio_labels, &mut graph);

    args.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        final_v,
    ]);
    if let Some(a_label) = final_a {
        args.extend(["-map".into(), a_label]);
    }
    append_encode_args(&mut args, revision.rate, has_timeline_audio, 20, output)?;
    let _ = staged_dir;
    process::run(&engines.ffmpeg, args, Duration::from_secs(600)).await?;
    Ok(())
}

async fn render_v1_chunked(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_spine_audio: bool,
    staged_dir: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    const CHUNK: usize = 24;
    if revision.clips.len() <= CHUNK {
        let mut spine_only = revision.clone();
        spine_only.overlays.clear();
        spine_only.captions.clear();
        return render_single_pass(
            engines, workspace, project, &spine_only, has_spine_audio, has_spine_audio, &[], staged_dir, output,
        )
        .await;
    }
    let mut chunk_files = Vec::new();
    let mut list_text = String::new();
    for (ci, chunk) in revision.clips.chunks(CHUNK).enumerate() {
        let chunk_frames: i64 = chunk.iter().map(Clip::duration).sum();
        let chunk_path = staged_dir.join(format!("chunk-{ci:03}.mp4"));
        let mut args = vec![
            "-hide_banner".to_string(),
            "-v".into(),
            "error".into(),
            "-y".into(),
            "-nostdin".into(),
        ];
        let mut graph = String::new();
        let mut next_input = 0usize;
        let (v_out, a_out) = build_v1_graph(
            workspace,
            project,
            chunk,
            revision.width,
            revision.height,
            revision.rate,
            chunk_frames,
            has_spine_audio,
            &mut args,
            &mut graph,
            &mut next_input,
        )?;
        args.extend([
            "-filter_complex".into(),
            graph,
            "-map".into(),
            v_out,
        ]);
        if let Some(a_label) = a_out {
            args.extend(["-map".into(), a_label]);
        }
        append_encode_args(&mut args, revision.rate, has_spine_audio, 16, &chunk_path)?;
        process::run(&engines.ffmpeg, args, Duration::from_secs(600)).await?;
        let escaped = path_arg(&chunk_path)?.replace('\\', "/").replace('\'', "'\\''");
        let _ = writeln!(list_text, "file '{escaped}'");
        chunk_files.push(chunk_path);
    }

    let concat_list = staged_dir.join("concat.txt");
    tokio::fs::write(&concat_list, &list_text).await?;
    let mut args = vec![
        "-hide_banner".to_string(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-nostdin".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        path_arg(&concat_list)?.to_owned(),
        "-c".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        path_arg(output)?.to_owned(),
    ];
    let res = process::run(&engines.ffmpeg, &mut args, Duration::from_secs(120)).await;
    let _ = tokio::fs::remove_file(&concat_list).await;
    for f in chunk_files {
        let _ = tokio::fs::remove_file(f).await;
    }
    res?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn composite_layers(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_base_audio: bool,
    _has_timeline_audio: bool,
    base_video: &Path,
    captions: &[Layer],
    staged_dir: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    const BATCH: usize = 64;
    let mut current_in = base_video.to_path_buf();
    let mut current_has_audio = has_base_audio;
    let mut temp_files = Vec::new();

    for (bi, ov_batch) in revision.overlays.chunks(BATCH).enumerate() {
        let is_last = captions.is_empty() && (bi + 1) * BATCH >= revision.overlays.len();
        let next_out = if is_last {
            output.to_path_buf()
        } else {
            let p = staged_dir.join(format!("ov-pass-{bi:03}.mp4"));
            temp_files.push(p.clone());
            p
        };
        let mut temp_rev = revision.clone();
        temp_rev.overlays = ov_batch.to_vec();
        let batch_has_ov_audio = temp_rev.overlays.iter().any(|ov| ov.has_active_audio(project));
        let next_has_audio = current_has_audio || batch_has_ov_audio;
        let crf = if is_last { 20 } else { 15 };
        run_layer_pass(
            engines, workspace, project, &temp_rev, current_has_audio, next_has_audio, crf,
            &current_in, &[], staged_dir, &next_out,
        ).await?;
        current_in = next_out;
        current_has_audio = next_has_audio;
    }

    for (bi, cap_batch) in captions.chunks(BATCH).enumerate() {
        let is_last = (bi + 1) * BATCH >= captions.len();
        let next_out = if is_last {
            output.to_path_buf()
        } else {
            let p = staged_dir.join(format!("cap-pass-{bi:03}.mp4"));
            temp_files.push(p.clone());
            p
        };
        let mut temp_rev = revision.clone();
        temp_rev.overlays.clear();
        let crf = if is_last { 20 } else { 15 };
        run_layer_pass(
            engines, workspace, project, &temp_rev, current_has_audio, current_has_audio, crf,
            &current_in, cap_batch, staged_dir, &next_out,
        ).await?;
        current_in = next_out;
    }

    for f in temp_files {
        let _ = tokio::fs::remove_file(f).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_layer_pass(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    input_has_audio: bool,
    output_has_audio: bool,
    crf: u8,
    input_video: &Path,
    captions: &[Layer],
    staged_dir: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-nostdin".into(),
        "-i".into(),
        path_arg(input_video)?.to_owned(),
    ];
    let mut graph = String::new();
    let mut next_input = 1usize;
    let (final_v, ov_audio_labels) = append_overlays_and_captions(
        workspace,
        project,
        revision,
        "[0:v]",
        captions,
        &mut args,
        &mut graph,
        &mut next_input,
    )?;

    let need_audio_graph = !ov_audio_labels.is_empty();
    let mapped_audio = if need_audio_graph {
        let base_a = if input_has_audio {
            let total_samples = (revision.frames as f64 / revision.rate.native_fps() * 48000.0).round() as i64;
            let _ = writeln!(
                graph,
                "[0:a:0]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,apad=whole_len={total_samples},atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[ain0];"
            );
            Some("[ain0]".into())
        } else {
            None
        };
        combine_timeline_audio(revision.rate, revision.frames, base_a, ov_audio_labels, &mut graph)
    } else {
        None
    };

    let _ = staged_dir;
    args.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        final_v,
    ]);
    if let Some(a_label) = mapped_audio {
        args.extend([
            "-map".into(), a_label,
            "-c:a".into(), "aac".into(), "-b:a".into(), "192k".into(), "-ar".into(), "48000".into(), "-ac".into(), "2".into(),
        ]);
    } else if input_has_audio && output_has_audio {
        args.extend(["-map".into(), "0:a:0".into(), "-c:a".into(), "copy".into()]);
    } else {
        args.push("-an".into());
    }
    args.extend([
        "-c:v".into(), "libx264".into(), "-preset".into(), "veryfast".into(), "-crf".into(), crf.to_string(),
        "-pix_fmt".into(), "yuv420p".into(),
        "-r".into(), format!("{}/{}", revision.rate.num, revision.rate.den),
        "-movflags".into(), "+faststart".into(),
        path_arg(output)?.to_owned(),
    ]);
    process::run(&engines.ffmpeg, args, Duration::from_secs(600)).await?;
    Ok(())
}

fn combine_timeline_audio(
    rate: Rate,
    total_frames: i64,
    spine_a: Option<String>,
    ov_audio_labels: Vec<String>,
    graph: &mut String,
) -> Option<String> {
    if ov_audio_labels.is_empty() {
        return spine_a;
    }
    let total_samples = (total_frames as f64 / rate.native_fps() * 48000.0).round() as i64;
    let mut inputs = Vec::new();
    if let Some(sp) = spine_a {
        inputs.push(sp);
    }
    inputs.extend(ov_audio_labels);
    if inputs.len() == 1 {
        let only = inputs.remove(0);
        let _ = writeln!(
            graph,
            "{only}apad=whole_len={total_samples},atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[atotal];"
        );
        return Some("[atotal]".into());
    }
    let joined = inputs.join("");
    let _ = writeln!(
        graph,
        "{joined}amix=inputs={}:duration=longest:normalize=0,alimiter=limit=0.95:level=0,apad=whole_len={total_samples},atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[atotal];",
        inputs.len()
    );
    Some("[atotal]".into())
}

#[allow(clippy::too_many_arguments)]
fn build_v1_graph(
    workspace: &Workspace,
    project: &Project,
    clips: &[Clip],
    canvas_w: u32,
    canvas_h: u32,
    rate: Rate,
    total_frames: i64,
    has_spine_audio: bool,
    args: &mut Vec<String>,
    graph: &mut String,
    next_input: &mut usize,
) -> anyhow::Result<(String, Option<String>)> {
    let fps = rate.native_fps();
    let mut v_labels = Vec::with_capacity(clips.len());
    let mut a_labels = Vec::with_capacity(clips.len());

    // Pre-calculate extra handle frames needed when the NEXT clip uses a cross-transition (dissolve/wipe/slide).
    let mut extra_tail = vec![0i64; clips.len()];
    for i in 1..clips.len() {
        if let Some(tr) = clips[i].transition_in
            && tr.kind != TransitionKind::Fade
        {
            let max_d = clips[i - 1].duration().min(clips[i].duration()).max(1);
            extra_tail[i - 1] = tr.duration_frames.min(max_d);
        }
    }
    let mut audio_xhandle_samples = vec![0i64; clips.len()];

    for (i, clip) in clips.iter().enumerate() {
        let asset = project.asset(clip.asset_id)?;
        let src_path = workspace.source_path(asset);
        let in_idx = *next_input;
        *next_input += 1;

        let handle = extra_tail[i];
        let real_handle = if handle > 0 && (clip.speed - 1.0).abs() < 1e-4 && clip.out_frame + handle <= asset.frames {
            handle
        } else {
            0
        };
        let pad_handle = handle - real_handle;
        let fetch_out = clip.out_frame + real_handle;
        let out_frames = clip.duration() + handle;

        let in_sec = clip.in_frame as f64 / fps;
        let use_seek = clip.in_frame > rate.max_frames(15);
        if use_seek {
            let seek = (in_sec - 1.5).max(0.0);
            args.extend(["-ss".into(), format!("{seek:.3}"), "-copyts".into()]);
        }
        args.extend(["-i".into(), path_arg(&src_path)?.to_owned()]);

        let mut vchain = if use_seek {
            format!(
                "[{in_idx}:v:0]fps={}/{}:round=up,select='between(pts\\,{}\\,{})',setpts=N/({}/{})/TB",
                rate.num, rate.den, clip.in_frame, fetch_out - 1, rate.num, rate.den
            )
        } else {
            format!(
                "[{in_idx}:v:0]fps={}/{}:start_time=0:round=up,trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS",
                rate.num, rate.den, clip.in_frame, fetch_out
            )
        };

        if (clip.speed - 1.0).abs() >= 1e-4 {
            let _ = write!(
                vchain,
                ",setpts=(PTS-STARTPTS)/{:.6},fps={}/{},tpad=stop_mode=clone:stop=4,trim=end_frame={},setpts=PTS-STARTPTS",
                clip.speed, rate.num, rate.den, clip.duration()
            );
        }
        if pad_handle > 0 {
            let _ = write!(vchain, ",tpad=stop_mode=clone:stop={pad_handle}");
        }
        let _ = write!(vchain, ",trim=end_frame={out_frames},setpts=PTS-STARTPTS");

        let (cw, ch, cx, cy) = cover_crop_box(asset.width, asset.height, canvas_w, canvas_h, clip.scale, clip.focus_x, clip.focus_y);
        if cw != asset.width || ch != asset.height {
            let _ = write!(vchain, ",crop={cw}:{ch}:{cx}:{cy}");
        }
        let _ = write!(vchain, ",scale={canvas_w}:{canvas_h}:flags=lanczos,setsar=1,format=yuv420p,settb=AVTB");

        if let Some(tr) = clip.transition_in
            && tr.kind == TransitionKind::Fade
        {
            let d_sec = tr.duration_frames.min(clip.duration()) as f64 / fps;
            let _ = write!(vchain, ",fade=t=in:st=0:d={d_sec:.6}");
        }
        if i + 1 < clips.len()
            && let Some(next_tr) = clips[i + 1].transition_in
            && next_tr.kind == TransitionKind::Fade
        {
            let half = (next_tr.duration_frames / 2).max(1).min(clip.duration());
            let d_sec = half as f64 / fps;
            let st_sec = (clip.duration() - half) as f64 / fps;
            let _ = write!(vchain, ",fade=t=out:st={st_sec:.6}:d={d_sec:.6}");
        }

        let v_label = format!("[v{i}]");
        let _ = writeln!(graph, "{vchain}{v_label};");
        v_labels.push(v_label);

        if has_spine_audio {
            let base_samples = (clip.duration() as f64 / fps * 48000.0).round() as i64;
            let xfade_samples = if handle > 0 {
                (handle as f64 / fps * 48000.0).round() as i64
            } else {
                0
            };
            audio_xhandle_samples[i] = xfade_samples;
            let out_samples = base_samples + xfade_samples;
            let a_label = format!("[a{i}]");
            if asset.has_audio && clip.gain_db > -95.9 {
                let start_s = clip.in_frame as f64 / fps;
                let end_s = (clip.out_frame + real_handle) as f64 / fps;
                let mut achain = format!(
                    "[{in_idx}:a:0]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,atrim=start={start_s:.9}:end={end_s:.9},asetpts=PTS-STARTPTS"
                );
                if (clip.speed - 1.0).abs() >= 1e-4 {
                    append_atempo(&mut achain, clip.speed);
                }
                if clip.gain_db.abs() >= 1e-4 {
                    let _ = write!(achain, ",volume={}dB", clip.gain_db);
                }
                let _ = write!(
                    achain,
                    ",apad=whole_len={out_samples},atrim=end_sample={out_samples},asetpts=PTS-STARTPTS"
                );

                // Audio fade-in: match explicit Fade transition, otherwise 8 ms de-click micro-fade on cuts.
                if let Some(tr) = clip.transition_in
                    && tr.kind == TransitionKind::Fade
                {
                    let fade_s = ((tr.duration_frames.min(clip.duration()) as f64 / fps * 48000.0).round() as i64)
                        .clamp(1, out_samples);
                    let _ = write!(achain, ",afade=t=in:ns={fade_s}");
                } else if i > 0 && out_samples > 1200 {
                    let _ = write!(achain, ",afade=t=in:ns=384");
                }

                // Audio fade-out: match next clip's Fade transition, otherwise 8 ms de-click when hard-cutting.
                if i + 1 < clips.len() {
                    if let Some(next_tr) = clips[i + 1].transition_in
                        && next_tr.kind == TransitionKind::Fade
                    {
                        let half = (next_tr.duration_frames / 2).max(1).min(clip.duration());
                        let fade_s = ((half as f64 / fps * 48000.0).round() as i64).clamp(1, out_samples);
                        let ss = (out_samples - fade_s).max(0);
                        let _ = write!(achain, ",afade=t=out:ss={ss}:ns={fade_s}");
                    } else if xfade_samples == 0 && out_samples > 1200 {
                        let _ = write!(achain, ",afade=t=out:ss={}:ns=384", out_samples - 384);
                    }
                }

                let _ = writeln!(graph, "{achain}{a_label};");
            } else {
                let _ = writeln!(
                    graph,
                    "anullsrc=r=48000:cl=stereo,atrim=end_sample={out_samples},asetpts=PTS-STARTPTS{a_label};"
                );
            }
            a_labels.push(a_label);
        }
    }

    let has_xfade = extra_tail.iter().any(|&h| h > 0);
    let final_v = if v_labels.len() == 1 {
        v_labels.remove(0)
    } else if !has_xfade {
        let joined = v_labels.join("");
        let _ = writeln!(
            graph,
            "{joined}concat=n={}:v=1:a=0,fps={}/{},trim=end_frame={total_frames},setpts=PTS-STARTPTS[vbase];",
            clips.len(), rate.num, rate.den
        );
        "[vbase]".into()
    } else {
        let mut acc_label = v_labels[0].clone();
        let mut acc_frames = clips[0].duration();
        for i in 1..clips.len() {
            let next_label = format!("[vx{i}]");
            let handle = extra_tail[i - 1];
            if handle > 0
                && let Some(tr) = clips[i].transition_in
            {
                let xname = match tr.kind {
                    TransitionKind::Fade | TransitionKind::Dissolve => "fade",
                    TransitionKind::WipeLeft => "wipeleft",
                    TransitionKind::WipeRight => "wiperight",
                    TransitionKind::SlideUp => "slideup",
                };
                let offset = acc_frames as f64 / fps;
                let dur = handle as f64 / fps;
                let _ = writeln!(
                    graph,
                    "{acc_label}{}xfade=transition={xname}:duration={dur:.6}:offset={offset:.6},settb=AVTB{next_label};",
                    v_labels[i]
                );
            } else {
                let _ = writeln!(
                    graph,
                    "{acc_label}{}concat=n=2:v=1:a=0,fps={}/{},settb=AVTB{next_label};",
                    v_labels[i], rate.num, rate.den
                );
            }
            acc_frames += clips[i].duration();
            acc_label = next_label;
        }
        let _ = writeln!(
            graph,
            "{acc_label}fps={}/{},trim=end_frame={total_frames},setpts=PTS-STARTPTS[vbase];",
            rate.num, rate.den
        );
        "[vbase]".into()
    };

    let final_a = if has_spine_audio {
        let total_samples = (total_frames as f64 / fps * 48000.0).round() as i64;
        if a_labels.len() == 1 {
            let only = a_labels.remove(0);
            let _ = writeln!(
                graph,
                "{only}atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[abase];"
            );
            Some("[abase]".into())
        } else if !has_xfade {
            let joined = a_labels.join("");
            let _ = writeln!(
                graph,
                "{joined}concat=n={}:v=0:a=1,atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[abase];",
                a_labels.len()
            );
            Some("[abase]".into())
        } else {
            let mut acc_a = a_labels[0].clone();
            for i in 1..a_labels.len() {
                let next_a = format!("[ax{i}]");
                let xsamples = audio_xhandle_samples[i - 1];
                if xsamples > 0 {
                    let _ = writeln!(
                        graph,
                        "{acc_a}{}acrossfade=ns={xsamples}:c1=tri:c2=tri{next_a};",
                        a_labels[i]
                    );
                } else {
                    let _ = writeln!(
                        graph,
                        "{acc_a}{}concat=n=2:v=0:a=1{next_a};",
                        a_labels[i]
                    );
                }
                acc_a = next_a;
            }
            let _ = writeln!(
                graph,
                "{acc_a}apad=whole_len={total_samples},atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[abase];"
            );
            Some("[abase]".into())
        }
    } else {
        None
    };

    Ok((final_v, final_a))
}

#[allow(clippy::too_many_arguments)]
fn append_overlays_and_captions(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    base_v: &str,
    captions: &[Layer],
    args: &mut Vec<String>,
    graph: &mut String,
    next_input: &mut usize,
) -> anyhow::Result<(String, Vec<String>)> {
    let fps = revision.rate.native_fps();
    let (cw, ch) = (revision.width, revision.height);
    let mut current = base_v.to_owned();
    let mut ov_audio_labels = Vec::new();

    for (idx, ov) in revision.overlays.iter().enumerate() {
        let in_idx = *next_input;
        *next_input += 1;
        let len_frames = ov.end_frame - ov.start_frame;
        let src_needed = ov.required_source_frames();
        let t0 = ov.start_frame as f64 / fps;
        let dur_sec = len_frames as f64 / fps;

        let (src_w, src_h, mut ov_chain) = match &ov.source {
            OverlaySource::Asset { id, in_frame } => {
                let asset = project.asset(*id)?;
                let path = workspace.source_path(asset);
                let in_sec = *in_frame as f64 / fps;
                let use_seek = *in_frame > revision.rate.max_frames(15);
                if use_seek {
                    let seek = (in_sec - 1.5).max(0.0);
                    args.extend(["-ss".into(), format!("{seek:.3}"), "-copyts".into()]);
                }
                args.extend(["-i".into(), path_arg(&path)?.to_owned()]);
                let mut chain = if use_seek {
                    format!(
                        "[{in_idx}:v:0]fps={}/{}:round=up,select='between(pts\\,{}\\,{})',setpts=N/({}/{})/TB",
                        revision.rate.num, revision.rate.den, in_frame, in_frame + src_needed - 1, revision.rate.num, revision.rate.den
                    )
                } else {
                    format!(
                        "[{in_idx}:v:0]fps={}/{}:start_time=0:round=up,trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS",
                        revision.rate.num, revision.rate.den, in_frame, in_frame + src_needed
                    )
                };
                if (ov.speed - 1.0).abs() >= 1e-4 {
                    let _ = write!(
                        chain,
                        ",setpts=(PTS-STARTPTS)/{:.6},fps={}/{},tpad=stop_mode=clone:stop=4,trim=end_frame={len_frames},setpts=PTS-STARTPTS",
                        ov.speed, revision.rate.num, revision.rate.den
                    );
                }

                // Upper-track audio: mix in when gain_db > -96 and source has audio!
                if asset.has_audio && ov.gain_db > -95.9 {
                    let out_samples = (len_frames as f64 / fps * 48000.0).round() as i64;
                    let delay_samples = (ov.start_frame as f64 / fps * 48000.0).round() as i64;
                    let start_s = *in_frame as f64 / fps;
                    let end_s = (*in_frame + src_needed) as f64 / fps;
                    let mut achain = format!(
                        "[{in_idx}:a:0]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,atrim=start={start_s:.9}:end={end_s:.9},asetpts=PTS-STARTPTS"
                    );
                    if (ov.speed - 1.0).abs() >= 1e-4 {
                        append_atempo(&mut achain, ov.speed);
                    }
                    if ov.gain_db.abs() >= 1e-4 {
                        let _ = write!(achain, ",volume={}dB", ov.gain_db);
                    }
                    let _ = write!(
                        achain,
                        ",apad=whole_len={out_samples},atrim=end_sample={out_samples},asetpts=PTS-STARTPTS"
                    );
                    let fade_s = if ov.fade_frames > 0 {
                        ((ov.fade_frames as f64 / fps * 48000.0).round() as i64).clamp(1, out_samples / 2)
                    } else if out_samples > 1200 {
                        384
                    } else {
                        0
                    };
                    if fade_s > 0 {
                        let _ = write!(
                            achain,
                            ",afade=t=in:ns={fade_s},afade=t=out:ss={}:ns={fade_s}",
                            (out_samples - fade_s).max(0)
                        );
                    }
                    if delay_samples > 0 {
                        let _ = write!(achain, ",adelay={delay_samples}S:all=1");
                    }
                    let aov_label = format!("[aov{idx}]");
                    let _ = writeln!(graph, "{achain}{aov_label};");
                    ov_audio_labels.push(aov_label);
                }
                (asset.width, asset.height, chain)
            }
            OverlaySource::Image { id } => {
                let art = project.artwork.iter().find(|a| a.id == *id).context("找不到叠画底图")?;
                let path = workspace.dir.join("artwork").join(format!("{id}.jpg"));
                args.extend([
                    "-loop".into(), "1".into(),
                    "-t".into(), format!("{dur_sec:.6}"),
                    "-i".into(), path_arg(&path)?.to_owned(),
                ]);
                let chain = format!(
                    "[{in_idx}:v:0]fps={}/{},trim=end_frame={len_frames},setpts=PTS-STARTPTS",
                    revision.rate.num, revision.rate.den
                );
                (art.width, art.height, chain)
            }
        };

        let (box_w, box_h, ox, oy) = overlay_rect(ov, src_w, src_h, cw, ch);
        let (crop_w, crop_h, crop_x, crop_y) = cover_crop_box(src_w, src_h, box_w, box_h, ov.scale, ov.focus_x, ov.focus_y);
        if crop_w != src_w || crop_h != src_h {
            let _ = write!(ov_chain, ",crop={crop_w}:{crop_h}:{crop_x}:{crop_y}");
        }
        let _ = write!(ov_chain, ",scale={box_w}:{box_h}:flags=lanczos,setsar=1");

        if ov.opacity < 100 || ov.fade_frames > 0 {
            let _ = write!(ov_chain, ",format=rgba");
            if ov.opacity < 100 {
                let _ = write!(ov_chain, ",colorchannelmixer=aa={:.3}", f32::from(ov.opacity) / 100.0);
            }
            if ov.fade_frames > 0 {
                let fsec = ov.fade_frames as f64 / fps;
                let fout_st = ((len_frames - ov.fade_frames) as f64 / fps).max(0.0);
                let _ = write!(ov_chain, ",fade=t=in:st=0:d={fsec:.6}:alpha=1,fade=t=out:st={fout_st:.6}:d={fsec:.6}:alpha=1");
            }
        }
        let _ = write!(ov_chain, ",setpts=PTS+{t0:.6}/TB");
        let ov_label = format!("[ov{idx}]");
        let out_label = format!("[vov{idx}]");
        let _ = writeln!(graph, "{ov_chain}{ov_label};");
        let _ = writeln!(
            graph,
            "{current}{ov_label}overlay=x={ox}:y={oy}:enable='between(n,{},{})':eof_action=pass{out_label};",
            ov.start_frame, ov.end_frame - 1
        );
        current = out_label;
    }

    for (idx, Layer { path, x, y, start_frame, end_frame, sequence }) in captions.iter().enumerate() {
        let in_idx = *next_input;
        *next_input += 1;
        if *sequence {
            args.extend(["-f".into(), "concat".into(), "-safe".into(), "0".into(),
                "-protocol_whitelist".into(), "file".into()]);
        }
        args.extend(["-threads".into(), "1".into(), "-i".into(), path_arg(path)?.to_owned()]);
        let out_label = format!("[vcap{idx}]");
        let _ = writeln!(
            graph,
            "{current}[{in_idx}:v:0]overlay=x={x}:y={y}:enable='between(n,{},{})'{out_label};",
            start_frame, end_frame - 1
        );
        current = out_label;
    }

    if !revision.overlays.is_empty() || !captions.is_empty() {
        let _ = writeln!(graph, "{current}format=yuv420p[vfinal];");
        current = "[vfinal]".into();
    }
    Ok((current, ov_audio_labels))
}

fn append_encode_args(
    args: &mut Vec<String>,
    rate: Rate,
    has_audio: bool,
    crf: u8,
    output: &Path,
) -> anyhow::Result<()> {
    args.extend([
        "-c:v".into(), "libx264".into(),
        "-preset".into(), "veryfast".into(),
        "-crf".into(), crf.to_string(),
        "-pix_fmt".into(), "yuv420p".into(),
        "-r".into(), format!("{}/{}", rate.num, rate.den),
    ]);
    if has_audio {
        args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into(), "-ar".into(), "48000".into(), "-ac".into(), "2".into()]);
    } else {
        args.push("-an".into());
    }
    args.extend(["-movflags".into(), "+faststart".into(), path_arg(output)?.to_owned()]);
    Ok(())
}

fn append_atempo(chain: &mut String, mut speed: f32) {
    while speed > 2.0 {
        chain.push_str(",atempo=2.0");
        speed /= 2.0;
    }
    while speed < 0.5 {
        chain.push_str(",atempo=0.5");
        speed /= 0.5;
    }
    let _ = write!(chain, ",atempo={speed:.6}");
}

fn cover_crop_box(sw: u32, sh: u32, tw: u32, th: u32, zoom: f32, focus_x: u8, focus_y: u8) -> (u32, u32, u32, u32) {
    let scale = (sw as f64 / tw as f64).min(sh as f64 / th as f64) / f64::from(zoom.max(1.0));
    let mut cw = (tw as f64 * scale).round().clamp(2.0, sw as f64) as u32;
    let mut ch = (th as f64 * scale).round().clamp(2.0, sh as f64) as u32;
    if cw > 2 { cw -= cw % 2; }
    if ch > 2 { ch -= ch % 2; }
    let cx = sw.saturating_sub(cw) * u32::from(focus_x) / 100;
    let cy = sh.saturating_sub(ch) * u32::from(focus_y) / 100;
    (cw, ch, cx, cy)
}

fn overlay_rect(ov: &Overlay, src_w: u32, src_h: u32, cw: u32, ch: u32) -> (u32, u32, u32, u32) {
    let even = |v: u32| (v.max(2)) - (v.max(2) % 2);
    match ov.mode {
        OverlayMode::Full => (cw, ch, 0, 0),
        OverlayMode::SplitLeft => (even(cw / 2), ch, 0, 0),
        OverlayMode::SplitRight => {
            let half = even(cw / 2);
            (half, ch, cw.saturating_sub(half), 0)
        }
        OverlayMode::SplitTop => (cw, even(ch / 2), 0, 0),
        OverlayMode::SplitBottom => {
            let half = even(ch / 2);
            (cw, half, 0, ch.saturating_sub(half))
        }
        OverlayMode::Pip => {
            let bw = even((cw * u32::from(ov.width_pct) / 100).clamp(16, cw));
            let bh = even(((u64::from(bw) * u64::from(src_h)) / u64::from(src_w.max(1))) as u32).min(ch);
            let ox = cw.saturating_sub(bw) * u32::from(ov.x) / 100;
            let oy = ch.saturating_sub(bh) * u32::from(ov.y) / 100;
            (bw, bh, ox, oy)
        }
    }
}

fn gcd_i128(a: i128, b: i128) -> i128 {
    let mut a = a.unsigned_abs();
    let mut b = b.unsigned_abs();
    while b != 0 {
        let rem = a % b;
        a = b;
        b = rem;
    }
    i128::try_from(a.max(1)).unwrap_or(i128::MAX)
}

fn rational_frames_time_checked(num_frames: i128, den_frames: i128, rate: Rate) -> Option<String> {
    if den_frames <= 0 || rate.num == 0 || rate.den == 0 {
        return None;
    }
    if num_frames == 0 {
        return Some("0s".to_owned());
    }
    if num_frames % den_frames == 0 {
        let frames = num_frames / den_frames;
        let numerator = frames.checked_mul(i128::from(rate.den))?;
        return Some(format!("{numerator}/{}s", rate.num));
    }
    let mut num = num_frames.checked_mul(i128::from(rate.den))?;
    let mut den = den_frames.checked_mul(i128::from(rate.num))?;
    if den < 0 {
        num = num.checked_neg()?;
        den = den.checked_neg()?;
    }
    let g = gcd_i128(num, den);
    num /= g;
    den /= g;
    if den == 1 { Some(format!("{num}s")) } else { Some(format!("{num}/{den}s")) }
}

/// Format a rational frame count as an exact FCPXML rational time.
/// Integer frame counts keep the existing `frames/fps s` spelling; fractional
/// frame counts (for example a retimed source in-point) are reduced exactly.
fn rational_frames_time(num_frames: i128, den_frames: i128, rate: Rate) -> String {
    rational_frames_time_checked(num_frames, den_frames, rate).unwrap_or_else(|| "0s".to_owned())
}

fn rational_seconds_time(num: i128, den: i128) -> String {
    if num == 0 || den == 0 {
        return "0s".to_owned();
    }
    let mut num = num;
    let mut den = den;
    if den < 0 {
        let Some(neg_num) = num.checked_neg() else { return "0s".to_owned(); };
        let Some(neg_den) = den.checked_neg() else { return "0s".to_owned(); };
        num = neg_num;
        den = neg_den;
    }
    let g = gcd_i128(num, den);
    num /= g;
    den /= g;
    if den == 1 { format!("{num}s") } else { format!("{num}/{den}s") }
}

fn frames_time(frames: i128, rate: Rate) -> String {
    match frames.checked_mul(i128::from(rate.den)) {
        Some(numerator) => format!("{numerator}/{}s", rate.num),
        None => rational_frames_time(frames, 1, rate),
    }
}

/// FCPXML retime mapping for a clip whose local timeline and duration index
/// the retimed clock. `start` is `source_in / effective_speed`, and the
/// `timeMap` is anchored at the media origin (`0s -> 0s`) and ends at the
/// exact source out-point, so the visible range `[start, start+duration]`
/// maps to `[source_in, source_out]` without boundary drift.
fn speed_time_map(
    source_in: i64,
    source_out: i64,
    timeline_duration: i128,
    rate: Rate,
) -> Option<(String, String)> {
    if source_in < 0
        || source_out <= source_in
        || timeline_duration <= 0
        || rate.num == 0
        || rate.den == 0
    {
        return None;
    }
    let source_span = i128::from(source_out) - i128::from(source_in);
    let start_num = i128::from(source_in).checked_mul(timeline_duration)?;
    let end_num = i128::from(source_out).checked_mul(timeline_duration)?;
    let start_time = rational_frames_time_checked(start_num, source_span, rate)?;
    let end_time = rational_frames_time_checked(end_num, source_span, rate)?;
    let end_value_num = i128::from(source_out).checked_mul(i128::from(rate.den))?;
    let end_value = format!("{end_value_num}/{}s", rate.num);
    let time_map = format!(
        "<timeMap><timept time=\"0s\" value=\"0s\" interp=\"linear\"/><timept time=\"{end_time}\" value=\"{end_value}\" interp=\"linear\"/></timeMap>"
    );
    Some((start_time, time_map))
}

// The project validator only accepts speeds in 0.25..=4.0; rejecting values
// outside that finite positive range also keeps malformed revisions from
// producing saturated/absurd durations or time maps.
fn export_speed_supported(speed: f32) -> bool {
    speed.is_finite() && (0.25..=4.0).contains(&speed)
}

fn retimed_duration(span: i128, speed: f32) -> Option<i128> {
    if span <= 0 || !export_speed_supported(speed) {
        return None;
    }
    let duration = if (speed - 1.0).abs() < 1e-4 {
        span
    } else {
        let value = (span as f64 / f64::from(speed)).round();
        if !value.is_finite() || value < 0.0 || value > i64::MAX as f64 {
            return None;
        }
        (value as i128).max(1)
    };
    (duration > 0 && duration <= i128::from(i64::MAX)).then_some(duration)
}

fn clip_duration_checked(clip: &Clip) -> Option<i128> {
    if clip.in_frame < 0 || clip.out_frame <= clip.in_frame {
        return None;
    }
    let span = i128::from(clip.out_frame) - i128::from(clip.in_frame);
    retimed_duration(span, clip.speed)
}

fn overlay_duration_checked(ov: &Overlay) -> Option<i128> {
    if ov.start_frame < 0 || ov.end_frame <= ov.start_frame || !export_speed_supported(ov.speed) {
        return None;
    }
    let duration = i128::from(ov.end_frame) - i128::from(ov.start_frame);
    (duration > 0 && duration <= i128::from(i64::MAX)).then_some(duration)
}

fn overlay_required_source_frames(ov: &Overlay, duration: i128) -> Option<i128> {
    if duration <= 0 || !export_speed_supported(ov.speed) {
        return None;
    }
    let needed = if (ov.speed - 1.0).abs() < 1e-4 {
        duration
    } else {
        let value = (duration as f64 * f64::from(ov.speed)).round();
        if !value.is_finite() || value < 0.0 || value > i64::MAX as f64 {
            return None;
        }
        (value as i128).max(1)
    };
    (needed > 0 && needed <= i128::from(i64::MAX)).then_some(needed)
}

struct ClipEmit<'a> {
    clip: &'a Clip,
    original_index: usize,
    start: i128,
    end: i128,
    duration: i128,
    start_time: String,
    speed_map: Option<String>,
}

enum SlotBody<'a> {
    Clip(ClipEmit<'a>),
    Gap,
}

struct SpineSlot<'a> {
    start: i128,
    end: i128,
    body: SlotBody<'a>,
}

struct OverlayEmit<'a> {
    ov: &'a Overlay,
    slot_index: usize,
    anchor_offset: i128,
    duration: i128,
    start_time: Option<String>,
    speed_map: Option<String>,
}

struct CaptionEmit<'a> {
    caption: &'a Caption,
    caption_index: usize,
    slot_index: usize,
    anchor_offset: i128,
    duration: i128,
}

struct CueEmit<'a> {
    cue: &'a audio::Cue,
    lane_index: usize,
    slot_index: usize,
    offset: String,
}

fn plan_clip<'a>(
    clip: &'a Clip,
    original_index: usize,
    project: &Project,
    rate: Rate,
) -> Option<ClipEmit<'a>> {
    if clip.start_frame < 0 || project.asset(clip.asset_id).is_err() {
        return None;
    }
    let duration = clip_duration_checked(clip)?;
    let (start_time, speed_map) = if (clip.speed - 1.0).abs() < 1e-4 {
        (frames_time(i128::from(clip.in_frame), rate), None)
    } else {
        let (start, time_map) = speed_time_map(clip.in_frame, clip.out_frame, duration, rate)?;
        (start, Some(time_map))
    };
    let start = i128::from(clip.start_frame);
    let end = start.checked_add(duration)?;
    Some(ClipEmit { clip, original_index, start, end, duration, start_time, speed_map })
}

fn push_gap_slot<'a>(slots: &mut Vec<SpineSlot<'a>>, start: i128, end: i128) {
    if start >= end {
        return;
    }
    if let Some(last) = slots.last_mut()
        && matches!(last.body, SlotBody::Gap)
        && last.end == start
    {
        last.end = end;
        return;
    }
    slots.push(SpineSlot { start, end, body: SlotBody::Gap });
}

fn build_spine_slots<'a>(revision: &'a Revision, project: &Project, rate: Rate) -> Vec<SpineSlot<'a>> {
    enum Entry<'a> {
        Clip(ClipEmit<'a>),
        MissingInterval { start: i128, end: i128 },
    }
    let mut entries: Vec<(i128, u8, usize, Entry<'a>)> = Vec::new();
    for (index, clip) in revision.clips.iter().enumerate() {
        if let Some(emit) = plan_clip(clip, index, project, rate) {
            entries.push((emit.start, 0, index, Entry::Clip(emit)));
            continue;
        }
        // A clip whose asset is missing still occupies its original timeline
        // interval. Invalid source ranges or invalid speeds have no reliable
        // duration to reserve; neighboring gaps and the sequence tail cover
        // whatever part of the timeline they leave uncovered.
        if clip.start_frame >= 0 && project.asset(clip.asset_id).is_err() {
            if let Some(duration) = clip_duration_checked(clip) {
                let start = i128::from(clip.start_frame);
                if let Some(end) = start.checked_add(duration) {
                    entries.push((start, 1, index, Entry::MissingInterval { start, end }));
                }
            }
        }
    }
    if !entries.iter().any(|(_, _, _, entry)| matches!(entry, Entry::Clip(_))) {
        return Vec::new();
    }
    entries.sort_by_key(|(start, priority, order, _)| (*start, *priority, *order));
    let mut slots = Vec::new();
    let mut cursor = 0i128;
    for (_, _, _, entry) in entries {
        match entry {
            Entry::Clip(emit) => {
                if emit.start > cursor {
                    push_gap_slot(&mut slots, cursor, emit.start);
                }
                let end = emit.end;
                slots.push(SpineSlot { start: emit.start, end, body: SlotBody::Clip(emit) });
                if end > cursor {
                    cursor = end;
                }
            }
            Entry::MissingInterval { start, end } => {
                if end <= cursor {
                    continue;
                }
                if start > cursor {
                    push_gap_slot(&mut slots, cursor, start);
                }
                let gap_start = start.max(cursor);
                push_gap_slot(&mut slots, gap_start, end);
                if end > cursor {
                    cursor = end;
                }
            }
        }
    }
    if revision.frames > 0 {
        let timeline_end = i128::from(revision.frames);
        if timeline_end > cursor {
            push_gap_slot(&mut slots, cursor, timeline_end);
        }
    }
    slots
}

fn anchor_slot_index(slots: &[SpineSlot], target_frame: i64) -> Option<(usize, i128)> {
    if slots.is_empty() || target_frame < 0 {
        return None;
    }
    let target = i128::from(target_frame);
    if let Some((index, slot)) = slots
        .iter()
        .enumerate()
        .find(|(_, slot)| slot.start <= target && target < slot.end)
    {
        return Some((index, target - slot.start));
    }
    // Targets beyond the covered timeline keep their exact absolute time by
    // extending past the last preceding slot instead of clamping to offset 0.
    slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.start <= target)
        .max_by_key(|(_, slot)| slot.start)
        .map(|(index, slot)| (index, target - slot.start))
}

fn anchor_slot_cue(slots: &[SpineSlot], at_ms: u32, rate: Rate) -> Option<(usize, String)> {
    if slots.is_empty() || rate.num == 0 || rate.den == 0 {
        return None;
    }
    let target = i128::from(at_ms) * i128::from(rate.num);
    let scale = i128::from(1000) * i128::from(rate.den);
    let scaled_start = |slot: &SpineSlot| slot.start.checked_mul(scale);
    let scaled_end = |slot: &SpineSlot| slot.end.checked_mul(scale);
    let (index, slot) = slots
        .iter()
        .enumerate()
        .find(|(_, slot)| {
            matches!(
                (scaled_start(slot), scaled_end(slot)),
                (Some(start), Some(end)) if start <= target && target < end
            )
        })
        .or_else(|| {
            slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| scaled_start(slot).is_some_and(|start| start <= target))
                .max_by_key(|(_, slot)| slot.start)
        })?;
    let offset = if slot.start == 0 {
        format!("{at_ms}/1000s")
    } else {
        let Some(start_scaled) = scaled_start(slot) else {
            return Some((index, "0s".to_owned()));
        };
        let relative_ms = target - start_scaled;
        if relative_ms <= 0 {
            "0s".to_owned()
        } else {
            rational_seconds_time(relative_ms, i128::from(1000) * i128::from(rate.num))
        }
    };
    Some((index, offset))
}

/// Export a Cutline revision to SubRip (`.srt`) timed subtitles.
pub fn export_srt(revision: &Revision) -> String {
    let fps = revision.rate.native_fps();
    let fmt_ts = |frame: i64| -> String {
        let total_ms = ((frame.max(0) as f64 / fps) * 1000.0).round() as u64;
        let ms = total_ms % 1000;
        let s = (total_ms / 1000) % 60;
        let m = (total_ms / 60_000) % 60;
        let h = total_ms / 3_600_000;
        format!("{h:02}:{m:02}:{s:02},{ms:03}")
    };
    let mut srt = String::new();
    for (idx, cap) in revision.captions.iter().enumerate() {
        let _ = writeln!(srt, "{}", idx + 1);
        let _ = writeln!(srt, "{} --> {}", fmt_ts(cap.start_frame), fmt_ts(cap.end_frame));
        let _ = writeln!(srt, "{}\n", cap.text.trim());
    }
    srt
}

/// Export a Cutline revision to FCPXML 1.10 (with valid text-style-def, multi-track video/image lanes,
/// speed retiming, and sound mix lanes) for DaVinci Resolve and Final Cut Pro.
pub fn export_fcpxml(workspace: &Workspace, project: &Project, revision: &Revision) -> String {
    let rate = revision.rate;
    let frame_dur = format!("{}/{}s", rate.den, rate.num);
    let ms_time = |ms: u32| format!("{ms}/1000s");
    let mut xml = String::new();
    let _ = writeln!(xml, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    let _ = writeln!(xml, "<!DOCTYPE fcpxml>");
    let _ = writeln!(xml, "<fcpxml version=\"1.10\">");
    let _ = writeln!(xml, "  <resources>");
    let _ = writeln!(
        xml,
        "    <format id=\"r1\" name=\"CutlineFormat\" frameDuration=\"{frame_dur}\" width=\"{}\" height=\"{}\"/>",
        revision.width, revision.height
    );

    // Unified spine slots: valid asset clips plus gaps covering missing media
    // intervals, leading/inter-clip holes, and the tail up to revision.frames.
    let slots = build_spine_slots(revision, project, rate);

    let mut overlay_emits: Vec<OverlayEmit> = Vec::new();
    for ov in &revision.overlays {
        let Some(duration) = overlay_duration_checked(ov) else { continue };
        let Some((slot_index, anchor_offset)) = anchor_slot_index(&slots, ov.start_frame) else { continue };
        match &ov.source {
            OverlaySource::Asset { id, in_frame } => {
                if *in_frame < 0 || project.asset(*id).is_err() {
                    continue;
                }
                let (start_time, speed_map) = if (ov.speed - 1.0).abs() < 1e-4 {
                    (frames_time(i128::from(*in_frame), rate), None)
                } else {
                    let Some(needed) = overlay_required_source_frames(ov, duration) else { continue };
                    let Some(source_out) = i128::from(*in_frame).checked_add(needed) else { continue };
                    let Ok(source_out) = i64::try_from(source_out) else { continue };
                    let Some((start, time_map)) = speed_time_map(*in_frame, source_out, duration, rate) else {
                        continue;
                    };
                    (start, Some(time_map))
                };
                overlay_emits.push(OverlayEmit {
                    ov,
                    slot_index,
                    anchor_offset,
                    duration,
                    start_time: Some(start_time),
                    speed_map,
                });
            }
            OverlaySource::Image { id } => {
                if !project.artwork.iter().any(|art| art.id == *id) {
                    continue;
                }
                overlay_emits.push(OverlayEmit {
                    ov,
                    slot_index,
                    anchor_offset,
                    duration,
                    start_time: None,
                    speed_map: None,
                });
            }
        }
    }

    let mut caption_emits: Vec<CaptionEmit> = Vec::new();
    for (caption_index, caption) in revision.captions.iter().enumerate() {
        if caption.start_frame < 0 || caption.end_frame <= caption.start_frame {
            continue;
        }
        let duration = i128::from(caption.end_frame) - i128::from(caption.start_frame);
        if duration <= 0 || duration > i128::from(i64::MAX) {
            continue;
        }
        let Some((slot_index, anchor_offset)) = anchor_slot_index(&slots, caption.start_frame) else {
            continue;
        };
        caption_emits.push(CaptionEmit { caption, caption_index, slot_index, anchor_offset, duration });
    }

    let cue_candidates: Vec<Option<(usize, String)>> = revision
        .mix
        .cues
        .iter()
        .map(|cue| anchor_slot_cue(&slots, cue.at_ms, rate))
        .collect();

    // Only emit media that the exported timeline actually references.
    let mut used_asset_ids = HashSet::new();
    for slot in &slots {
        if let SlotBody::Clip(emit) = &slot.body {
            used_asset_ids.insert(emit.clip.asset_id);
        }
    }
    for emit in &overlay_emits {
        if let OverlaySource::Asset { id, .. } = &emit.ov.source {
            used_asset_ids.insert(*id);
        }
    }
    let mut used_art_ids = HashSet::new();
    for emit in &overlay_emits {
        if let OverlaySource::Image { id } = &emit.ov.source {
            used_art_ids.insert(*id);
        }
    }
    let mut used_sound_ids = HashSet::new();
    for (cue, anchor) in revision.mix.cues.iter().zip(cue_candidates.iter()) {
        if anchor.is_some() && project.sound(cue.sound_id).is_ok() {
            used_sound_ids.insert(cue.sound_id);
        }
    }
    let has_emitted_titles = !caption_emits.is_empty();
    if has_emitted_titles {
        let _ = writeln!(
            xml,
            "    <effect id=\"r_title\" name=\"Basic Title\" uid=\".../Titles.localized/Bumper:Opener.localized/Basic Title.localized/Basic Title.moti\"/>"
        );
    }

    let mut asset_refs = HashMap::new();
    let mut art_refs = HashMap::new();
    let mut sound_refs = HashMap::new();
    // Deduplicate within each media category. Repeated references and different
    // project entries that resolve to the same file reuse that category's
    // resource/format, while a video, artwork or sound pointing at the same
    // physical path must keep their distinct resource semantics.
    let mut asset_bindings: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut art_bindings: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut sound_bindings: HashMap<String, String> = HashMap::new();
    let mut res_id = 2usize;

    // Asset has no source-frame-rate field, so source formats carry Asset
    // width/height but inherit the sequence frameDuration for now.
    for asset in &project.assets {
        if !used_asset_ids.contains(&asset.id) {
            continue;
        }
        let path = workspace.source_path(asset);
        let uri = file_uri(&path);
        if let Some((rid, _)) = asset_bindings.get(&uri) {
            asset_refs.insert(asset.id, rid.clone());
            continue;
        }
        let width = if asset.width > 0 { asset.width } else { revision.width };
        let height = if asset.height > 0 { asset.height } else { revision.height };
        let format_id = format!("r{res_id}");
        res_id += 1;
        let _ = writeln!(
            xml,
            "    <format id=\"{format_id}\" name=\"SourceFormat-{format_id}\" frameDuration=\"{frame_dur}\" width=\"{width}\" height=\"{height}\"/>"
        );
        let rid = format!("r{res_id}");
        res_id += 1;
        let _ = writeln!(
            xml,
            "    <asset id=\"{rid}\" name=\"{}\" start=\"0s\" duration=\"{}\" hasVideo=\"1\" hasAudio=\"{}\" format=\"{format_id}\">",
            xml_escape(&asset.name),
            frames_time(i128::from(asset.frames), rate),
            if asset.has_audio { 1 } else { 0 }
        );
        let _ = writeln!(xml, "      <media-rep kind=\"original-media\" src=\"{}\"/>", xml_escape(&uri));
        let _ = writeln!(xml, "    </asset>");
        asset_bindings.insert(uri, (rid.clone(), Some(format_id)));
        asset_refs.insert(asset.id, rid);
    }

    for art in &project.artwork {
        if !used_art_ids.contains(&art.id) {
            continue;
        }
        let path = workspace.dir.join("artwork").join(format!("{}.jpg", art.id));
        let uri = file_uri(&path);
        if let Some((rid, _)) = art_bindings.get(&uri) {
            art_refs.insert(art.id, rid.clone());
            continue;
        }
        let width = if art.width > 0 { art.width } else { revision.width };
        let height = if art.height > 0 { art.height } else { revision.height };
        let format_id = format!("r{res_id}");
        res_id += 1;
        let _ = writeln!(
            xml,
            "    <format id=\"{format_id}\" name=\"ImageFormat-{format_id}\" frameDuration=\"{frame_dur}\" width=\"{width}\" height=\"{height}\"/>"
        );
        let rid = format!("r{res_id}");
        res_id += 1;
        let _ = writeln!(
            xml,
            "    <asset id=\"{rid}\" name=\"{}\" start=\"0s\" duration=\"0s\" hasVideo=\"1\" hasAudio=\"0\" format=\"{format_id}\">",
            xml_escape(&art.name)
        );
        let _ = writeln!(xml, "      <media-rep kind=\"original-media\" src=\"{}\"/>", xml_escape(&uri));
        let _ = writeln!(xml, "    </asset>");
        art_bindings.insert(uri, (rid.clone(), Some(format_id)));
        art_refs.insert(art.id, rid);
    }

    for sound in &project.sounds {
        if !used_sound_ids.contains(&sound.id) {
            continue;
        }
        let path = workspace.sound_path(sound.id);
        let uri = file_uri(&path);
        if let Some(rid) = sound_bindings.get(&uri) {
            sound_refs.insert(sound.id, rid.clone());
            continue;
        }
        let rid = format!("r{res_id}");
        res_id += 1;
        let _ = writeln!(
            xml,
            "    <asset id=\"{rid}\" name=\"{}\" start=\"0s\" duration=\"{}\" hasVideo=\"0\" hasAudio=\"1\">",
            xml_escape(&sound.name),
            ms_time(sound.analysis.duration_ms)
        );
        let _ = writeln!(xml, "      <media-rep kind=\"original-media\" src=\"{}\"/>", xml_escape(&uri));
        let _ = writeln!(xml, "    </asset>");
        sound_bindings.insert(uri, rid.clone());
        sound_refs.insert(sound.id, rid);
    }

    let _ = writeln!(xml, "  </resources>");
    let _ = writeln!(xml, "  <library>");
    let _ = writeln!(xml, "    <event name=\"{}\">", xml_escape(&project.name));
    let _ = writeln!(xml, "      <project name=\"{} v{}\">", xml_escape(&project.name), revision.number);
    let _ = writeln!(
        xml,
        "        <sequence format=\"r1\" duration=\"{}\" tcStart=\"0s\" tcFormat=\"NDF\">",
        frames_time(i128::from(revision.frames), rate)
    );
    let _ = writeln!(xml, "          <spine>");

    let max_ov_track = overlay_emits
        .iter()
        .map(|emit| emit.ov.track.max(1))
        .max()
        .unwrap_or(0);
    let caption_lane = max_ov_track + 1;

    let mut cue_emits: Vec<CueEmit> = Vec::new();
    for (cue, anchor) in revision.mix.cues.iter().zip(cue_candidates.into_iter()) {
        let Some((slot_index, offset)) = anchor else { continue };
        if !sound_refs.contains_key(&cue.sound_id) {
            continue;
        }
        let lane_index = cue_emits.len();
        cue_emits.push(CueEmit { cue, lane_index, slot_index, offset });
    }

    let mut gap_index = 0usize;
    for (slot_index, slot) in slots.iter().enumerate() {
        let is_gap = match &slot.body {
            SlotBody::Clip(emit) => {
                let Some(rid) = asset_refs.get(&emit.clip.asset_id) else { continue };
                let clip = emit.clip;
                let name = project.asset(clip.asset_id).map(|a| a.name.as_str()).unwrap_or("Clip");
                let _ = writeln!(
                    xml,
                    "            <asset-clip ref=\"{rid}\" name=\"{} #{}\" offset=\"{}\" start=\"{}\" duration=\"{}\">",
                    xml_escape(name),
                    emit.original_index + 1,
                    frames_time(slot.start, rate),
                    emit.start_time,
                    frames_time(emit.duration, rate)
                );
                // DTD timing-params (timeMap) must precede intrinsic-params.
                if let Some(time_map) = &emit.speed_map {
                    let _ = writeln!(xml, "              {time_map}");
                }
                if (clip.scale - 1.0).abs() >= 1e-4 {
                    let _ = writeln!(
                        xml,
                        "              <adjust-transform scale=\"{:.3} {:.3}\"/>",
                        clip.scale, clip.scale
                    );
                }
                if clip.gain_db.abs() >= 1e-4 {
                    let _ = writeln!(xml, "              <adjust-volume amount=\"{:.1}dB\"/>", clip.gain_db);
                }
                false
            }
            SlotBody::Gap => {
                gap_index += 1;
                let _ = writeln!(
                    xml,
                    "            <gap name=\"Gap {gap_index}\" offset=\"{}\" duration=\"{}\">",
                    frames_time(slot.start, rate),
                    frames_time(slot.end - slot.start, rate)
                );
                true
            }
        };

        // Anchored items use offsets relative to their containing slot
        // (asset clip or gap); full duration is kept across slot/cut boundaries.
        for emit in overlay_emits.iter().filter(|emit| emit.slot_index == slot_index) {
            let ov = emit.ov;
            let anchor_offset = frames_time(emit.anchor_offset, rate);
            let ov_dur = frames_time(emit.duration, rate);
            let lane = ov.track.max(1);
            match &ov.source {
                OverlaySource::Asset { id, .. } => {
                    if let Some(ov_ref) = asset_refs.get(id) {
                        let ov_name = project.asset(*id).map(|a| a.name.as_str()).unwrap_or("TrackClip");
                        let ov_start_time = emit.start_time.as_deref().unwrap_or("0s");
                        let _ = writeln!(
                            xml,
                            "              <asset-clip ref=\"{ov_ref}\" lane=\"{lane}\" name=\"{}\" offset=\"{anchor_offset}\" start=\"{ov_start_time}\" duration=\"{ov_dur}\">",
                            xml_escape(ov_name)
                        );
                        if let Some(time_map) = &emit.speed_map {
                            let _ = writeln!(xml, "                {time_map}");
                        }
                        if ov.mode == OverlayMode::Pip {
                            let s = f32::from(ov.width_pct) / 100.0;
                            let _ = writeln!(xml, "                <adjust-transform scale=\"{s:.3} {s:.3}\"/>");
                        }
                        if ov.gain_db <= -95.9 {
                            let _ = writeln!(xml, "                <adjust-volume amount=\"-96dB\"/>");
                        } else if ov.gain_db.abs() >= 1e-4 {
                            let _ = writeln!(xml, "                <adjust-volume amount=\"{:.1}dB\"/>", ov.gain_db);
                        }
                        let _ = writeln!(xml, "              </asset-clip>");
                    }
                }
                OverlaySource::Image { id } => {
                    if let Some(img_ref) = art_refs.get(id) {
                        let _ = writeln!(
                            xml,
                            "              <video ref=\"{img_ref}\" lane=\"{lane}\" name=\"Graphic\" offset=\"{anchor_offset}\" duration=\"{ov_dur}\"/>"
                        );
                    }
                }
            }
        }

        // Editable captions stay titles on the shared caption lane.
        for emit in caption_emits.iter().filter(|emit| emit.slot_index == slot_index) {
            let cap = emit.caption;
            let ci = emit.caption_index;
            let ts_id = format!("ts{}", ci + 1);
            let _ = writeln!(
                xml,
                "              <title ref=\"r_title\" lane=\"{caption_lane}\" name=\"Caption {}\" offset=\"{}\" duration=\"{}\">",
                ci + 1,
                frames_time(emit.anchor_offset, rate),
                frames_time(emit.duration, rate),
            );
            let _ = writeln!(
                xml,
                "                <text><text-style ref=\"{ts_id}\">{}</text-style></text>",
                xml_escape(&cap.text)
            );
            let _ = writeln!(
                xml,
                "                <text-style-def id=\"{ts_id}\"><text-style font=\"PingFang SC\" fontSize=\"48\" fontColor=\"1 1 1 1\" alignment=\"center\"/></text-style-def>"
            );
            let _ = writeln!(xml, "              </title>");
        }

        // Sound mix cues use consecutive negative audio lanes (`-1`, `-2`, ...).
        for emit in cue_emits.iter().filter(|emit| emit.slot_index == slot_index) {
            let cue = emit.cue;
            if let Some(s_ref) = sound_refs.get(&cue.sound_id) {
                let s_name = project.sound(cue.sound_id).map(|s| s.name.as_str()).unwrap_or("Sound");
                let _ = writeln!(
                    xml,
                    "              <asset-clip ref=\"{s_ref}\" lane=\"-{}\" name=\"{}\" offset=\"{}\" start=\"{}\" duration=\"{}\">",
                    emit.lane_index + 1,
                    xml_escape(s_name),
                    emit.offset,
                    ms_time(cue.in_ms),
                    ms_time(cue.duration_ms)
                );
                if cue.gain_db.abs() >= 1e-4 {
                    let _ = writeln!(xml, "                <adjust-volume amount=\"{:.1}dB\"/>", cue.gain_db);
                }
                let _ = writeln!(xml, "              </asset-clip>");
            }
        }

        if is_gap {
            let _ = writeln!(xml, "            </gap>");
        } else {
            let _ = writeln!(xml, "            </asset-clip>");
        }
    }

    let _ = writeln!(xml, "          </spine>");
    let _ = writeln!(xml, "        </sequence>");
    let _ = writeln!(xml, "      </project>");
    let _ = writeln!(xml, "    </event>");
    let _ = writeln!(xml, "  </library>");
    let _ = writeln!(xml, "</fcpxml>");
    xml
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathFlavor {
    Posix,
    Windows,
}

fn file_uri(path: &Path) -> String {
    let flavor = if cfg!(windows) { PathFlavor::Windows } else { PathFlavor::Posix };
    let base = std::env::current_dir().ok();
    file_uri_with_context(path, flavor, base.as_deref())
}

/// Convert a local path into an absolute `file:` URI using explicit path
/// semantics. Keeping the flavor and base directory as parameters lets tests
/// verify Windows and POSIX behavior on any host.
fn file_uri_with_context(path: &Path, flavor: PathFlavor, base: Option<&Path>) -> String {
    let raw = path.to_string_lossy();
    match flavor {
        PathFlavor::Posix => {
            // POSIX paths treat only `/` as a separator. Backslashes and colons
            // are legitimate filename characters and must be percent-encoded.
            let absolute = if raw.starts_with('/') {
                normalize_absolute_path(&raw, 0)
            } else {
                let base_raw = base.map(|dir| dir.to_string_lossy().into_owned());
                match base_raw.as_deref().filter(|dir| dir.starts_with('/')) {
                    Some(dir) => join_absolute_tail(dir, &raw, 0),
                    // Explicit fallback when no absolute base is available: root the relative path.
                    None => normalize_absolute_path(&format!("/{}", raw.trim_start_matches('/')), 0),
                }
            };
            format!("file://{}", encode_uri_path(&absolute))
        }
        PathFlavor::Windows => {
            let slash = raw.replace('\\', "/");
            let folded = fold_windows_extended_prefix(&slash);
            if let Some((host, tail)) = split_windows_unc(&folded) {
                return format!("file://{}{}", encode_uri_path(&host), encode_uri_path(&tail));
            }
            if let Some((drive, tail, absolute)) = split_windows_drive(&folded) {
                if absolute {
                    return format!("file:///{drive}:{}", encode_uri_path(&tail));
                }
                // `C:relative\file.mov` is relative to the current directory on
                // drive C. Use a same-drive base when available; otherwise fall
                // back explicitly to that drive's root instead of emitting a
                // relative/non-absolute URI.
                let tail = match windows_base(base) {
                    Some(WindowsBase::Drive(base_drive, base_tail))
                        if base_drive.eq_ignore_ascii_case(&drive) =>
                    {
                        join_absolute_tail(&base_tail, &tail, 0)
                    }
                    _ => normalize_absolute_path(&format!("/{tail}"), 0),
                };
                return format!("file:///{drive}:{}", encode_uri_path(&tail));
            }
            if folded.starts_with('/') {
                // Root-relative Windows path (`\foo`): anchor to the base drive if known.
                if let Some(WindowsBase::Drive(drive, _)) = windows_base(base) {
                    let tail = normalize_absolute_path(&folded, 0);
                    return format!("file:///{drive}:{}", encode_uri_path(&tail));
                }
                return format!("file://{}", encode_uri_path(&normalize_absolute_path(&folded, 0)));
            }
            match windows_base(base) {
                Some(WindowsBase::Drive(drive, base_tail)) => {
                    let tail = join_absolute_tail(&base_tail, &folded, 0);
                    format!("file:///{drive}:{}", encode_uri_path(&tail))
                }
                Some(WindowsBase::Unc(host, base_tail)) => {
                    let tail = join_absolute_tail(&base_tail, &folded, 1);
                    format!("file://{}{}", encode_uri_path(&host), encode_uri_path(&tail))
                }
                // Explicit fallback without a base: canonical separators, no platform lookup.
                None => format!("file:///{}", encode_uri_path(&folded)),
            }
        }
    }
}

enum WindowsBase {
    Drive(char, String),
    Unc(String, String),
}

fn windows_base(base: Option<&Path>) -> Option<WindowsBase> {
    let base = base?;
    let slash = base.to_string_lossy().replace('\\', "/");
    let folded = fold_windows_extended_prefix(&slash);
    if let Some((host, tail)) = split_windows_unc(&folded) {
        return Some(WindowsBase::Unc(host, tail));
    }
    match split_windows_drive(&folded) {
        Some((drive, tail, true)) => Some(WindowsBase::Drive(drive, tail)),
        _ => None,
    }
}

fn fold_windows_extended_prefix(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix("//?/") else {
        return raw.to_string();
    };
    if let Some(unc) = strip_ascii_prefix_ci(rest, "UNC/") {
        return format!("//{unc}");
    }
    rest.to_string()
}

fn strip_ascii_prefix_ci<'a>(raw: &'a str, prefix: &str) -> Option<&'a str> {
    let head = raw.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &raw[prefix.len()..])
}

fn split_windows_unc(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix("//")?;
    if rest.is_empty() {
        return None;
    }
    let (host, tail) = match rest.split_once('/') {
        Some((host, tail)) => (host, format!("/{tail}")),
        None => (rest, String::new()),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), normalize_absolute_path(&tail, 1)))
}

fn split_windows_drive(raw: &str) -> Option<(char, String, bool)> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = char::from(bytes[0]);
        let rest = &raw[2..];
        if rest.starts_with('/') {
            Some((drive, normalize_absolute_path(rest, 0), true))
        } else {
            Some((drive, rest.to_string(), false))
        }
    } else {
        None
    }
}

fn normalize_absolute_path(raw: &str, min_depth: usize) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in raw.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.len() > min_depth {
                    segments.pop();
                }
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    }
}

fn join_absolute_tail(base_tail: &str, relative: &str, min_depth: usize) -> String {
    let mut joined = base_tail.trim_end_matches('/').to_string();
    if joined.is_empty() {
        joined.push('/');
    }
    if !relative.is_empty() {
        if !joined.ends_with('/') {
            joined.push('/');
        }
        joined.push_str(relative);
    }
    normalize_absolute_path(&joined, min_depth)
}

/// Percent-encode a URI path using only RFC 3986 unreserved bytes and `/`.
/// Non-ASCII characters are encoded as UTF-8; `%`, `#`, `?`, `&`, quotes and
/// other reserved/sub-delimiter characters are encoded too so the original
/// filename round-trips without XML escaping interfering with the URI layer.
fn encode_uri_path(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod fcpxml_uri_tests {
    use super::{PathFlavor, encode_uri_path, file_uri, file_uri_with_context, xml_escape};
    use std::path::Path;

    fn windows_uri(raw: &str, base: Option<&str>) -> String {
        file_uri_with_context(Path::new(raw), PathFlavor::Windows, base.map(Path::new))
    }

    fn posix_uri(raw: &str, base: Option<&str>) -> String {
        file_uri_with_context(Path::new(raw), PathFlavor::Posix, base.map(Path::new))
    }

    #[test]
    fn file_uri_percent_encodes_utf8_reserved_and_xml_characters() {
        let raw = "/tmp/素材 100% #1 & 'q' \"dq\" ?.mov";
        let expected = "file:///tmp/%E7%B4%A0%E6%9D%90%20100%25%20%231%20%26%20%27q%27%20%22dq%22%20%3F.mov";
        assert_eq!(posix_uri(raw, None), expected);
        #[cfg(not(windows))]
        assert_eq!(file_uri(Path::new(raw)), expected);
        #[cfg(windows)]
        assert_eq!(
            file_uri(Path::new(&format!("C:{raw}"))),
            expected.replacen("file:///", "file:///C:/", 1)
        );
        let uri = posix_uri(raw, None);
        assert_eq!(xml_escape(&uri), uri);
        assert_eq!(
            xml_escape("name & <tag> \"q\" 'p' 中文"),
            "name &amp; &lt;tag&gt; &quot;q&quot; &apos;p&apos; 中文"
        );
    }

    #[test]
    fn file_uri_handles_windows_drive_extended_unc_and_drive_relative_paths() {
        let expected_drive = "file:///C:/Users/A%20B/%E4%B8%AD%E6%96%87%20%231.mov";
        assert_eq!(windows_uri(r"C:\Users\A B\中文 #1.mov", None), expected_drive);
        assert_eq!(windows_uri(r"C:/Users/A B/中文 #1.mov", None), expected_drive);
        assert_eq!(windows_uri(r"\\?\C:\Users\A B\中文 #1.mov", None), expected_drive);
        assert_eq!(
            windows_uri(r"\\?\c:\Users\A B\中文 #1.mov", None),
            "file:///c:/Users/A%20B/%E4%B8%AD%E6%96%87%20%231.mov"
        );

        let expected_unc = "file://server/share/A%20B/%E4%B8%AD%E6%96%87.mov";
        assert_eq!(windows_uri(r"\\server\share\A B\中文.mov", None), expected_unc);
        assert_eq!(windows_uri(r"\\?\UNC\server\share\A B\中文.mov", None), expected_unc);
        assert_eq!(windows_uri(r"\\?\unc\server\share\A B\中文.mov", None), expected_unc);

        assert_eq!(
            windows_uri(r"C:relative\file.mov", Some(r"C:\work\project")),
            "file:///C:/work/project/relative/file.mov"
        );
        // Explicit fallback when the current base is on another drive or unknown.
        assert_eq!(
            windows_uri(r"C:relative\file.mov", Some(r"D:\other")),
            "file:///C:/relative/file.mov"
        );
        assert_eq!(windows_uri(r"C:relative\file.mov", None), "file:///C:/relative/file.mov");
        assert_eq!(
            windows_uri(r"sub\file.mov", Some(r"C:\work\project")),
            "file:///C:/work/project/sub/file.mov"
        );
        assert_eq!(
            windows_uri(r"sub\file.mov", Some(r"\\server\share\dir")),
            "file://server/share/dir/sub/file.mov"
        );
        assert_eq!(encode_uri_path("/a:b"), "/a%3Ab");
    }

    #[test]
    fn posix_colon_and_backslash_are_not_windows_syntax() {
        assert_eq!(posix_uri("a:b.mov", Some("/work")), "file:///work/a%3Ab.mov");
        assert_eq!(posix_uri("a\\b #1.mov", Some("/work")), "file:///work/a%5Cb%20%231.mov");
        assert_eq!(posix_uri("/tmp/a\\b #1.mov", None), "file:///tmp/a%5Cb%20%231.mov");
        assert_eq!(posix_uri("/tmp/a:b.mov", None), "file:///tmp/a%3Ab.mov");
        // The same backslash string uses separator semantics only in Windows flavor.
        assert_eq!(
            windows_uri(r"a\b #1.mov", Some(r"C:\work")),
            "file:///C:/work/a/b%20%231.mov"
        );
    }

    #[test]
    fn xml_escape_preserves_newlines_tabs_and_carriage_returns() {
        assert_eq!(
            xml_escape("a\nb\tc\rd&<>\"'中文"),
            "a&#10;b&#9;c&#13;d&amp;&lt;&gt;&quot;&apos;中文"
        );
    }
}

#[cfg(test)]
mod fcpxml_anchor_tests {
    use super::{
        frames_time, rational_frames_time, rational_frames_time_checked, retimed_duration, speed_time_map,
    };
    use crate::time::Rate;

    #[test]
    fn retime_time_maps_keep_exact_source_and_timeline_boundaries() {
        let rate = Rate { num: 25, den: 1 };
        let (start, map) = speed_time_map(50, 550, 400, rate).expect("1.25x map");
        assert_eq!(start, "40/25s");
        assert_eq!(
            map,
            "<timeMap><timept time=\"0s\" value=\"0s\" interp=\"linear\"/><timept time=\"440/25s\" value=\"550/25s\" interp=\"linear\"/></timeMap>"
        );
        let (start, map) = speed_time_map(100, 300, 100, rate).expect("2x map");
        assert_eq!(start, "50/25s");
        assert_eq!(
            map,
            "<timeMap><timept time=\"0s\" value=\"0s\" interp=\"linear\"/><timept time=\"150/25s\" value=\"300/25s\" interp=\"linear\"/></timeMap>"
        );
        // Rounded 2x duration (101 source frames -> 51 timeline frames) ends
        // at the exact source out 101, not 102.
        let (start, map) = speed_time_map(0, 101, 51, rate).expect("rounded map");
        assert_eq!(start, "0s");
        assert_eq!(
            map,
            "<timeMap><timept time=\"0s\" value=\"0s\" interp=\"linear\"/><timept time=\"51/25s\" value=\"101/25s\" interp=\"linear\"/></timeMap>"
        );
        // Fractional retimed in-point is reduced exactly.
        let (start, map) = speed_time_map(51, 151, 80, rate).expect("fractional map");
        assert_eq!(start, "204/125s");
        assert_eq!(rational_frames_time(604, 5, rate), "604/125s");
        assert!(map.contains("time=\"604/125s\" value=\"151/25s\""));
        assert!(speed_time_map(10, 10, 10, rate).is_none());
        assert!(speed_time_map(10, 20, 0, rate).is_none());
    }

    #[test]
    fn malformed_speeds_and_extreme_frames_are_rejected_or_formatted_without_overflow() {
        assert_eq!(retimed_duration(100, 0.5), Some(200));
        assert_eq!(retimed_duration(100, 1.25), Some(80));
        assert_eq!(retimed_duration(101, 2.0), Some(51));
        assert_eq!(retimed_duration(1, 4.0), Some(1));
        for speed in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.1, 4.5] {
            assert_eq!(retimed_duration(100, speed), None, "speed {speed} must be rejected");
        }
        assert_eq!(retimed_duration(0, 1.0), None);
        assert_eq!(retimed_duration(-5, 1.0), None);

        let ntsc = Rate { num: 30_000, den: 1001 };
        let expected_max = format!("{}/30000s", i128::from(i64::MAX) * 1001);
        assert_eq!(frames_time(i128::from(i64::MAX), ntsc), expected_max);
        assert_eq!(
            frames_time(i128::from(i64::MAX), Rate { num: 25, den: 1 }),
            format!("{}/25s", i128::from(i64::MAX))
        );
        assert_eq!(frames_time(0, Rate { num: 25, den: 1 }), "0/25s");
        assert_eq!(frames_time(75, Rate { num: 25, den: 1 }), "75/25s");
        assert_eq!(frames_time(75, Rate { num: 30_000, den: 1001 }), "75075/30000s");

        let huge_timeline = i128::from(1i64 << 62);
        assert!(speed_time_map(1, i64::MAX, huge_timeline, ntsc).is_none());
        assert!(speed_time_map(0, 100, 100, Rate { num: 0, den: 1 }).is_none());
        assert!(speed_time_map(0, 100, 100, Rate { num: 25, den: 0 }).is_none());
        assert!(speed_time_map(-1, 100, 100, Rate { num: 25, den: 1 }).is_none());
        assert!(rational_frames_time_checked(
            i128::MAX - 1,
            3,
            Rate { num: 30_000, den: 1001 }
        )
        .is_none());
        assert_eq!(
            rational_frames_time(i128::MAX - 1, 3, Rate { num: 30_000, den: 1001 }),
            "0s",
            "overflowing rational fallback must not panic"
        );
    }
}
