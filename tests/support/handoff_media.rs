//! T01-B：调用本机 FFmpeg/FFprobe 生成并检查与 `expected.json` 对应的参考素材。
//!
//! 生成物只写入调用者指定的输出目录，不写入仓库。所有素材均由本模块按固定参数合成：
//! - `A.mov` / `B.mov`：1920x1080、25 fps、1500 帧、H.264；48 kHz 立体声 PCM 原声。
//!   画面带明显 A/B 色底、内置点阵字体的素材字母与源帧号；标记源帧整帧闪白一帧。
//!   原声为低电平基音，标记源帧替换为恰好一帧（1920 采样点）的高电平短音。
//! - `M.wav`：48000 Hz 立体声 16-bit PCM，1500 帧（60 秒）原创合成和弦测试信号。
//!
//! 仓库内没有现成可用的已授权音乐测试文件，因此这里不复制第三方素材；
//! `M.wav` 是模块内公式直接生成的无版权测试信号，可按 `docs/evidence/T01-B.md` 重建。

#![allow(dead_code)]

use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use serde_json::Value;

pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const FPS_NUM: u32 = 25;
pub const FPS_DEN: u32 = 1;
pub const FRAME_COUNT: usize = 1500;
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const SAMPLES_PER_FRAME: usize = 1920;
pub const AUDIO_SAMPLES: usize = FRAME_COUNT * SAMPLES_PER_FRAME;
pub const SECONDS: u32 = 60;

pub const LABEL_WIDTH: u32 = 480;
pub const LABEL_HEIGHT: u32 = 150;
pub const LABEL_X: u32 = 40;
pub const LABEL_Y: u32 = 890;

pub const MUSIC_FILE: &str = "M.wav";
pub const MUSIC_FRAMES: usize = FRAME_COUNT;
pub const MUSIC_SAMPLES: usize = MUSIC_FRAMES * SAMPLES_PER_FRAME;

#[derive(Debug, Clone, Copy)]
pub struct SourceAssetSpec {
    pub code: &'static str,
    pub file_name: &'static str,
    pub background_hex: &'static str,
    pub background_rgb: [u8; 3],
    pub accent_rgb: [u8; 3],
    pub base_hz: f32,
    pub marker_hz: f32,
    pub markers: &'static [usize],
}

pub const ASSET_A: SourceAssetSpec = SourceAssetSpec {
    code: "A",
    file_name: "A.mov",
    background_hex: "#123a8c",
    background_rgb: [18, 58, 140],
    accent_rgb: [96, 165, 250],
    base_hz: 220.0,
    marker_hz: 1000.0,
    markers: &[75, 775],
};

pub const ASSET_B: SourceAssetSpec = SourceAssetSpec {
    code: "B",
    file_name: "B.mov",
    background_hex: "#7a2e12",
    background_rgb: [122, 46, 18],
    accent_rgb: [251, 146, 60],
    base_hz: 330.0,
    marker_hz: 1500.0,
    markers: &[1075],
};

#[derive(Debug, Clone)]
pub struct HandoffMediaPaths {
    pub directory: PathBuf,
    pub a: PathBuf,
    pub b: PathBuf,
    pub music: PathBuf,
}

