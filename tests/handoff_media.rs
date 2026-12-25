//! T01-B：验证本机 FFmpeg 生成的样片素材与 T01-A 参考表一致。
//!
//! 没有 FFmpeg/FFprobe 时，媒体相关测试会打印 SKIP 并保持通过，方便没有安装
//! FFmpeg 的 CI 运行 `cargo test --locked`；纯 Rust 的固定参数测试始终运行。
//! 手动生成可交接样片到指定目录：
//!
//! ```sh
//! CUTLINE_HANDOFF_MEDIA_DIR=/path/to/out \
//!   cargo test --locked --test handoff_media prepares_to_requested_directory -- --ignored --nocapture
//! ```

mod support;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use support::handoff_media::{
    ASSET_A, ASSET_B, AUDIO_SAMPLES, CHANNELS, FPS_DEN, FPS_NUM, FRAME_COUNT, FfmpegTools, HEIGHT, LABEL_HEIGHT, LABEL_WIDTH,
    MUSIC_FILE, MUSIC_SAMPLES, SAMPLE_RATE, SAMPLES_PER_FRAME, WIDTH, prepare_handoff_media, render_label_base,
    render_label_frame, synthesize_sync_audio, wav_bytes_pcm16_stereo,
};

fn tools_or_skip(test_name: &str) -> Option<FfmpegTools> {
    match FfmpegTools::discover() {
        Ok(tools) => Some(tools),
        Err(error) => {
            eprintln!("SKIP {test_name}: {error}");
            None
        }
    }
}

fn directory_entries(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .expect("output directory must be readable")
        .map(|entry| entry.expect("directory entry").file_name().to_string_lossy().into_owned())
        .collect()
}

fn assert_no_staging_leftovers(directory: &Path) {
    let leftovers: Vec<String> = directory_entries(directory)
        .into_iter()
        .filter(|name| name.starts_with(".handoff-prepare-"))
        .collect();
    assert!(leftovers.is_empty(), "temporary staging directories leaked: {leftovers:?}");
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn local_pulse_starts(samples: &[i16]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for (index, sample) in samples.chunks_exact(CHANNELS).enumerate() {
        let loud = sample.iter().any(|value| value.unsigned_abs() >= 12_000);
        if !loud {
            continue;
        }
        match current {
            None => current = Some((index, index)),
            Some((start, last)) if index <= last + 64 => current = Some((start, index)),
            Some((start, _)) => {
                starts.push(start);
                current = Some((index, index));
            }
        }
    }
    if let Some((start, _)) = current {
        starts.push(start);
    }
    starts
}

#[test]
fn deterministic_plan_matches_t01_fixture_without_ffmpeg() {
    assert_eq!((WIDTH, HEIGHT), (1920, 1080));
    assert_eq!((FPS_NUM, FPS_DEN), (25, 1));
    assert_eq!((FRAME_COUNT, SAMPLE_RATE, CHANNELS), (1500, 48_000, 2));
    assert_eq!(SAMPLES_PER_FRAME, 1920);
    assert_eq!(AUDIO_SAMPLES, 2_880_000);
    assert_eq!(ASSET_A.markers, &[75, 775]);
    assert_eq!(ASSET_B.markers, &[1075]);

    let pcm_a = synthesize_sync_audio(&ASSET_A);
    assert_eq!(pcm_a.len(), AUDIO_SAMPLES * CHANNELS);
    assert_eq!(local_pulse_starts(&pcm_a), vec![75 * 1920, 775 * 1920]);
    let pcm_b = synthesize_sync_audio(&ASSET_B);
    assert_eq!(pcm_b.len(), AUDIO_SAMPLES * CHANNELS);
    assert_eq!(local_pulse_starts(&pcm_b), vec![1075 * 1920]);

    let base_a = render_label_base(&ASSET_A);
    assert_eq!(base_a.len(), (LABEL_WIDTH * LABEL_HEIGHT * 3) as usize);
    let mut frame_zero = vec![0u8; base_a.len()];
    let mut frame_74 = vec![0u8; base_a.len()];
    render_label_frame(&ASSET_A, 0, &base_a, &mut frame_zero);
    render_label_frame(&ASSET_A, 74, &base_a, &mut frame_74);
    assert_ne!(frame_zero, frame_74, "source frame number must change label pixels");
    let differing = frame_zero.iter().zip(frame_74.iter()).filter(|(left, right)| left != right).count();
    assert!(differing > 500, "frame number label changed too few pixels: {differing}");

    let tiny = [0i16, 100, -100, 32767, -32768, 1234, -1234, 5678];
    let bytes = wav_bytes_pcm16_stereo(&tiny).expect("WAV bytes");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(&bytes[36..40], b"data");
    assert_eq!(bytes.len(), 44 + tiny.len() * 2);
    assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 48_000);
    assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2);
}

