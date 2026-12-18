//! Native cross-platform FFmpeg multi-track rendering engine and FCPXML exporter.
//! Supports V1 clips (zoom/focus/speed/transitions), V2 overlays (B-roll, PiP, split-screen),
//! CJK RGBA caption overlays, dry-stem audio mixing, and exact frame verification.
use std::{
    env,
    fmt::Write as _,
    path::Path,
    time::Duration,
};

use anyhow::Context;

use crate::{
    cover,
    filmcraft,
    media::{self, Engines, path_arg},
    process,
    project::{Clip, Overlay, OverlayMode, OverlaySource, Project, Revision, TransitionKind},
    store::Workspace,
    time::Rate,
};

pub async fn stage(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> anyhow::Result<tempfile::TempDir> {
    if let Some(parent) = project.current().filter(|parent| parent.visual_equals(revision)) {
        return crate::audio::remix(engines, workspace, project, parent, revision).await;
    }

    // Optional legacy FilmCraft backend when explicitly opted in and timeline uses basic V1/A1 only.
    if env::var("CUTLINE_ENGINE").ok().as_deref() == Some("filmcraft")
        && revision.overlays.is_empty()
        && revision.captions.is_empty()
        && revision.clips.iter().all(|c| !c.has_advanced_props())
    {
        return filmcraft::stage(engines, workspace, project, revision).await;
    }

    stage_ffmpeg(engines, workspace, project, revision).await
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
    let has_original_audio = revision
        .clips
        .iter()
        .any(|c| project.asset(c.asset_id).is_ok_and(|a| a.has_audio));
    let movie = staged.path().join("preview.mp4");

    // Pre-render all timed captions to compact transparent RGBA PNGs using our cross-platform font engine.
    let mut caption_files = Vec::with_capacity(revision.captions.len());
    for (i, cap) in revision.captions.iter().enumerate() {
        let cap_clone = cap.clone();
        let (w, h) = (revision.width, revision.height);
        let rendered = tokio::task::spawn_blocking(move || cover::render_caption_png(&cap_clone, w, h)).await??;
        let path = staged.path().join(format!("cap-{i:04}.png"));
        tokio::fs::write(&path, &rendered.png).await?;
        caption_files.push((path, rendered.x, rendered.y, cap.start_frame, cap.end_frame));
    }

    let total_inputs = revision.clips.len() + revision.overlays.len() + caption_files.len();
    if total_inputs <= 36 {
        // Fast single-pass render (no intermediate re-encoding).
        render_single_pass(engines, workspace, project, revision, has_original_audio, &caption_files, staged.path(), &movie).await?;
    } else {
        // Chunked 2-pass render for large multi-cut timelines (up to 256 clips + 64 overlays + 256 captions).
        let base_video = staged.path().join("v1-base.mp4");
        render_v1_chunked(engines, workspace, project, revision, has_original_audio, staged.path(), &base_video).await?;
        if revision.overlays.is_empty() && caption_files.is_empty() {
            tokio::fs::rename(&base_video, &movie).await?;
        } else {
            composite_layers(engines, workspace, project, revision, has_original_audio, &base_video, &caption_files, staged.path(), &movie).await?;
            let _ = tokio::fs::remove_file(&base_video).await;
        }
    }

    // Clean up temporary caption PNGs and filter scripts.
    for (path, _, _, _, _) in caption_files {
        let _ = tokio::fs::remove_file(path).await;
    }

    crate::audio::finish_movie(engines, workspace, project, revision, staged.path()).await?;
    let needs_audio = has_original_audio || !revision.mix.cues.is_empty();
    media::verify_export(engines, &movie, revision, needs_audio).await?;

    let poster = media::extract(engines, &movie, staged.path(), &[0], revision.rate).await?.remove(0);
    tokio::fs::write(staged.path().join("poster.jpg"), poster).await?;
    Ok(staged)
}

async fn render_single_pass(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_original_audio: bool,
    captions: &[(std::path::PathBuf, u32, u32, i64, i64)],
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

    let (v_out, a_out) = build_v1_graph(
        workspace,
        project,
        &revision.clips,
        revision.width,
        revision.height,
        revision.rate,
        revision.frames,
        has_original_audio,
        &mut args,
        &mut graph,
        &mut next_input,
    )?;

    let final_v = append_overlays_and_captions(
        workspace,
        project,
        revision,
        &v_out,
        captions,
        &mut args,
        &mut graph,
        &mut next_input,
    )?;

    let script_path = staged_dir.join("render.ff");
    tokio::fs::write(&script_path, &graph).await?;

    args.extend([
        "-filter_complex_script".into(),
        path_arg(&script_path)?.to_owned(),
        "-map".into(),
        final_v,
    ]);
    if let Some(a_label) = a_out {
        args.extend(["-map".into(), a_label]);
    }
    append_encode_args(&mut args, revision.rate, has_original_audio, output)?;
    let res = process::run(&engines.ffmpeg, args, Duration::from_secs(600)).await;
    let _ = tokio::fs::remove_file(&script_path).await;
    res?;
    Ok(())
}

async fn render_v1_chunked(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_original_audio: bool,
    staged_dir: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    const CHUNK: usize = 20;
    if revision.clips.len() <= CHUNK {
        return render_single_pass(engines, workspace, project, revision, has_original_audio, &[], staged_dir, output).await;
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
            has_original_audio,
            &mut args,
            &mut graph,
            &mut next_input,
        )?;
        let script_path = staged_dir.join(format!("chunk-{ci:03}.ff"));
        tokio::fs::write(&script_path, &graph).await?;
        args.extend([
            "-filter_complex_script".into(),
            path_arg(&script_path)?.to_owned(),
            "-map".into(),
            v_out,
        ]);
        if let Some(a_label) = a_out {
            args.extend(["-map".into(), a_label]);
        }
        append_encode_args(&mut args, revision.rate, has_original_audio, &chunk_path)?;
        let res = process::run(&engines.ffmpeg, args, Duration::from_secs(600)).await;
        let _ = tokio::fs::remove_file(&script_path).await;
        res?;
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

async fn composite_layers(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_original_audio: bool,
    base_video: &Path,
    captions: &[(std::path::PathBuf, u32, u32, i64, i64)],
    staged_dir: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    // Process in batches of <= 32 layers if needed.
    const BATCH: usize = 32;
    let mut current_in = base_video.to_path_buf();
    let mut temp_files = Vec::new();

    // First composite all V2 overlays in batches.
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
        run_layer_pass(engines, workspace, project, &temp_rev, has_original_audio, &current_in, &[], staged_dir, &next_out).await?;
        current_in = next_out;
    }

    // Then composite all captions in batches.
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
        run_layer_pass(engines, workspace, project, &temp_rev, has_original_audio, &current_in, cap_batch, staged_dir, &next_out).await?;
        current_in = next_out;
    }

    for f in temp_files {
        let _ = tokio::fs::remove_file(f).await;
    }
    Ok(())
}