impl HandoffMediaPaths {
    pub fn in_directory(directory: &Path) -> Self {
        Self {
            directory: directory.to_path_buf(),
            a: directory.join(ASSET_A.file_name),
            b: directory.join(ASSET_B.file_name),
            music: directory.join(MUSIC_FILE),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreparedHandoffMedia {
    pub paths: HandoffMediaPaths,
    /// 按 A、B、M 顺序：`true` 表示复用通过校验的已有文件，没有重写。
    pub reused: [bool; 3],
}

#[derive(Debug, Clone)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl FfmpegTools {
    pub fn discover() -> anyhow::Result<Self> {
        let ffmpeg = env_program("FFMPEG", if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
        let ffprobe = env_program("FFPROBE", if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
        ensure!(
            tool_works(&ffmpeg, "-version"),
            "找不到可执行的 FFmpeg（{}）；请安装 FFmpeg 或设置 FFMPEG 环境变量",
            ffmpeg.display()
        );
        ensure!(
            tool_works(&ffprobe, "-version"),
            "找不到可执行的 FFprobe（{}）；请安装 FFmpeg 或设置 FFPROBE 环境变量",
            ffprobe.display()
        );
        Ok(Self { ffmpeg, ffprobe })
    }
}

fn env_program(key: &str, fallback: &str) -> PathBuf {
    match env::var_os(key).filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => PathBuf::from(fallback),
    }
}

fn tool_works(program: &Path, arg: &str) -> bool {
    Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[derive(Debug, Clone)]
pub struct VideoVerification {
    pub width: u32,
    pub height: u32,
    pub fps: String,
    pub frames: u64,
    pub start_time: f64,
    pub sample_rate: u32,
    pub channels: u32,
    pub audio_samples: usize,
    pub pulse_starts: Vec<usize>,
    pub checked_frames: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct MusicVerification {
    pub sample_rate: u32,
    pub channels: u32,
    pub frames: usize,
    pub seconds: f64,
}

#[derive(Debug, Clone)]
pub struct VerificationReport {
    pub a: VideoVerification,
    pub b: VideoVerification,
    pub music: MusicVerification,
}

pub fn verify_handoff_media(paths: &HandoffMediaPaths) -> anyhow::Result<VerificationReport> {
    let tools = FfmpegTools::discover()?;
    verify_handoff_media_with_tools(&tools, paths)
}

pub fn prepare_handoff_media(out_dir: &Path) -> anyhow::Result<PreparedHandoffMedia> {
    fs::create_dir_all(out_dir).with_context(|| format!("无法创建输出目录 {}", out_dir.display()))?;
    ensure!(out_dir.is_dir(), "输出路径不是目录：{}", out_dir.display());
    let tools = FfmpegTools::discover()?;
    let paths = HandoffMediaPaths::in_directory(out_dir);
    let targets = [&paths.a, &paths.b, &paths.music];

    let mut reused = [false; 3];
    let mut missing = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        match fs::symlink_metadata(target) {
            Ok(metadata) => {
                ensure!(
                    metadata.file_type().is_file(),
                    "{} 已存在且不是普通文件（包含符号链接）；拒绝覆盖",
                    target.display()
                );
                if let Err(error) = verify_single_with_tools(&tools, index, target) {
                    bail!(
                        "{} 已存在但不是通过 T01-B 校验的参考素材（{}）；拒绝覆盖已有文件，请换一个空输出目录",
                        target.display(),
                        error
                    );
                }
                reused[index] = true;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => missing.push(index),
            Err(error) => {
                return Err(error).with_context(|| format!("无法检查目标路径 {}", target.display()));
            }
        }
    }
    if missing.is_empty() {
        return Ok(PreparedHandoffMedia { paths, reused });
    }

    let staging = StagingDir::create(out_dir)?;
    for index in &missing {
        match *index {
            0 => generate_source_video(&tools, &ASSET_A, &staging.path.join(ASSET_A.file_name))?,
            1 => generate_source_video(&tools, &ASSET_B, &staging.path.join(ASSET_B.file_name))?,
            2 => generate_music_wav(&staging.path.join(MUSIC_FILE))?,
            _ => unreachable!(),
        }
    }

    // 先完整验证暂存文件，再安装到目标目录；任何失败都不触碰已有文件。
    for index in &missing {
        let target = match *index {
            0 => &staging.path.join(ASSET_A.file_name),
            1 => &staging.path.join(ASSET_B.file_name),
            2 => &staging.path.join(MUSIC_FILE),
            _ => unreachable!(),
        };
        verify_single_with_tools(&tools, *index, target)
            .with_context(|| format!("暂存素材 {} 未通过自检", target.display()))?;
    }

    let mut installed: Vec<PathBuf> = Vec::new();
    let install_result: anyhow::Result<()> = (|| {
        for index in &missing {
            let (staged_name, target) = match *index {
                0 => (ASSET_A.file_name, &paths.a),
                1 => (ASSET_B.file_name, &paths.b),
                2 => (MUSIC_FILE, &paths.music),
                _ => unreachable!(),
            };
            let source = staging.path.join(staged_name);
            let absent = matches!(
                fs::symlink_metadata(target),
                Err(error) if error.kind() == ErrorKind::NotFound
            );
            ensure!(absent, "安装前目标路径突然出现：{}；拒绝覆盖", target.display());
            fs::rename(&source, target)
                .with_context(|| format!("无法安装素材到 {}", target.display()))?;
            installed.push(target.clone());
        }
        Ok(())
    })();
    if let Err(error) = install_result {
        for path in installed {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }

    Ok(PreparedHandoffMedia { paths, reused })
}

struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    fn create(out_dir: &Path) -> anyhow::Result<Self> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        for attempt in 0..100u32 {
            let path = out_dir.join(format!(".handoff-prepare-{}-{nanos}-{attempt}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("无法创建暂存目录 {}", path.display()));
                }
            }
        }
        bail!("无法在 {} 中创建唯一的暂存目录", out_dir.display())
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn generate_source_video(tools: &FfmpegTools, spec: &SourceAssetSpec, output: &Path) -> anyhow::Result<()> {
    ensure!(!output.exists(), "暂存输出已存在：{}", output.display());
    let raw_audio = output.with_extension("audio.s16le");
    let pcm = synthesize_sync_audio(spec);
    fs::write(&raw_audio, pcm_i16_to_le_bytes(&pcm))
        .with_context(|| format!("无法写入临时原声 {}", raw_audio.display()))?;

    let flash_enable = spec
        .markers
        .iter()
        .map(|frame| format!("eq(n,{frame})"))
        .collect::<Vec<_>>()
        .join("+");
    let filter = format!(
        "[1:v]drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='{flash_enable}',format=yuv420p[bg];\
         [bg][0:v]overlay=x={LABEL_X}:y={LABEL_Y}:shortest=1,format=yuv420p[outv]"
    );
    let mut command = Command::new(&tools.ffmpeg);
    command
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{LABEL_WIDTH}x{LABEL_HEIGHT}")])
        .args(["-r", &format!("{FPS_NUM}/{FPS_DEN}"), "-i", "pipe:0"])
        .args(["-f", "lavfi", "-i", &format!("color=c={}:s={WIDTH}x{HEIGHT}:r={FPS_NUM}/{FPS_DEN}:d={SECONDS}", spec.background_hex)])
        .args(["-f", "s16le", "-ar", &SAMPLE_RATE.to_string(), "-ac", "2", "-i"])
        .arg(&raw_audio)
        .args(["-filter_complex", &filter])
        .args(["-map", "[outv]", "-map", "2:a:0"])
        .args(["-frames:v", &FRAME_COUNT.to_string()])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "24", "-pix_fmt", "yuv420p", "-g", "250"])
        .args(["-c:a", "pcm_s16le", "-ar", &SAMPLE_RATE.to_string(), "-ac", "2"])
        .args(["-map_metadata", "-1", "-movflags", "+faststart"])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = command.spawn().context("无法启动 FFmpeg 生成源素材")?;
    let mut stdin = child.stdin.take().context("无法打开 FFmpeg 标准输入")?;
    let base = render_label_base(spec);
    let mut frame_buffer = vec![0u8; (LABEL_WIDTH * LABEL_HEIGHT * 3) as usize];
    let mut write_error: Option<anyhow::Error> = None;
    for frame in 0..FRAME_COUNT {
        render_label_frame(spec, frame, &base, &mut frame_buffer);
        if let Err(error) = stdin.write_all(&frame_buffer) {
            write_error = Some(anyhow::Error::new(error).context("写入 FFmpeg 标签帧失败"));
            break;
        }
    }
    drop(stdin);
    let finished = child.wait_with_output().context("等待 FFmpeg 生成源素材失败")?;
    let _ = fs::remove_file(&raw_audio);
    if let Some(error) = write_error {
        return Err(error);
    }
    if !finished.status.success() {
        bail!(
            "FFmpeg 生成 {} 失败：{}",
            spec.file_name,
            stderr_tail(&finished.stderr)
        );
    }
    Ok(())
}

fn pcm_i16_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn generate_music_wav(output: &Path) -> anyhow::Result<()> {
    ensure!(!output.exists(), "暂存输出已存在：{}", output.display());
    let pcm = synthesize_music_pcm();
    write_wav_pcm16_stereo(output, &pcm)
}

pub fn wav_bytes_pcm16_stereo(samples: &[i16]) -> anyhow::Result<Vec<u8>> {
    ensure!(samples.len() % CHANNELS == 0, "立体声 PCM 采样数必须是声道数的整数倍");
    let data_bytes = u32::try_from(samples.len() * 2).context("PCM 数据超出 WAV 32 位长度限制")?;
    let riff_size = 36u32.checked_add(data_bytes).context("WAV 文件超出 32 位长度限制")?;
    let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&(CHANNELS as u16).to_le_bytes());
    bytes.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&(SAMPLE_RATE * (CHANNELS as u32) * 2).to_le_bytes());
    bytes.extend_from_slice(&((CHANNELS as u16) * 2).to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(bytes)
}

pub fn write_wav_pcm16_stereo(path: &Path, samples: &[i16]) -> anyhow::Result<()> {
    let bytes = wav_bytes_pcm16_stereo(samples)?;
    fs::write(path, bytes).with_context(|| format!("无法写入 WAV {}", path.display()))
}

pub fn synthesize_sync_audio(spec: &SourceAssetSpec) -> Vec<i16> {
    let mut samples = Vec::with_capacity(AUDIO_SAMPLES * CHANNELS);
    for frame in 0..FRAME_COUNT {
        let is_marker = spec.markers.contains(&frame);
        for step in 0..SAMPLES_PER_FRAME {
            let value = if is_marker {
                // 从 cos(0)=1 开始、整帧结束时仍接近峰值的短音，边界采样点都高于检测阈值。
                0.80 * (std::f32::consts::TAU * spec.marker_hz * step as f32 / SAMPLE_RATE as f32).cos()
            } else {
                let t = (frame * SAMPLES_PER_FRAME + step) as f32 / SAMPLE_RATE as f32;
                0.03 * (std::f32::consts::TAU * spec.base_hz * t).sin()
            };
            let pcm = to_pcm16(value);
            samples.push(pcm);
            samples.push(pcm);
        }
    }
    samples
}

const MUSIC_CHORDS: [[f32; 3]; 4] = [
    [261.63, 329.63, 392.00],
    [220.00, 261.63, 329.63],
    [174.61, 220.00, 261.63],
    [196.00, 246.94, 293.66],
];

pub fn synthesize_music_pcm() -> Vec<i16> {
    let mut samples = Vec::with_capacity(MUSIC_SAMPLES * CHANNELS);
    for index in 0..MUSIC_SAMPLES {
        let (left, right) = synth_music_frame(index);
        samples.push(left);
        samples.push(right);
    }
    samples
}

fn synth_music_frame(index: usize) -> (i16, i16) {
    let chord_len = 4 * SAMPLE_RATE as usize;
    let chord = &MUSIC_CHORDS[(index / chord_len) % MUSIC_CHORDS.len()];
    let t = index as f32 / SAMPLE_RATE as f32;
    let mut left = 0.0f32;
    let mut right = 0.0f32;
    for (tone, frequency) in chord.iter().enumerate() {
        let phase = std::f32::consts::TAU * frequency * t + tone as f32 * 0.4;
        left += 0.07 * phase.sin();
        right += 0.07 * (phase + 0.35).sin();
    }
    (to_pcm16(left), to_pcm16(right))
}

fn to_pcm16(value: f32) -> i16 {
    (value * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

fn glyph_rows(character: char) -> Option<[u8; 7]> {
    // 内置 5x7 点阵字体，避免依赖系统字体或 FFmpeg drawtext/freetype。
    let rows: [&str; 7] = match character {
        '0' => ["01110", "10001", "10011", "10101", "11001", "10001", "01110"],
        '1' => ["00100", "01100", "00100", "00100", "00100", "00100", "01110"],
        '2' => ["01110", "10001", "00001", "00010", "00100", "01000", "11111"],
        '3' => ["11110", "00001", "00001", "01110", "00001", "00001", "11110"],
        '4' => ["00010", "00110", "01010", "10010", "11111", "00010", "00010"],
        '5' => ["11111", "10000", "11110", "00001", "00001", "10001", "01110"],
        '6' => ["00110", "01000", "10000", "11110", "10001", "10001", "01110"],
        '7' => ["11111", "00001", "00010", "00100", "01000", "01000", "01000"],
        '8' => ["01110", "10001", "10001", "01110", "10001", "10001", "01110"],
        '9' => ["01110", "10001", "10001", "01111", "00001", "00010", "01100"],
        'A' => ["01110", "10001", "10001", "11111", "10001", "10001", "10001"],
        'B' => ["11110", "10001", "10001", "11110", "10001", "10001", "11110"],
        'E' => ["11111", "10000", "10000", "11110", "10000", "10000", "11111"],
        'F' => ["11111", "10000", "10000", "11110", "10000", "10000", "10000"],
        'M' => ["10001", "11011", "10101", "10101", "10001", "10001", "10001"],
        'R' => ["11110", "10001", "10001", "11110", "10100", "10010", "10001"],
        'S' => ["01111", "10000", "10000", "01110", "00001", "00001", "11110"],
        'C' => ["01110", "10001", "10000", "10000", "10000", "10001", "01110"],
        ' ' => ["00000", "00000", "00000", "00000", "00000", "00000", "00000"],
        _ => return None,
    };
    let mut out = [0u8; 7];
    for (row, bits) in rows.iter().enumerate() {
        let mut mask = 0u8;
        for (column, bit) in bits.bytes().enumerate() {
            if bit == b'1' {
                mask |= 1 << (4 - column);
            }
        }
        out[row] = mask;
    }
    Some(out)
}

fn fill_rect(buffer: &mut [u8], x: u32, y: u32, width: u32, height: u32, rgb: [u8; 3]) {
    let max_x = (x + width).min(LABEL_WIDTH);
    let max_y = (y + height).min(LABEL_HEIGHT);
    for row in y..max_y {
        for column in x..max_x {
            let offset = ((row * LABEL_WIDTH + column) * 3) as usize;
            buffer[offset] = rgb[0];
            buffer[offset + 1] = rgb[1];
            buffer[offset + 2] = rgb[2];
        }
    }
}

fn draw_glyph(buffer: &mut [u8], character: char, x: u32, y: u32, scale: u32, rgb: [u8; 3]) -> anyhow::Result<()> {
    let glyph = glyph_rows(character).with_context(|| format!("点阵字体缺少字符 `{character}`"))?;
    for (row, bits) in glyph.iter().enumerate() {
        for column in 0..5u32 {
            if bits & (1 << (4 - column)) != 0 {
                fill_rect(buffer, x + column * scale, y + row as u32 * scale, scale, scale, rgb);
            }
        }
    }
    let advance = 6 * scale;
    ensure!(
        x + advance <= LABEL_WIDTH && y + 7 * scale <= LABEL_HEIGHT,
        "标签文字 `{character}` 超出 {LABEL_WIDTH}x{LABEL_HEIGHT} 画布"
    );
    Ok(())
}

fn draw_text(buffer: &mut [u8], text: &str, x: u32, y: u32, scale: u32, rgb: [u8; 3], spacing: u32) -> anyhow::Result<()> {
    let mut cursor = x;
    for character in text.chars() {
        draw_glyph(buffer, character, cursor, y, scale, rgb)?;
        cursor += 5 * scale + spacing;
    }
    Ok(())
}

pub fn render_label_base(spec: &SourceAssetSpec) -> Vec<u8> {
    let mut buffer = vec![0u8; (LABEL_WIDTH * LABEL_HEIGHT * 3) as usize];
    fill_rect(&mut buffer, 0, 0, LABEL_WIDTH, LABEL_HEIGHT, [16, 22, 34]);
    fill_rect(&mut buffer, 0, 0, 14, LABEL_HEIGHT, spec.accent_rgb);
    fill_rect(&mut buffer, 14, 0, 1, LABEL_HEIGHT, [55, 65, 81]);
    let asset_letter = spec.code.chars().next().expect("asset code has one character");
    draw_glyph(&mut buffer, asset_letter, 32, 33, 12, [248, 250, 252]).expect("asset letter fits label");
    draw_text(&mut buffer, "FRAME", 126, 22, 4, [148, 163, 184], 4).expect("header fits label");
    draw_text(&mut buffer, "SRC", 398, 72, 4, spec.accent_rgb, 4).expect("source tag fits label");
    buffer
}

pub fn render_label_frame(_spec: &SourceAssetSpec, frame: usize, base: &[u8], output: &mut [u8]) {
    assert_eq!(base.len(), (LABEL_WIDTH * LABEL_HEIGHT * 3) as usize);
    assert_eq!(output.len(), base.len());
    output.copy_from_slice(base);
    let digits = format!("{frame:04}");
    draw_text(output, &digits, 126, 64, 10, [248, 250, 252], 10).expect("frame digits fit label");
}

pub fn verify_handoff_media_with_tools(tools: &FfmpegTools, paths: &HandoffMediaPaths) -> anyhow::Result<VerificationReport> {
    let a = verify_source_video(tools, &ASSET_A, &paths.a)?;
    let b = verify_source_video(tools, &ASSET_B, &paths.b)?;
    let music = verify_music(tools, &paths.music)?;
    Ok(VerificationReport { a, b, music })
}

fn verify_single_with_tools(tools: &FfmpegTools, index: usize, path: &Path) -> anyhow::Result<()> {
    match index {
        0 => verify_source_video(tools, &ASSET_A, path).map(|_| ()),
        1 => verify_source_video(tools, &ASSET_B, path).map(|_| ()),
        2 => verify_music(tools, path).map(|_| ()),
        _ => bail!("未知素材索引 {index}"),
    }
}

fn run_capture(command: &mut Command, label: &str) -> anyhow::Result<std::process::Output> {
    let output = command.output().with_context(|| format!("无法启动 {label}"))?;
    if !output.status.success() {
        bail!("{label} 执行失败：{}", stderr_tail(&output.stderr));
    }
    Ok(output)
}

fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(12);
    lines[start..].join("\n")
}

fn probe(tools: &FfmpegTools, path: &Path) -> anyhow::Result<Value> {
    let output = run_capture(
        Command::new(&tools.ffprobe)
            .args([
                "-v",
                "error",
                "-count_frames",
                "-show_entries",
                "format=format_name,duration,start_time:stream=index,codec_type,codec_name,width,height,pix_fmt,avg_frame_rate,r_frame_rate,time_base,start_pts,start_time,duration,nb_frames,nb_read_frames,sample_rate,channels,channel_layout,duration_ts",
                "-of",
                "json",
            ])
            .arg(path),
        "ffprobe",
    )?;
    serde_json::from_slice(&output.stdout).context("ffprobe 返回的 JSON 无法解析")
}

fn stream_by_type<'a>(probe: &'a Value, codec_type: &str) -> anyhow::Result<&'a Value> {
    let streams = probe["streams"].as_array().context("ffprobe 缺少 streams 数组")?;
    let matches: Vec<&Value> = streams.iter().filter(|stream| stream["codec_type"] == codec_type).collect();
    ensure!(matches.len() == 1, "期望恰好 1 条 {codec_type} 流，实际 {}", matches.len());
    Ok(matches[0])
}

fn parse_rate(value: &Value) -> Option<(i64, i64)> {
    let raw = value.as_str()?;
    let (num, den) = raw.split_once('/')?;
    Some((num.parse().ok()?, den.parse().ok()?))
}

fn parse_f64_field(stream: &Value, key: &str, label: &str) -> anyhow::Result<f64> {
    stream[key]
        .as_str()
        .with_context(|| format!("{label} 缺少 {key} 字符串字段"))?
        .parse::<f64>()
        .with_context(|| format!("{label} 的 {key} 不是数字"))
}

fn verify_source_video(tools: &FfmpegTools, spec: &SourceAssetSpec, path: &Path) -> anyhow::Result<VideoVerification> {
    ensure!(path.is_file(), "缺少视频素材 {}", path.display());
    let probe = probe(tools, path)?;
    let video = stream_by_type(&probe, "video")?;
    let audio = stream_by_type(&probe, "audio")?;

    ensure!(video["codec_name"] == "h264", "{} 视频编码应为 h264", path.display());
    ensure!(video["width"].as_u64() == Some(u64::from(WIDTH)), "{} 宽度应为 {WIDTH}", path.display());
    ensure!(video["height"].as_u64() == Some(u64::from(HEIGHT)), "{} 高度应为 {HEIGHT}", path.display());
    ensure!(video["avg_frame_rate"].as_str() == Some("25/1"), "{} avg_frame_rate 应为 25/1", path.display());
    ensure!(video["r_frame_rate"].as_str() == Some("25/1"), "{} r_frame_rate 应为 25/1", path.display());
    ensure!(parse_rate(&video["avg_frame_rate"]) == Some((25, 1)), "{} 帧率不是 25/1", path.display());
    ensure!(video["start_pts"].as_i64() == Some(0), "{} 视频 start_pts 应为 0", path.display());
    let video_start_time = parse_f64_field(video, "start_time", "视频流")?;
    ensure!(video_start_time.abs() < 1e-6, "{} 首帧偏移应为 0 秒，实际 {video_start_time}", path.display());
    let video_duration = parse_f64_field(video, "duration", "视频流")?;
    ensure!((video_duration - 60.0).abs() < 1e-3, "{} 视频时长应为 60 秒，实际 {video_duration}", path.display());
    let frames = video["nb_read_frames"]
        .as_str()
        .context("ffprobe 未返回 nb_read_frames")?
        .parse::<u64>()
        .context("nb_read_frames 不是整数")?;
    ensure!(frames == FRAME_COUNT as u64, "{} 实际解码帧数应为 {FRAME_COUNT}，实际 {frames}", path.display());

    ensure!(audio["codec_name"] == "pcm_s16le", "{} 原声应为 pcm_s16le", path.display());
    ensure!(audio["sample_rate"].as_str() == Some("48000"), "{} 采样率应为 48000", path.display());
    ensure!(audio["channels"].as_u64() == Some(2), "{} 声道数应为 2", path.display());
    ensure!(audio["start_pts"].as_i64() == Some(0), "{} 音频 start_pts 应为 0", path.display());
    let audio_start_time = parse_f64_field(audio, "start_time", "音频流")?;
    ensure!(audio_start_time.abs() < 1e-6, "{} 音频首采样偏移应为 0 秒，实际 {audio_start_time}", path.display());
    let audio_duration = parse_f64_field(audio, "duration", "音频流")?;
    ensure!((audio_duration - 60.0).abs() < 1e-3, "{} 音频时长应为 60 秒，实际 {audio_duration}", path.display());

    let mut checked_indices = vec![0usize, FRAME_COUNT - 1];
    for &marker in spec.markers {
        ensure!(marker > 0 && marker + 1 < FRAME_COUNT, "标记帧 {marker} 需要相邻帧可检查");
        checked_indices.extend([marker - 1, marker, marker + 1]);
    }
    checked_indices.sort_unstable();
    checked_indices.dedup();
    let extracted = extract_rgb_frames(tools, path, &checked_indices)?;
    verify_video_frames(spec, path, &checked_indices, &extracted)?;

    let pcm = decode_pcm(tools, path)?;
    ensure!(pcm.len() == AUDIO_SAMPLES * CHANNELS, "{} 解码后应有 {} 个立体声采样点，实际 {}", path.display(), AUDIO_SAMPLES, pcm.len() / CHANNELS);
    let (left, right) = split_stereo(&pcm);
    let expected_pulses: Vec<usize> = spec.markers.iter().map(|frame| frame * SAMPLES_PER_FRAME).collect();
    let left_pulses = verify_channel_pulses(&left, &expected_pulses, path)?;
    let right_pulses = verify_channel_pulses(&right, &expected_pulses, path)?;
    ensure!(right_pulses == left_pulses, "{} 右声道标记位置与左声道不一致：{:?}", path.display(), right_pulses);
    let pulse_starts = left_pulses;
    let outside_peak = max_abs_excluding(&left, &expected_pulses);
    ensure!(outside_peak < 4_000, "{} 标记之外出现异常高电平 {outside_peak}", path.display());

    Ok(VideoVerification {
        width: WIDTH,
        height: HEIGHT,
        fps: "25/1".into(),
        frames,
        start_time: video_start_time.max(audio_start_time),
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS as u32,
        audio_samples: pcm.len() / CHANNELS,
        pulse_starts,
        checked_frames: checked_indices,
    })
}

fn extract_rgb_frames(tools: &FfmpegTools, path: &Path, indices: &[usize]) -> anyhow::Result<Vec<Vec<u8>>> {
    let expression = indices.iter().map(|frame| format!("eq(n,{frame})")).collect::<Vec<_>>().join("+");
    let filter = format!("select='{expression}'");
    let output = run_capture(
        Command::new(&tools.ffmpeg).args(["-v", "error", "-i"]).arg(path).args([
            "-vf",
            &filter,
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ]),
        "ffmpeg 抽帧",
    )?;
    let frame_size = (WIDTH * HEIGHT * 3) as usize;
    ensure!(
        output.stdout.len() == frame_size * indices.len(),
        "{} 抽帧期望 {} 帧（{} 字节），实际 {} 字节",
        path.display(),
        indices.len(),
        frame_size * indices.len(),
        output.stdout.len()
    );
    Ok(output.stdout.chunks_exact(frame_size).map(|chunk| chunk.to_vec()).collect())
}

fn verify_video_frames(spec: &SourceAssetSpec, path: &Path, indices: &[usize], frames: &[Vec<u8>]) -> anyhow::Result<()> {
    ensure!(indices.len() == frames.len(), "抽帧数量与请求不一致");
    let mut banner_samples: Vec<(usize, Vec<u8>)> = Vec::new();
    for (index, frame) in indices.iter().zip(frames) {
        ensure!(frame.len() == (WIDTH * HEIGHT * 3) as usize, "抽出的帧尺寸不正确");
        let is_marker = spec.markers.contains(index);
        let mut white = 0usize;
        let mut total = 0usize;
        let mut sums = [0u64; 3];
        for y in (0..800usize).step_by(8) {
            for x in (0..WIDTH as usize).step_by(8) {
                let offset = (y * WIDTH as usize + x) * 3;
                let (r, g, b) = (frame[offset], frame[offset + 1], frame[offset + 2]);
                total += 1;
                sums[0] += u64::from(r);
                sums[1] += u64::from(g);
                sums[2] += u64::from(b);
                if r > 230 && g > 230 && b > 230 {
                    white += 1;
                }
            }
        }
        ensure!(total > 0, "抽帧采样为空");
        let mean = [sums[0] as f64 / total as f64, sums[1] as f64 / total as f64, sums[2] as f64 / total as f64];
        if is_marker {
            let white_fraction = white as f64 / total as f64;
            ensure!(
                white_fraction >= 0.98,
                "{} 源帧 {index} 应为单帧闪白，白色比例仅 {:.3}",
                path.display(),
                white_fraction
            );
            ensure!(
                mean.iter().all(|channel| *channel > 235.0),
                "{} 源帧 {index} 闪白平均亮度不足：{mean:?}",
                path.display()
            );
        } else {
            ensure!(
                white == 0,
                "{} 源帧 {index} 不应闪白（抽到 {white} 个白像素）",
                path.display()
            );
            if spec.code == "A" {
                ensure!(
                    mean[2] > mean[0] + 40.0 && mean[2] > mean[1] + 20.0,
                    "{} 源帧 {index} 应显示 A 的蓝色底，实际均值 {mean:?}",
                    path.display()
                );
            } else {
                ensure!(
                    mean[0] > mean[2] + 40.0 && mean[0] > mean[1] + 20.0,
                    "{} 源帧 {index} 应显示 B 的橙色底，实际均值 {mean:?}",
                    path.display()
                );
            }
            for channel in 0..3 {
                let target = f64::from(spec.background_rgb[channel]);
                ensure!(
                    (mean[channel] - target).abs() <= 28.0,
                    "{} 源帧 {index} 背景色通道 {channel} 偏离目标 {target}，实际 {:.1}",
                    path.display(),
                    mean[channel]
                );
            }
        }

        let banner = crop_banner(frame);
        let bright = banner.chunks_exact(3).filter(|pixel| pixel.iter().map(|v| u32::from(*v)).sum::<u32>() > 540).count();
        let dark = banner.chunks_exact(3).filter(|pixel| pixel.iter().map(|v| u32::from(*v)).sum::<u32>() < 135).count();
        ensure!(
            bright > 500 && dark > 20_000,
            "{} 源帧 {index} 的标签区应同时包含亮文字与深色底（亮 {bright}，暗 {dark}）",
            path.display()
        );
        let letter_region = crop_region(frame, LABEL_X + 32, LABEL_Y + 33, 60, 84);
        let letter_bright = letter_region
            .chunks_exact(3)
            .filter(|pixel| pixel.iter().map(|v| u32::from(*v)).sum::<u32>() > 600)
            .count();
        ensure!(
            letter_bright > 1_500,
            "{} 源帧 {index} 的素材字母 {} 应清晰可见（亮点 {letter_bright}）",
            path.display(),
            spec.code
        );
        banner_samples.push((*index, banner));
    }

    let mut compared_label = false;
    for left in 0..banner_samples.len() {
        for right in left + 1..banner_samples.len() {
            let (left_index, left_banner) = &banner_samples[left];
            let (right_index, right_banner) = &banner_samples[right];
            if left_index.abs_diff(*right_index) >= 2 {
                let differing = left_banner
                    .chunks_exact(3)
                    .zip(right_banner.chunks_exact(3))
                    .filter(|(a, b)| {
                        a.iter().zip(b.iter()).map(|(x, y)| u32::from(*x).abs_diff(u32::from(*y))).sum::<u32>() > 90
                    })
                    .count();
                ensure!(
                    differing > 100,
                    "{} 源帧 {left_index} 与 {right_index} 的源帧号标签应发生变化（仅 {differing} 像素不同）",
                    path.display()
                );
                compared_label = true;
                break;
            }
        }
        if compared_label {
            break;
        }
    }
    ensure!(compared_label, "{} 缺少可比较的两个源帧号标签", path.display());
    Ok(())
}

fn crop_region(frame: &[u8], x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 3) as usize);
    for row in y..y + height {
        let start = ((row * WIDTH + x) * 3) as usize;
        let end = start + (width * 3) as usize;
        out.extend_from_slice(&frame[start..end]);
    }
    out
}