#[test]
fn prepares_and_verifies_handoff_media() {
    let Some(_tools) = tools_or_skip("prepares_and_verifies_handoff_media") else { return };
    let temp = tempfile::tempdir().expect("tempdir");
    let out_dir = temp.path().join("handoff-media");
    let prepared = prepare_handoff_media(&out_dir).expect("prepare handoff media");
    assert_eq!(prepared.reused, [false, false, false]);
    assert_eq!(prepared.paths.directory, out_dir);
    assert_eq!(prepared.paths.a, out_dir.join("A.mov"));
    assert_eq!(prepared.paths.b, out_dir.join("B.mov"));
    assert_eq!(prepared.paths.music, out_dir.join(MUSIC_FILE));

    let report = support::handoff_media::verify_handoff_media(&prepared.paths).expect("verify generated media");
    assert_eq!((report.a.width, report.a.height), (1920, 1080));
    assert_eq!((report.b.width, report.b.height), (1920, 1080));
    assert_eq!(report.a.fps, "25/1");
    assert_eq!(report.b.fps, "25/1");
    assert_eq!(report.a.frames, 1500);
    assert_eq!(report.b.frames, 1500);
    assert!(report.a.start_time.abs() < 1e-9, "A first-frame offset: {}", report.a.start_time);
    assert!(report.b.start_time.abs() < 1e-9, "B first-frame offset: {}", report.b.start_time);
    assert_eq!((report.a.sample_rate, report.a.channels), (48_000, 2));
    assert_eq!((report.b.sample_rate, report.b.channels), (48_000, 2));
    assert_eq!(report.a.audio_samples, 2_880_000);
    assert_eq!(report.b.audio_samples, 2_880_000);
    assert_eq!(report.a.pulse_starts, vec![75 * 1920, 775 * 1920]);
    assert_eq!(report.b.pulse_starts, vec![1075 * 1920]);
    assert_eq!(report.a.checked_frames, vec![0, 74, 75, 76, 774, 775, 776, 1499]);
    assert_eq!(report.b.checked_frames, vec![0, 1074, 1075, 1076, 1499]);
    assert_eq!(report.music.sample_rate, 48_000);
    assert_eq!(report.music.channels, 2);
    assert_eq!(report.music.frames, MUSIC_SAMPLES);
    assert_eq!(report.music.frames, 2_880_000);
    assert!((report.music.seconds - 60.0).abs() < 1e-6);

    // 把源素材标记投影回 T01-A 的期望时间线采样位置（c1/c3/c4）。
    let timeline_sample = |source_frame: usize, source_in: usize, timeline_start: usize| {
        (timeline_start + (source_frame - source_in)) * 1920
    };
    let a_source_frames: Vec<usize> = report.a.pulse_starts.iter().map(|start| start / 1920).collect();
    assert_eq!(a_source_frames, vec![75, 775]);
    assert_eq!(timeline_sample(a_source_frames[0], 50, 0), 48_000);
    assert_eq!(timeline_sample(a_source_frames[1], 650, 875), 1_920_000);
    let b_source_frames: Vec<usize> = report.b.pulse_starts.iter().map(|start| start / 1920).collect();
    assert_eq!(b_source_frames, vec![1075]);
    assert_eq!(timeline_sample(b_source_frames[0], 600, 1375), 3_552_000);

    assert_eq!(
        directory_entries(&out_dir),
        BTreeSet::from(["A.mov".to_string(), "B.mov".to_string(), "M.wav".to_string()])
    );
    assert_no_staging_leftovers(&out_dir);

    println!(
        "A.mov: {}x{} {} {} 帧，首帧偏移 {:.6}s，音频 {} Hz {} 声道 {} 采样点，抽检帧 {:?}，声音标记起点 {:?}",
        report.a.width,
        report.a.height,
        report.a.fps,
        report.a.frames,
        report.a.start_time,
        report.a.sample_rate,
        report.a.channels,
        report.a.audio_samples,
        report.a.checked_frames,
        report.a.pulse_starts
    );
    println!(
        "B.mov: {}x{} {} {} 帧，首帧偏移 {:.6}s，音频 {} Hz {} 声道 {} 采样点，抽检帧 {:?}，声音标记起点 {:?}",
        report.b.width,
        report.b.height,
        report.b.fps,
        report.b.frames,
        report.b.start_time,
        report.b.sample_rate,
        report.b.channels,
        report.b.audio_samples,
        report.b.checked_frames,
        report.b.pulse_starts
    );
    println!(
        "M.wav: {} Hz {} 声道 {} 采样帧（{:.3}s）",
        report.music.sample_rate, report.music.channels, report.music.frames, report.music.seconds
    );
}