async fn run_layer_pass(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    has_original_audio: bool,
    input_video: &Path,
    captions: &[(std::path::PathBuf, u32, u32, i64, i64)],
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
    let final_v = append_overlays_and_captions(
        workspace,
        project,
        revision,
        "[0:v]",
        captions,
        &mut args,
        &mut graph,
        &mut next_input,
    )?;
    let script_path = staged_dir.join("layers.ff");
    tokio::fs::write(&script_path, &graph).await?;
    args.extend([
        "-filter_complex_script".into(),
        path_arg(&script_path)?.to_owned(),
        "-map".into(),
        final_v,
    ]);
    if has_original_audio {
        args.extend(["-map".into(), "0:a:0".into(), "-c:a".into(), "copy".into()]);
    } else {
        args.push("-an".into());
    }
    args.extend([
        "-c:v".into(), "libx264".into(), "-preset".into(), "veryfast".into(), "-crf".into(), "20".into(),
        "-pix_fmt".into(), "yuv420p".into(),
        "-r".into(), format!("{}/{}", revision.rate.num, revision.rate.den),
        "-movflags".into(), "+faststart".into(),
        path_arg(output)?.to_owned(),
    ]);
    let res = process::run(&engines.ffmpeg, args, Duration::from_secs(600)).await;
    let _ = tokio::fs::remove_file(&script_path).await;
    res?;
    Ok(())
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
    has_original_audio: bool,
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

        // Video trim & clock alignment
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

        // Framing: cover-crop + zoom + focus + exact canvas scaling
        let (cw, ch, cx, cy) = cover_crop_box(asset.width, asset.height, canvas_w, canvas_h, clip.scale, clip.focus_x, clip.focus_y);
        if cw != asset.width || ch != asset.height {
            let _ = write!(vchain, ",crop={cw}:{ch}:{cx}:{cy}");
        }
        let _ = write!(vchain, ",scale={canvas_w}:{canvas_h}:flags=lanczos,setsar=1,format=yuv420p,settb=AVTB");

        // Fade-in from black (or dip-out on preceding clip for Fade transitions)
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

        if has_original_audio {
            let out_samples = (clip.duration() as f64 / fps * 48000.0).round() as i64;
            let a_label = format!("[a{i}]");
            if asset.has_audio {
                let start_s = clip.in_frame as f64 / fps;
                let end_s = clip.out_frame as f64 / fps;
                let mut achain = format!(
                    "[{in_idx}:a:0]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,atrim=start={start_s:.9}:end={end_s:.9},asetpts=PTS-STARTPTS"
                );
                if (clip.speed - 1.0).abs() >= 1e-4 {
                    append_atempo(&mut achain, clip.speed);
                }
                let _ = write!(
                    achain,
                    ",apad=whole_len={out_samples},atrim=end_sample={out_samples},asetpts=PTS-STARTPTS"
                );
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

    // Join V1 clips: use xfade where cross-transitions exist, concat elsewhere.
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

    let final_a = if has_original_audio {
        if a_labels.len() == 1 {
            Some(a_labels.remove(0))
        } else {
            let total_samples = (total_frames as f64 / fps * 48000.0).round() as i64;
            let joined = a_labels.join("");
            let _ = writeln!(
                graph,
                "{joined}concat=n={}:v=0:a=1,atrim=end_sample={total_samples},asetpts=PTS-STARTPTS[abase];",
                a_labels.len()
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
    captions: &[(std::path::PathBuf, u32, u32, i64, i64)],
    args: &mut Vec<String>,
    graph: &mut String,
    next_input: &mut usize,
) -> anyhow::Result<String> {
    let fps = revision.rate.native_fps();
    let (cw, ch) = (revision.width, revision.height);
    let mut current = base_v.to_owned();

    for (idx, ov) in revision.overlays.iter().enumerate() {
        let in_idx = *next_input;
        *next_input += 1;
        let len_frames = ov.end_frame - ov.start_frame;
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
                let chain = if use_seek {
                    format!(
                        "[{in_idx}:v:0]fps={}/{}:round=up,select='between(pts\\,{}\\,{})',setpts=N/({}/{})/TB",
                        revision.rate.num, revision.rate.den, in_frame, in_frame + len_frames - 1, revision.rate.num, revision.rate.den
                    )
                } else {
                    format!(
                        "[{in_idx}:v:0]fps={}/{}:start_time=0:round=up,trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS",
                        revision.rate.num, revision.rate.den, in_frame, in_frame + len_frames
                    )
                };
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
        let (crop_w, crop_h, crop_x, crop_y) = cover_crop_box(src_w, src_h, box_w, box_h, 1.0, 50, 50);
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

    for (idx, (png_path, x, y, start_frame, end_frame)) in captions.iter().enumerate() {
        let in_idx = *next_input;
        *next_input += 1;
        args.extend(["-i".into(), path_arg(png_path)?.to_owned()]);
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
    Ok(current)
}

fn append_encode_args(
    args: &mut Vec<String>,
    rate: Rate,
    has_audio: bool,
    output: &Path,
) -> anyhow::Result<()> {
    args.extend([
        "-c:v".into(), "libx264".into(),
        "-preset".into(), "veryfast".into(),
        "-crf".into(), "20".into(),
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
        OverlayMode::Pip => {
            let bw = even((cw * u32::from(ov.width_pct) / 100).clamp(16, cw));
            let bh = even(((u64::from(bw) * u64::from(src_h)) / u64::from(src_w.max(1))) as u32).min(ch);
            let ox = cw.saturating_sub(bw) * u32::from(ov.x) / 100;
            let oy = ch.saturating_sub(bh) * u32::from(ov.y) / 100;
            (bw, bh, ox, oy)
        }
    }
}

/// Export a Cutline revision to FCPXML 1.10 so it can be opened directly in DaVinci Resolve,
/// Final Cut Pro, or Premiere Pro for further finishing.
pub fn export_fcpxml(workspace: &Workspace, project: &Project, revision: &Revision) -> String {
    let rate = revision.rate;
    let frame_dur = format!("{}/{}s", rate.den, rate.num);
    let dur = |frames: i64| format!("{}/{}s", frames * i64::from(rate.den), rate.num);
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

    let mut asset_refs = std::collections::HashMap::new();
    let mut res_id = 2usize;
    for asset in &project.assets {
        let rid = format!("r{res_id}");
        res_id += 1;
        let path = workspace.source_path(asset);
        let uri = file_uri(&path);
        let _ = writeln!(
            xml,
            "    <asset id=\"{rid}\" name=\"{}\" start=\"0s\" duration=\"{}\" hasVideo=\"1\" hasAudio=\"{}\" format=\"r1\">",
            xml_escape(&asset.name),
            dur(asset.frames),
            if asset.has_audio { 1 } else { 0 }
        );
        let _ = writeln!(xml, "      <media-rep kind=\"original-media\" src=\"{}\"/>", xml_escape(&uri));
        let _ = writeln!(xml, "    </asset>");
        asset_refs.insert(asset.id, rid);
    }
    let _ = writeln!(xml, "  </resources>");
    let _ = writeln!(xml, "  <library>");
    let _ = writeln!(xml, "    <event name=\"{}\">", xml_escape(&project.name));
    let _ = writeln!(xml, "      <project name=\"{} v{}\">", xml_escape(&project.name), revision.number);
    let _ = writeln!(xml, "        <sequence format=\"r1\" duration=\"{}\" tcStart=\"0s\" tcFormat=\"NDF\">", dur(revision.frames));
    let _ = writeln!(xml, "          <spine>");

    for (idx, clip) in revision.clips.iter().enumerate() {
        if let Some(rid) = asset_refs.get(&clip.asset_id) {
            let name = project.asset(clip.asset_id).map(|a| a.name.as_str()).unwrap_or("Clip");
            let _ = writeln!(
                xml,
                "            <asset-clip ref=\"{rid}\" name=\"{} #{}\" offset=\"{}\" start=\"{}\" duration=\"{}\">",
                xml_escape(name),
                idx + 1,
                dur(clip.start_frame),
                dur(clip.in_frame),
                dur(clip.duration())
            );
            if (clip.scale - 1.0).abs() >= 1e-4 {
                let _ = writeln!(xml, "              <adjust-transform scale=\"{:.3} {:.3}\"/>", clip.scale, clip.scale);
            }
            // Attach any captions falling inside this clip's range as FCPXML titles.
            for cap in revision.captions.iter().filter(|c| c.start_frame >= clip.start_frame && c.start_frame < clip.end_frame()) {
                let _ = writeln!(
                    xml,
                    "              <title lane=\"2\" name=\"Caption\" offset=\"{}\" duration=\"{}\"><text><text-style ref=\"ts1\">{}</text-style></text></title>",
                    dur(cap.start_frame - clip.start_frame + clip.in_frame),
                    dur(cap.end_frame - cap.start_frame),
                    xml_escape(&cap.text)
                );
            }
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

fn file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    if raw.starts_with('/') {
        format!("file://{raw}")
    } else {
        format!("file:///{raw}")
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