fn crop_banner(frame: &[u8]) -> Vec<u8> {
    crop_region(frame, LABEL_X, LABEL_Y, LABEL_WIDTH, LABEL_HEIGHT)
}

fn decode_pcm(tools: &FfmpegTools, path: &Path) -> anyhow::Result<Vec<i16>> {
    let output = run_capture(
        Command::new(&tools.ffmpeg).args(["-v", "error", "-i"]).arg(path).args([
            "-map",
            "0:a:0",
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ]),
        "ffmpeg 解码音频",
    )?;
    ensure!(output.stdout.len() % 4 == 0, "{} 解码后的 PCM 字节数不是立体声 16-bit 帧的倍数", path.display());
    Ok(output
        .stdout
        .chunks_exact(2)
        .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
        .collect())
}

fn split_stereo(interleaved: &[i16]) -> (Vec<i16>, Vec<i16>) {
    let mut left = Vec::with_capacity(interleaved.len() / 2);
    let mut right = Vec::with_capacity(interleaved.len() / 2);
    for pair in interleaved.chunks_exact(2) {
        left.push(pair[0]);
        right.push(pair[1]);
    }
    (left, right)
}

fn pulse_ranges(channel: &[i16], threshold: u16, max_gap: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for (index, sample) in channel.iter().enumerate() {
        if sample.unsigned_abs() < threshold {
            continue;
        }
        match current {
            None => current = Some((index, index)),
            Some((start, last)) if index <= last + max_gap => current = Some((start, index)),
            Some(range) => {
                ranges.push(range);
                current = Some((index, index));
            }
        }
    }
    if let Some(range) = current {
        ranges.push(range);
    }
    ranges
}