#[test]
fn repeated_preparation_reuses_valid_files_without_rewriting() {
    let Some(_tools) = tools_or_skip("repeated_preparation_reuses_valid_files_without_rewriting") else { return };
    let temp = tempfile::tempdir().expect("tempdir");
    let out_dir = temp.path().join("handoff-media");
    let first = prepare_handoff_media(&out_dir).expect("first prepare");
    assert_eq!(first.reused, [false, false, false]);

    let snapshot = |path: &Path| -> (u64, u64, std::time::SystemTime) {
        let bytes = fs::read(path).expect("read prepared file");
        let metadata = fs::metadata(path).expect("stat prepared file");
        (fnv1a64(&bytes), bytes.len() as u64, metadata.modified().expect("mtime"))
    };
    let before_a = snapshot(&first.paths.a);
    let before_b = snapshot(&first.paths.b);
    let before_m = snapshot(&first.paths.music);

    let second = prepare_handoff_media(&out_dir).expect("second prepare");
    assert_eq!(second.reused, [true, true, true]);
    assert_eq!(snapshot(&second.paths.a), before_a, "A.mov must not be rewritten on repeat run");
    assert_eq!(snapshot(&second.paths.b), before_b, "B.mov must not be rewritten on repeat run");
    assert_eq!(snapshot(&second.paths.music), before_m, "M.wav must not be rewritten on repeat run");
    assert_eq!(
        directory_entries(&out_dir),
        BTreeSet::from(["A.mov".to_string(), "B.mov".to_string(), "M.wav".to_string()])
    );
    assert_no_staging_leftovers(&out_dir);

    // 删除一个文件后只补建缺失项，原有的 A/B 保持原样。
    fs::remove_file(&first.paths.music).expect("remove music to simulate partial output");
    let third = prepare_handoff_media(&out_dir).expect("third prepare");
    assert_eq!(third.reused, [true, true, false]);
    assert_eq!(snapshot(&third.paths.a), before_a);
    assert_eq!(snapshot(&third.paths.b), before_b);
    assert!(third.paths.music.is_file());
    support::handoff_media::verify_handoff_media(&third.paths).expect("verify repaired output");
    assert_no_staging_leftovers(&out_dir);
}