fn verify_channel_pulses(channel: &[i16], expected_starts: &[usize], path: &Path) -> anyhow::Result<Vec<usize>> {
    // 1 kHz/1.5 kHz 短音经过零交点时单个采样会短暂低于阈值，因此允许最多 64 个采样的空隙。
    let ranges = pulse_ranges(channel, 12_000, 64);
    ensure!(
        ranges.len() == expected_starts.len(),
        "{} 检出 {} 个声音标记，期望 {} 个：{:?}",
        path.display(),
        ranges.len(),
        expected_starts.len(),
        ranges
    );
    for (range, expected) in ranges.iter().zip(expected_starts) {
        ensure!(
            range.0 == *expected,
            "{} 声音标记起点应为采样 {expected}，实际 {}",
            path.display(),
            range.0
        );
        ensure!(
            range.1 == expected + SAMPLES_PER_FRAME - 1,
            "{} 声音标记应恰好覆盖一帧 {} 个采样，实际覆盖 {}..={}（{} 个）",
            path.display(),
            SAMPLES_PER_FRAME,
            range.0,
            range.1,
            range.1 - range.0 + 1
        );
        ensure!(
            channel[*expected].unsigned_abs() >= 12_000,
            "{} 声音标记首采样应超过阈值",
            path.display()
        );
        if *expected > 0 {
            ensure!(
                channel[*expected - 1].unsigned_abs() < 12_000,
                "{} 声音标记前一采样应低于阈值",
                path.display()
            );
        }
    }
    Ok(ranges.into_iter().map(|(start, _)| start).collect())
}

fn max_abs_excluding(channel: &[i16], pulses: &[usize]) -> u16 {
    let mut peak = 0u16;
    for (index, sample) in channel.iter().enumerate() {
        let in_pulse = pulses
            .iter()
            .any(|start| index >= *start && index < *start + SAMPLES_PER_FRAME);
        if !in_pulse {
            peak = peak.max(sample.unsigned_abs());
        }
    }
    peak
}

fn verify_music(tools: &FfmpegTools, path: &Path) -> anyhow::Result<MusicVerification> {
    ensure!(path.is_file(), "缺少配乐素材 {}", path.display());
    let probe = probe(tools, path)?;
    let streams = probe["streams"].as_array().context("ffprobe 缺少 streams 数组")?;
    ensure!(streams.len() == 1, "{} 应只包含一条音频流", path.display());
    let audio = &streams[0];
    ensure!(audio["codec_type"] == "audio", "{} 应为纯音频文件", path.display());
    ensure!(audio["codec_name"] == "pcm_s16le", "{} 应为 pcm_s16le WAV", path.display());
    ensure!(audio["sample_rate"].as_str() == Some("48000"), "{} 采样率应为 48000", path.display());
    ensure!(audio["channels"].as_u64() == Some(2), "{} 声道数应为 2", path.display());
    if let Some(start_time) = audio["start_time"].as_str().or_else(|| probe["format"]["start_time"].as_str()) {
        let start_time = start_time
            .parse::<f64>()
            .with_context(|| format!("{} 的 start_time 不是数字", path.display()))?;
        ensure!(start_time.abs() < 1e-6, "{} 起始时间应为 0，实际 {start_time}", path.display());
    }
    if let Some(duration_ts) = audio["duration_ts"].as_u64() {
        ensure!(
            duration_ts == MUSIC_SAMPLES as u64,
            "{} duration_ts 应为 {MUSIC_SAMPLES}，实际 {duration_ts}",
            path.display()
        );
    }

    let fmt = &probe["format"];
    let format_name = fmt["format_name"].as_str().unwrap_or("");
    ensure!(format_name.split(',').any(|name| name == "wav"), "{} 应为 WAV 容器，实际 {format_name}", path.display());
    let duration = fmt["duration"].as_str().and_then(|value| value.parse::<f64>().ok()).context("WAV 缺少 duration")?;
    ensure!((duration - 60.0).abs() < 1e-3, "{} 时长应为 60 秒，实际 {duration}", path.display());

    let pcm = decode_pcm(tools, path)?;
    let frames = pcm.len() / CHANNELS;
    ensure!(frames == MUSIC_SAMPLES, "{} 应有 {MUSIC_SAMPLES} 个采样帧，实际 {frames}", path.display());
    for index in [0usize, 1, 479, 1234, 191_999, 192_000, 960_000, 1_920_000, MUSIC_SAMPLES - 1] {
        let (want_left, want_right) = synth_music_frame(index);
        let got_left = pcm[index * 2];
        let got_right = pcm[index * 2 + 1];
        ensure!(
            got_left == want_left && got_right == want_right,
            "{} 在采样 {index} 的波形与合成参数不一致（期望 {want_left}/{want_right}，实际 {got_left}/{got_right}）",
            path.display()
        );
    }
    let (left, right) = split_stereo(&pcm);
    let rms = |channel: &[i16]| -> f64 {
        let sum: f64 = channel
            .iter()
            .map(|sample| {
                let normalized = f64::from(*sample) / 32768.0;
                normalized * normalized
            })
            .sum();
        (sum / channel.len() as f64).sqrt()
    };
    let left_rms = rms(&left);
    let right_rms = rms(&right);
    ensure!(
        (0.05..0.25).contains(&left_rms) && (0.05..0.25).contains(&right_rms),
        "{} 配乐 RMS 超出预期：左 {left_rms:.4}，右 {right_rms:.4}",
        path.display()
    );
    let peak = left
        .iter()
        .chain(right.iter())
        .map(|sample| sample.unsigned_abs())
        .max()
        .unwrap_or(0);
    ensure!(peak < 16_384, "{} 配乐峰值过高：{peak}", path.display());

    Ok(MusicVerification {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS as u32,
        frames,
        seconds: duration,
    })
}