#[test]
fn refuses_to_overwrite_existing_same_name_file() {
    let Some(_tools) = tools_or_skip("refuses_to_overwrite_existing_same_name_file") else { return };
    let temp = tempfile::tempdir().expect("tempdir");
    let out_dir = temp.path().join("handoff-media");
    fs::create_dir_all(&out_dir).expect("create output directory");
    let sentinel = b"preexisting user file: must never be overwritten";
    fs::write(out_dir.join("B.mov"), sentinel).expect("write sentinel B.mov");
    fs::write(out_dir.join("keep.txt"), b"neighbor file").expect("write neighbor file");

    let error = prepare_handoff_media(&out_dir).expect_err("must refuse to overwrite existing B.mov");
    let message = format!("{error:#}");
    assert!(message.contains("B.mov"), "error should identify B.mov: {message}");
    assert!(message.contains("拒绝覆盖"), "error should state overwrite refusal: {message}");

    assert_eq!(fs::read(out_dir.join("B.mov")).expect("read sentinel"), sentinel);
    assert_eq!(fs::read(out_dir.join("keep.txt")).expect("read neighbor"), b"neighbor file");
    assert!(!out_dir.join("A.mov").exists(), "A.mov must not be created after conflict");
    assert!(!out_dir.join("M.wav").exists(), "M.wav must not be created after conflict");
    assert_eq!(
        directory_entries(&out_dir),
        BTreeSet::from(["B.mov".to_string(), "keep.txt".to_string()])
    );
    assert_no_staging_leftovers(&out_dir);
}

#[test]
#[cfg(unix)]
fn refuses_dangling_symlink_and_preserves_it() {
    use std::os::unix::fs::symlink;

    let Some(_tools) = tools_or_skip("refuses_dangling_symlink_and_preserves_it") else { return };
    let temp = tempfile::tempdir().expect("tempdir");
    let out_dir = temp.path().join("handoff-media");
    fs::create_dir_all(&out_dir).expect("create output directory");
    let dangling_target = out_dir.join("does-not-exist.mov");
    symlink(&dangling_target, out_dir.join("B.mov")).expect("create dangling symlink");

    let error = prepare_handoff_media(&out_dir).expect_err("dangling symlink must count as existing entry");
    let message = format!("{error:#}");
    assert!(message.contains("B.mov"), "error should identify B.mov: {message}");
    assert!(message.contains("拒绝覆盖"), "error should state overwrite refusal: {message}");
    let metadata = fs::symlink_metadata(out_dir.join("B.mov")).expect("symlink still present");
    assert!(metadata.file_type().is_symlink(), "dangling symlink must not be replaced");
    assert_eq!(fs::read_link(out_dir.join("B.mov")).expect("read link"), dangling_target);
    assert!(!out_dir.join("A.mov").exists());
    assert!(!out_dir.join(MUSIC_FILE).exists());
    assert_eq!(
        directory_entries(&out_dir),
        BTreeSet::from(["B.mov".to_string()])
    );
    assert_no_staging_leftovers(&out_dir);
}

#[test]
#[ignore = "manual: set CUTLINE_HANDOFF_MEDIA_DIR to generate reusable T01 media into an explicit directory"]
fn prepares_to_requested_directory() {
    let out_dir = PathBuf::from(
        std::env::var_os("CUTLINE_HANDOFF_MEDIA_DIR")
            .expect("set CUTLINE_HANDOFF_MEDIA_DIR to the desired output directory"),
    );
    let prepared = prepare_handoff_media(&out_dir).expect("prepare handoff media into requested directory");
    let report = support::handoff_media::verify_handoff_media(&prepared.paths).expect("verify prepared media");
    println!("output directory: {}", prepared.paths.directory.display());
    println!("reused: {:?}", prepared.reused);
    println!("A: {} ({}x{}, {} frames, {} samples)", prepared.paths.a.display(), report.a.width, report.a.height, report.a.frames, report.a.audio_samples);
    println!("B: {} ({}x{}, {} frames, {} samples)", prepared.paths.b.display(), report.b.width, report.b.height, report.b.frames, report.b.audio_samples);
    println!("M: {} ({} frames, {:.3}s)", prepared.paths.music.display(), report.music.frames, report.music.seconds);
    assert_eq!(report.a.pulse_starts, vec![75 * 1920, 775 * 1920]);
    assert_eq!(report.b.pulse_starts, vec![1075 * 1920]);
}
