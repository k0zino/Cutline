//! T01-C：用 Cutline 当前支持的导入与编辑操作建立隔离测试项目，并与 T01-A 期望表比较。
//!
//! 只使用已有公开能力：`agent::import_video_staged`、`audio::import`、`project::plan`、
//! `render::export_fcpxml` 与 `render::export_srt`。本模块不修复导出器或项目模型；
//! 与期望表不一致的地方写入 `comparisons` / `differences` 报告供 T02–T04 调查。
//!
//! 输出目录必须为空或尚不存在，避免覆盖已有工程、原素材或导出文件。

#![allow(dead_code)]

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use cutline::{
    agent,
    audio::{self, CueOp, Input as SoundInput},
    media::Engines,
    project::{
        self, CaptionColor, CaptionOp, CaptionPosition, CaptionStyle, Edit, Operation, OverlayMode, OverlayOp,
        OverlaySourceInput, Status, Turn,
    },
    render,
    store::Store,
};

use super::handoff_media::{HandoffMediaPaths, prepare_handoff_media};

const EXPECTED_JSON: &str = include_str!("../fixtures/handoff/v1/expected.json");
const FPS: f64 = 25.0;

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub id: String,
    /// `match`、`mismatch` 或 `unsupported`。
    pub status: String,
    pub expected: Value,
    pub actual: Value,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Difference {
    pub id: String,
    pub expected: Value,
    pub actual: Value,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoffReport {
    pub schema_version: u32,
    pub generated_by: String,
    pub expected_fixture: String,
    pub project: Value,
    pub revision: Value,
    pub media_input: Value,
    pub project_media: Value,
    pub timeline: Value,
    pub exports: Value,
    pub comparisons: Vec<Comparison>,
    pub differences: Vec<Difference>,
}

#[derive(Debug, Clone)]
pub struct HandoffBundle {
    pub out_dir: PathBuf,
    pub media: HandoffMediaPaths,
    pub data_dir: PathBuf,
    pub project_workspace: PathBuf,
    pub project_id: String,
    pub revision_id: String,
    pub fcpxml_path: PathBuf,
    pub srt_path: PathBuf,
    pub report_path: PathBuf,
    pub report: HandoffReport,
}

fn ensure_empty_output_dir(out_dir: &Path) -> anyhow::Result<()> {
    if out_dir.exists() {
        ensure!(out_dir.is_dir(), "输出路径不是目录：{}", out_dir.display());
        let mut entries = fs::read_dir(out_dir).with_context(|| format!("无法读取输出目录 {}", out_dir.display()))?;
        if entries.next().is_some() {
            bail!("输出目录 {} 非空；为保护已有工程与原始素材，请指定新的空目录", out_dir.display());
        }
    } else {
        fs::create_dir_all(out_dir).with_context(|| format!("无法创建输出目录 {}", out_dir.display()))?;
    }
    Ok(())
}

pub async fn build_handoff_project_bundle(out_dir: &Path) -> anyhow::Result<HandoffBundle> {
    ensure_empty_output_dir(out_dir)?;
    let media_out = out_dir.join("media");
    let prepared = prepare_handoff_media(&media_out)?;
    let data_dir = out_dir.join("data");
    let engines = Engines::from_env();
    let store = Store::open(&data_dir)?;
    let created = store.create("T01-C handoff fixture".into()).await?;
    let project_id = created.id;
    let workspace = store.get(project_id).await.context("新建项目后无法打开工作区")?;
    let media_dir = workspace.dir.join("media");
    fs::create_dir_all(&media_dir)?;

    // 通过正式导入路径复制入隔离工作区：A/B 走视频规范化与探测，M 走 Sound 导入与分析。
    let mut imported_assets = Vec::new();
    for source in [&prepared.paths.a, &prepared.paths.b] {
        let file_name = source.file_name().and_then(|name| name.to_str()).context("素材文件名不可读")?;
        let incoming = tempfile::Builder::new()
            .prefix(".t01c-import-")
            .tempfile_in(&media_dir)
            .context("无法创建导入临时文件")?;
        fs::copy(source, incoming.path())
            .with_context(|| format!("无法复制样片 {} 到隔离工作区", source.display()))?;
        let (_, asset) = agent::import_video_staged(&engines, &workspace, incoming, file_name.to_string(), "mov".into())
            .await
            .with_context(|| format!("导入视频 {file_name} 失败"))?;
        imported_assets.push(asset);
    }
    ensure!(imported_assets.len() == 2, "应导入 A/B 两个视频素材");
    let music_bytes = fs::read(&prepared.paths.music)
        .with_context(|| format!("无法读取配乐 {}", prepared.paths.music.display()))?;
    let sound = audio::import(
        &engines,
        &workspace,
        SoundInput {
            name: "M.wav".into(),
            bytes: music_bytes,
            credit: None,
            synth: None,
            workspace_rel: None,
        },
        None,
    )
    .await
    .context("导入配乐 M.wav 失败")?;

    let project_before = workspace.snapshot().await;
    ensure!(project_before.assets.len() == 2, "导入后应只有 A、B 两个视频素材");
    ensure!(project_before.sounds.len() == 1, "导入后应只有 M 一个声音素材");
    ensure!(project_before.resolve_asset_id("a1").ok() == Some(imported_assets[0].id), "a1 应对应 A.mov");
    ensure!(project_before.resolve_asset_id("a2").ok() == Some(imported_assets[1].id), "a2 应对应 B.mov");
    ensure!(project_before.resolve_sound_id("s1").ok() == Some(sound.id), "s1 应对应 M.wav");

    let turn = Turn::new("T01-C 固定交接样片时间线".into(), None, None);
    workspace.begin(turn.clone(), CancellationToken::new()).await?;

    let edit = Edit {
        expected_revision: None,
        operations: vec![
            append("a1", 50, 550),
            append("a2", 100, 475),
            append("a1", 650, 1150),
            append("a2", 600, 1100),
        ],
        mix: None,
        cue_ops: vec![CueOp::Add {
            sound_id: "s1".into(),
            role: "music".into(),
            at_ms: 10_000,
            in_ms: 0,
            sync_ms: 0,
            duration_ms: 60_000,
            gain_db: -12.0,
            fade_in_ms: 0,
            fade_out_ms: 0,
        }],
        source_gain_db: None,
        duck_music: None,
        canvas: None,
        overlays: None,
        overlay_ops: vec![OverlayOp::Add {
            track: 1,
            source: OverlaySourceInput::Asset { id: "a2".into(), in_frame: 1125 },
            start_frame: 800,
            end_frame: 950,
            mode: OverlayMode::Pip,
            x: 72,
            y: 8,
            width_pct: 24,
            opacity: 100,
            fade_frames: 0,
            scale: 1.0,
            focus_x: 50,
            focus_y: 50,
            speed: 1.0,
            gain_db: -96.0,
        }],
        captions: None,
        caption_ops: vec![
            caption("今天讲三个问题", 100, 175),
            caption("打开设置，选择导出", 850, 925),
        ],
    };
    let revision = project::plan(&project_before, &turn, edit).context("用 plan() 生成固定版本失败")?;
    workspace
        .update(|project| {
            project.turn_mut(revision.turn_id)?.revision = Some(revision.id);
            project.current = Some(revision.id);
            project.revisions.push(revision.clone());
            Ok(())
        })
        .await
        .context("保存固定版本失败")?;
    workspace.finish(turn.id, Status::Done, None).await;
    let project_after = workspace.snapshot().await;

    let exports_dir = out_dir.join("exports");
    fs::create_dir_all(&exports_dir)?;
    let fcpxml_path = exports_dir.join("handoff.fcpxml");
    let srt_path = exports_dir.join("handoff.srt");
    let report_path = exports_dir.join("handoff-report.json");
    let fcpxml = render::export_fcpxml(&workspace, &project_after, &revision);
    let srt = render::export_srt(&revision);
    fs::write(&fcpxml_path, &fcpxml).with_context(|| format!("无法写入 {}", fcpxml_path.display()))?;
    fs::write(&srt_path, &srt).with_context(|| format!("无法写入 {}", srt_path.display()))?;

    let expected: Value = serde_json::from_str(EXPECTED_JSON).context("expected.json 无法解析")?;
    let mut comparisons = Vec::new();
    compare_project(&project_after, &revision, &workspace, &expected, &mut comparisons);
    compare_exports(&revision, &workspace, &fcpxml, &srt, &expected, &mut comparisons);
    let differences: Vec<Difference> = comparisons
        .iter()
        .filter(|comparison| comparison.status != "match")
        .map(|comparison| Difference {
            id: comparison.id.clone(),
            expected: comparison.expected.clone(),
            actual: comparison.actual.clone(),
            note: comparison.note.clone(),
            follow_up: comparison.follow_up.clone(),
        })
        .collect();

    let timeline = timeline_report(&project_after, &revision);
    let project_media = project_media_report(&project_after, &workspace);
    let report = HandoffReport {
        schema_version: 1,
        generated_by: "T01-C".into(),
        expected_fixture: "tests/fixtures/handoff/v1/expected.json".into(),
        project: json!({
            "id": project_after.id,
            "name": project_after.name,
            "workspace_dir": workspace.dir,
            "data_dir": data_dir,
        }),
        revision: json!({
            "id": revision.id,
            "number": revision.number,
            "parent": revision.parent,
            "frames": revision.frames,
            "last_frame": revision.frames - 1,
            "seconds": revision.frames as f64 * f64::from(revision.rate.den) / f64::from(revision.rate.num),
            "width": revision.width,
            "height": revision.height,
            "rate": format!("{}/{}", revision.rate.num, revision.rate.den),
            "focus_frame": revision.focus_frame,
        }),
        media_input: json!({
            "directory": prepared.paths.directory,
            "A": prepared.paths.a,
            "B": prepared.paths.b,
            "M": prepared.paths.music,
        }),
        project_media,
        timeline,
        exports: json!({
            "fcpxml": fcpxml_path,
            "srt": srt_path,
            "report": report_path,
        }),
        comparisons,
        differences,
    };
    let report_text = serde_json::to_string_pretty(&report)?;
    fs::write(&report_path, format!("{report_text}\n"))
        .with_context(|| format!("无法写入 {}", report_path.display()))?;

    Ok(HandoffBundle {
        out_dir: out_dir.to_path_buf(),
        media: prepared.paths,
        data_dir,
        project_workspace: workspace.dir.clone(),
        project_id: project_id.to_string(),
        revision_id: revision.id.to_string(),
        fcpxml_path,
        srt_path,
        report_path,
        report,
    })
}

fn append(asset_id: &str, in_frame: i64, out_frame: i64) -> Operation {
    Operation::Append {
        asset_id: asset_id.into(),
        in_frame,
        out_frame,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn caption(text: &str, start_frame: i64, end_frame: i64) -> CaptionOp {
    CaptionOp::Add {
        start_frame,
        end_frame,
        text: text.into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn timeline_report(project: &project::Project, revision: &project::Revision) -> Value {
    let clips: Vec<Value> = revision
        .clips
        .iter()
        .enumerate()
        .map(|(index, clip)| {
            let asset = project.asset(clip.asset_id).ok();
            json!({
                "id": format!("c{}", index + 1),
                "asset_alias": asset.map(|_| project.asset_alias(clip.asset_id)),
                "asset_id": clip.asset_id,
                "asset_name": asset.map(|asset| asset.name.clone()),
                "source": [clip.in_frame, clip.out_frame],
                "timeline": [clip.start_frame, clip.end_frame()],
                "duration_frames": clip.duration(),
                "linked_audio": clip.gain_db > -95.9 && asset.is_some_and(|asset| asset.has_audio),
            })
        })
        .collect();
    let overlays: Vec<Value> = revision
        .overlays
        .iter()
        .enumerate()
        .map(|(index, overlay)| {
            let (asset_id, in_frame) = match overlay.source {
                project::OverlaySource::Asset { id, in_frame } => (Some(id), in_frame),
                project::OverlaySource::Image { .. } => (None, 0),
            };
            let asset = asset_id.and_then(|id| project.asset(id).ok());
            json!({
                "id": format!("ov{}", index + 1),
                "asset_alias": asset.and_then(|_| asset_id.map(|id| project.asset_alias(id))),
                "asset_id": asset_id,
                "asset_name": asset.map(|asset| asset.name.clone()),
                "source_start_frame": in_frame,
                "duration_frames": overlay.duration(),
                "timeline": [overlay.start_frame, overlay.end_frame],
                "track_internal_upper_index": overlay.track,
                "track_global": overlay.track + 1,
                "muted": overlay.gain_db <= -95.9,
                "mode": match overlay.mode { OverlayMode::Pip => "picture_in_picture", _ => "other" },
            })
        })
        .collect();
    let captions: Vec<Value> = revision
        .captions
        .iter()
        .enumerate()
        .map(|(index, cap)| {
            json!({
                "id": format!("cap{}", index + 1),
                "timeline": [cap.start_frame, cap.end_frame],
                "text": cap.text,
                "editable": true,
            })
        })
        .collect();
    let audio: Vec<Value> = revision
        .mix
        .cues
        .iter()
        .enumerate()
        .map(|(index, cue)| {
            let sound = project.sound(cue.sound_id).ok();
            let at_frame = ms_to_frame(cue.at_ms);
            let duration_frames = ms_to_frame(cue.duration_ms);
            let in_frame = ms_to_frame(cue.in_ms);
            json!({
                "id": format!("music{}", index + 1),
                "asset_alias": sound.map(|_| project.sound_alias(cue.sound_id)),
                "sound_id": cue.sound_id,
                "asset_name": sound.map(|sound| sound.name.clone()),
                "source": [in_frame, in_frame + duration_frames],
                "timeline": [at_frame, at_frame + duration_frames],
                "at_ms": cue.at_ms,
                "duration_ms": cue.duration_ms,
                "in_ms": cue.in_ms,
                "gain_db": cue.gain_db,
                "role": format!("{:?}", cue.role).to_ascii_lowercase(),
                "independent": true,
            })
        })
        .collect();
    json!({
        "clips": clips,
        "overlays": overlays,
        "captions": captions,
        "audio": audio,
        "markers": [],
        "markers_note": "当前 Project/Revision 模型没有时间线同步标记字段",
    })
}

fn project_media_report(project: &project::Project, workspace: &cutline::store::Workspace) -> Value {
    let mut out = serde_json::Map::new();
    for asset in &project.assets {
        let path = workspace.source_path(asset);
        out.insert(
            asset.name.chars().next().unwrap_or('?').to_string(),
            json!({
                "kind": "video",
                "alias": project.asset_alias(asset.id),
                "asset_id": asset.id,
                "name": asset.name,
                "path": path,
                "exists": path.is_file(),
                "frames": asset.frames,
                "has_audio": asset.has_audio,
            }),
        );
    }
    for sound in &project.sounds {
        let path = workspace.sound_path(sound.id);
        out.insert(
            "M".into(),
            json!({
                "kind": "sound",
                "alias": project.sound_alias(sound.id),
                "sound_id": sound.id,
                "name": sound.name,
                "path": path,
                "exists": path.is_file(),
                "duration_ms": sound.analysis.duration_ms,
            }),
        );
    }
    Value::Object(out)
}

fn ms_to_frame(ms: u32) -> i64 {
    ((u64::from(ms) * 25 + 500) / 1000) as i64
}

fn asset_name_for_code(code: &str) -> Option<&'static str> {
    match code {
        "A" => Some("A.mov"),
        "B" => Some("B.mov"),
        "M" => Some("M.wav"),
        _ => None,
    }
}

fn add_comparison(
    comparisons: &mut Vec<Comparison>,
    id: impl Into<String>,
    passed: bool,
    expected: Value,
    actual: Value,
    note: impl Into<String>,
    follow_up: Option<&str>,
) {
    comparisons.push(Comparison {
        id: id.into(),
        status: if passed { "match".into() } else { "mismatch".into() },
        expected,
        actual,
        note: note.into(),
        follow_up: follow_up.map(str::to_string),
    });
}

fn add_unsupported(
    comparisons: &mut Vec<Comparison>,
    id: impl Into<String>,
    expected: Value,
    actual: Value,
    note: impl Into<String>,
    follow_up: Option<&str>,
) {
    comparisons.push(Comparison {
        id: id.into(),
        status: "unsupported".into(),
        expected,
        actual,
        note: note.into(),
        follow_up: follow_up.map(str::to_string),
    });
}

fn compare_project(
    project: &project::Project,
    revision: &project::Revision,
    workspace: &cutline::store::Workspace,
    expected: &Value,
    comparisons: &mut Vec<Comparison>,
) {
    let expected_sequence = &expected["sequence"];
    let expected_video = json!({
        "width": expected_sequence["width"],
        "height": expected_sequence["height"],
        "fps_num": expected_sequence["fps_num"],
        "fps_den": expected_sequence["fps_den"],
        "frames": expected_sequence["frames"],
    });
    let actual_video = json!({
        "width": revision.width,
        "height": revision.height,
        "fps_num": revision.rate.num,
        "fps_den": revision.rate.den,
        "frames": revision.frames,
    });
    add_comparison(
        comparisons,
        "project.sequence.video",
        actual_video == expected_video,
        expected_video.clone(),
        actual_video,
        "序列画幅、分数帧率与总帧数由 Project.rate + Revision 保存",
        None,
    );

    let expected_audio_format = json!({
        "sample_rate": expected_sequence["sample_rate"],
        "channels": expected_sequence["channels"],
    });
    add_unsupported(
        comparisons,
        "project.sequence.audio_format",
        expected_audio_format,
        Value::Null,
        "Revision/Project 没有序列采样率或声道数字段；当前由素材探测、Sound 分析与音频模块固定 48 kHz/立体声处理",
        Some("T15"),
    );

    // 逻辑素材清单：A/B 在 project.assets，M 在 project.sounds。
    let expected_assets: Vec<Value> = expected["assets"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|asset| {
            json!({
                "code": asset["id"],
                "kind": asset["kind"],
                "duration_frames": asset["duration_frames"],
                "has_audio": asset["has_audio"],
            })
        })
        .collect();
    let mut actual_assets = Vec::new();
    for asset in &project.assets {
        actual_assets.push(json!({
            "code": asset.name.chars().next().map(|ch| ch.to_string()),
            "kind": "video",
            "duration_frames": asset.frames,
            "has_audio": asset.has_audio,
        }));
    }
    for sound in &project.sounds {
        actual_assets.push(json!({
            "code": sound.name.chars().next().map(|ch| ch.to_string()),
            "kind": "audio",
            "duration_frames": ms_to_frame(sound.analysis.duration_ms),
            "has_audio": true,
        }));
    }
    add_comparison(
        comparisons,
        "project.assets",
        actual_assets == expected_assets,
        Value::Array(expected_assets),
        Value::Array(actual_assets),
        "视频在 project.assets，独立音乐在 project.sounds；M 导入时已规范化为 48 kHz 立体声 FLAC",
        None,
    );

    // 主轨片段与时间关系。
    for (index, expected_clip) in expected["clips"].as_array().into_iter().flatten().enumerate() {
        let expected_id = expected_clip["id"].as_str().unwrap_or("?");
        let Some(actual_clip) = revision.clips.get(index) else {
            add_comparison(
                comparisons,
                format!("project.clip.{expected_id}"),
                false,
                expected_clip.clone(),
                Value::Null,
                "时间线缺少该片段",
                None,
            );
            continue;
        };
        let asset = project.asset(actual_clip.asset_id).ok();
        let actual_asset_code = asset.and_then(|asset| asset.name.chars().next()).map(|ch| ch.to_string());
        let expected_asset = expected_clip["asset_id"].as_str().unwrap_or("");
        let actual = json!({
            "asset_id": actual_asset_code,
            "asset_file": asset.map(|asset| asset.name.clone()),
            "source": [actual_clip.in_frame, actual_clip.out_frame],
            "timeline": [actual_clip.start_frame, actual_clip.end_frame()],
            "linked_audio": actual_clip.gain_db > -95.9 && asset.is_some_and(|asset| asset.has_audio),
        });
        let expected_value = json!({
            "asset_id": expected_asset,
            "asset_file": asset_name_for_code(expected_asset),
            "source": expected_clip["source"],
            "timeline": expected_clip["timeline"],
            "linked_audio": expected_clip["linked_audio"],
        });
        let passed = actual["asset_id"] == expected_value["asset_id"]
            && actual["asset_file"] == expected_value["asset_file"]
            && actual["source"] == expected_value["source"]
            && actual["timeline"] == expected_value["timeline"]
            && actual["linked_audio"] == expected_value["linked_audio"];
        add_comparison(
            comparisons,
            format!("project.clip.{expected_id}"),
            passed,
            expected_value,
            actual,
            "由 plan() 的 Append 操作生成；原声与主轨联动以片段 gain_db 未静音表示",
            None,
        );
    }

    let actual_cuts: Vec<i64> = revision.clips.iter().take(revision.clips.len().saturating_sub(1)).map(|clip| clip.end_frame()).collect();
    let expected_cuts: Vec<i64> = expected["clips"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .map(|clip| clip["timeline"][1].as_i64().unwrap_or(-1))
        .collect();
    add_comparison(
        comparisons,
        "project.clips.cuts",
        actual_cuts == expected_cuts,
        json!(expected_cuts),
        json!(actual_cuts),
        "硬切点来自主轨相邻片段首尾相接的边界",
        None,
    );

    // 画中画 ov1。
    if let Some(expected_overlay) = expected["overlays"].as_array().and_then(|items| items.first()) {
        let expected_asset = expected_overlay["asset_id"].as_str().unwrap_or("");
        let expected_value = json!({
            "asset_id": expected_asset,
            "source": expected_overlay["source"],
            "timeline": expected_overlay["timeline"],
            "track_global": expected_overlay["track"],
            "muted": expected_overlay["muted"],
            "mode": expected_overlay["mode"],
        });
        let actual_value = if let Some(overlay) = revision.overlays.first() {
            let (asset_code, source_in) = match overlay.source {
                project::OverlaySource::Asset { id, in_frame } => {
                    (project.asset(id).ok().and_then(|asset| asset.name.chars().next()).map(|ch| ch.to_string()), in_frame)
                }
                project::OverlaySource::Image { .. } => (None, 0),
            };
            let duration = overlay.duration();
            json!({
                "asset_id": asset_code,
                "source": [source_in, source_in + duration],
                "timeline": [overlay.start_frame, overlay.end_frame],
                "track_global": overlay.track + 1,
                "muted": overlay.gain_db <= -95.9,
                "mode": if overlay.mode == OverlayMode::Pip { "picture_in_picture" } else { "other" },
            })
        } else {
            Value::Null
        };
        let passed = actual_value == expected_value;
        add_comparison(
            comparisons,
            "project.overlay.ov1",
            passed,
            expected_value,
            actual_value,
            "Cutline 内部 overlay.track=1 表示主轨上方第 1 条（全局第 2 视频轨）；ov1 在时间线 [800,950) 跨过 875 剪点",
            None,
        );
    }

    for (index, expected_caption) in expected["captions"].as_array().into_iter().flatten().enumerate() {
        let expected_id = expected_caption["id"].as_str().unwrap_or("?");
        let expected_value = json!({
            "timeline": expected_caption["timeline"],
            "text": expected_caption["text"],
            "editable": expected_caption["editable"],
        });
        let actual_value = match revision.captions.get(index) {
            Some(caption) => json!({
                "timeline": [caption.start_frame, caption.end_frame],
                "text": caption.text,
                "editable": true,
            }),
            None => Value::Null,
        };
        let passed = actual_value == expected_value;
        add_comparison(
            comparisons,
            format!("project.caption.{expected_id}"),
            passed,
            expected_value,
            actual_value,
            "由 CaptionOp::Add 生成；模型中的全部 Caption 均为可改文本",
            None,
        );
    }

    if let Some(expected_music) = expected["audio"].as_array().and_then(|items| items.first()) {
        let expected_asset = expected_music["asset_id"].as_str().unwrap_or("");
        let expected_value = json!({
            "asset_id": expected_asset,
            "source": expected_music["source"],
            "timeline": expected_music["timeline"],
            "gain_db": expected_music["gain_db"].as_f64(),
            "independent": expected_music["independent"],
            "role": expected_music["role"],
        });
        let actual_value = match revision.mix.cues.first() {
            Some(cue) => {
                let sound = project.sound(cue.sound_id).ok();
                let at_frame = ms_to_frame(cue.at_ms);
                let duration_frames = ms_to_frame(cue.duration_ms);
                let in_frame = ms_to_frame(cue.in_ms);
                json!({
                    "asset_id": sound.and_then(|sound| sound.name.chars().next()).map(|ch| ch.to_string()),
                    "source": [in_frame, in_frame + duration_frames],
                    "timeline": [at_frame, at_frame + duration_frames],
                    "gain_db": (f64::from(cue.gain_db) * 1000.0).round() / 1000.0,
                    "independent": true,
                    "role": format!("{:?}", cue.role).to_ascii_lowercase(),
                })
            }
            None => Value::Null,
        };
        let passed = actual_value == expected_value;
        add_comparison(
            comparisons,
            "project.audio.music1",
            passed,
            expected_value,
            actual_value,
            "独立配乐表示为 Sound(s1) + Mix.cue（毫秒）：at_ms=10000 对应时间线帧 250，duration_ms=60000 对应 1500 帧，in_ms=0",
            None,
        );
    }

    add_unsupported(
        comparisons,
        "project.markers",
        expected["markers"].clone(),
        json!([]),
        "Project/Revision 没有同步标记对象；三个标记目前只能由源样片的闪白/短音位置与 expected.json 约束",
        Some("T04 / T15 / T16"),
    );

    let media = project_media_report(project, workspace);
    let all_exist = media.as_object().is_some_and(|map| {
        map.len() == 3
            && ["A", "B", "M"].iter().all(|key| map.contains_key(*key))
            && map.values().all(|entry| entry["exists"] == true)
    });
    add_comparison(
        comparisons,
        "project.media_files",
        all_exist,
        json!(["A", "B", "M"]),
        media,
        "隔离工作区内实际媒体路径；M 已由 M.wav 规范化为 Sound 的 48 kHz 立体声 FLAC",
        None,
    );
}

#[derive(Debug, Default)]
struct XmlNode {
    tag: String,
    attrs: HashMap<String, String>,
    path: Vec<String>,
}

fn unescape_xml(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn parse_attrs(raw: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let bytes = raw.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len() && bytes[index] != b'=' && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if name_start == index {
            break;
        }
        let name = &raw[name_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            break;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'"' {
            break;
        }
        index += 1;
        let value_start = index;
        while index < bytes.len() && bytes[index] != b'"' {
            index += 1;
        }
        let value = &raw[value_start..index];
        if index < bytes.len() {
            index += 1;
        }
        attrs.insert(name.to_string(), unescape_xml(value));
    }
    attrs
}

/// 只为当前单行标签格式的 FCPXML 导出结果做轻量树路径解析；不替代 T04 的 DTD/真实软件校验。
fn parse_fcpxml_nodes(xml: &str) -> anyhow::Result<Vec<XmlNode>> {
    let mut stack: Vec<String> = Vec::new();
    let mut nodes = Vec::new();
    for (line_index, raw_line) in xml.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("<?") || line.starts_with("<!") {
            continue;
        }
        if line.starts_with("<text>") || line.starts_with("<text-style-def ") || line.starts_with("<timeMap>") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("</") {
            let tag = rest.trim_end_matches('>').trim();
            let popped = stack.pop();
            ensure!(
                popped.as_deref() == Some(tag),
                "FCPXML 第 {} 行闭合标签 </{}> 与栈顶 {:?} 不匹配",
                line_index + 1,
                tag,
                popped
            );
            continue;
        }
        let Some(rest) = line.strip_prefix('<') else {
            continue;
        };
        let self_closing = rest.ends_with("/>");
        let body = rest.trim_end_matches('>').trim_end_matches('/').trim();
        let mut split = body.splitn(2, char::is_whitespace);
        let tag = split.next().unwrap_or("").to_string();
        let attrs = parse_attrs(split.next().unwrap_or(""));
        let mut path = stack.clone();
        path.push(tag.clone());
        nodes.push(XmlNode { tag: tag.clone(), attrs, path });
        if !self_closing {
            stack.push(tag);
        }
    }
    ensure!(stack.is_empty(), "FCPXML 解析结束时仍有未闭合标签：{stack:?}");
    Ok(nodes)
}

fn find_element_block<'a>(xml: &'a str, opening: &str, contains: &str, closing: &str) -> Option<&'a str> {
    let mut search_from = 0usize;
    while let Some(relative_start) = xml[search_from..].find(opening) {
        let start = search_from + relative_start;
        let end_relative = xml[start..].find(closing)?;
        let end = start + end_relative + closing.len();
        let block = &xml[start..end];
        if block.contains(contains) {
            return Some(block);
        }
        search_from = start + opening.len();
    }
    None
}

fn extract_title_text(block: &str) -> Option<String> {
    let text_start = block.find("<text>")?;
    let rest = &block[text_start + "<text>".len()..];
    let close = rest.find("</text>")?;
    let inner = &rest[..close];
    let mut visible = String::new();
    let mut chars = inner.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '<' {
            while let Some((_, next)) = chars.next() {
                if next == '>' {
                    break;
                }
            }
        } else {
            visible.push(ch);
            let _ = index;
        }
    }
    Some(unescape_xml(&visible))
}

fn parse_time_seconds(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    let numeric = trimmed.strip_suffix('s')?;
    if let Some((num, den)) = numeric.split_once('/') {
        let num: f64 = num.parse().ok()?;
        let den: f64 = den.parse().ok()?;
        (den != 0.0).then_some(num / den)
    } else {
        numeric.parse().ok()
    }
}

fn time_to_frames(raw: &str) -> Option<f64> {
    parse_time_seconds(raw).map(|seconds| seconds * FPS)
}

fn spine_nodes<'a>(nodes: &'a [XmlNode], is_spine_clip: bool) -> Vec<&'a XmlNode> {
    nodes
        .iter()
        .filter(|node| {
            node.tag == "asset-clip"
                && node.path.len() == 7
                && node.path[5] == "spine"
                && if is_spine_clip { node.attrs.get("lane").is_none() } else { node.attrs.get("lane").is_some() }
        })
        .collect()
}

fn nested_nodes_by_tag<'a>(nodes: &'a [XmlNode], tag: &str) -> Vec<&'a XmlNode> {
    nodes
        .iter()
        .filter(|node| node.tag == tag && node.path.len() == 8 && node.path[5] == "spine" && node.path[6] == "asset-clip")
        .collect()
}

fn compare_exports(
    revision: &project::Revision,
    workspace: &cutline::store::Workspace,
    fcpxml: &str,
    srt: &str,
    expected: &Value,
    comparisons: &mut Vec<Comparison>,
) {
    // SRT 应能直接从 Revision 的文本字幕精确生成。
    let expected_srt = expected["captions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, cap)| {
            let start = cap["timeline"][0].as_i64().unwrap_or(0);
            let end = cap["timeline"][1].as_i64().unwrap_or(0);
            format!(
                "{}\n{} --> {}\n{}\n\n",
                index + 1,
                srt_time(start),
                srt_time(end),
                cap["text"].as_str().unwrap_or("")
            )
        })
        .collect::<String>();
    add_comparison(
        comparisons,
        "export.srt",
        srt == expected_srt,
        json!(expected_srt),
        json!(srt),
        "export_srt 使用序列帧率将字幕区间换算为毫秒时间码；中文 UTF-8 文本一致",
        None,
    );

    let nodes = match parse_fcpxml_nodes(fcpxml) {
        Ok(nodes) => nodes,
        Err(error) => {
            add_comparison(
                comparisons,
                "export.fcpxml.parse",
                false,
                json!("well-formed single-line FCPXML"),
                json!(error.to_string()),
                "轻量解析器无法解析当前 FCPXML 输出",
                Some("T04"),
            );
            return;
        }
    };
    let resource_names: HashMap<String, String> = nodes
        .iter()
        .filter(|node| node.tag == "asset" && node.path.len() == 3 && node.path[1] == "resources")
        .filter_map(|node| node.attrs.get("id").cloned().map(|id| (id, node.attrs.get("name").cloned().unwrap_or_default())))
        .collect();
    let resource_ids: BTreeSet<String> = nodes
        .iter()
        .filter(|node| node.path.len() == 3 && node.path[1] == "resources")
        .filter_map(|node| node.attrs.get("id").cloned())
        .collect();
    add_comparison(
        comparisons,
        "export.fcpxml.parse",
        true,
        json!("well-formed single-line FCPXML"),
        json!(format!("{} parsed tags", nodes.len())),
        "轻量解析器已解析当前输出；DTD 与真实软件导入仍由 T04 验证",
        Some("T04"),
    );

    let format_node = nodes.iter().find(|node| node.tag == "format" && node.path.len() == 3 && node.path[1] == "resources");
    let expected_format = json!({
        "frameDuration": "1/25s",
        "width": 1920,
        "height": 1080,
    });
    let actual_format = format_node
        .map(|node| {
            json!({
                "frameDuration": node.attrs.get("frameDuration"),
                "width": node.attrs.get("width").and_then(|value| value.parse::<u32>().ok()),
                "height": node.attrs.get("height").and_then(|value| value.parse::<u32>().ok()),
            })
        })
        .unwrap_or(Value::Null);
    add_comparison(
        comparisons,
        "export.fcpxml.format",
        actual_format == expected_format,
        expected_format,
        actual_format,
        "FCPXML 1.10 序列格式应与参考序列一致",
        Some("T04 / T16"),
    );

    // 资源引用完整性（只检查 ID 引用，不替代 DTD/真机导入）。
    let mut dangling = Vec::new();
    for node in &nodes {
        if let Some(reference) = node.attrs.get("ref") {
            if !resource_ids.contains(reference) {
                dangling.push(json!({"tag": node.tag, "ref": reference}));
            }
        }
    }
    add_comparison(
        comparisons,
        "export.fcpxml.resource_refs",
        dangling.is_empty(),
        json!([]),
        Value::Array(dangling),
        "所有 ref 应指向 resources 内已声明对象；真实导入仍由 T04 验证",
        Some("T04"),
    );

    // 主轨四段：比较持续时间、时间线起点与源入点。
    let spine = spine_nodes(&nodes, true);
    let expected_clips = expected["clips"].as_array().cloned().unwrap_or_default();
    let mut actual_clips = Vec::new();
    for (index, node) in spine.iter().enumerate() {
        let resource = node.attrs.get("ref").and_then(|reference| resource_names.get(reference)).cloned();
        let offset = node.attrs.get("offset").and_then(|value| time_to_frames(value));
        let start = node.attrs.get("start").and_then(|value| time_to_frames(value));
        let duration = node.attrs.get("duration").and_then(|value| time_to_frames(value));
        actual_clips.push(json!({
            "index": index + 1,
            "resource": resource,
            "offset_frames": offset.map(|value| value.round() as i64),
            "start_frames": start.map(|value| value.round() as i64),
            "duration_frames": duration.map(|value| value.round() as i64),
        }));
    }
    let expected_track: Vec<Value> = expected_clips
        .iter()
        .map(|clip| {
            let asset_code = clip["asset_id"].as_str().unwrap_or("");
            let source_start = clip["source"][0].as_i64().unwrap_or(0);
            let timeline_start = clip["timeline"][0].as_i64().unwrap_or(0);
            let timeline_end = clip["timeline"][1].as_i64().unwrap_or(0);
            json!({
                "resource": asset_name_for_code(asset_code),
                "offset_frames": timeline_start,
                "start_frames": source_start,
                "duration_frames": timeline_end - timeline_start,
            })
        })
        .collect();
    let main_track_pass = actual_clips.len() == expected_track.len()
        && actual_clips.iter().zip(expected_track.iter()).all(|(actual, expected)| {
            actual["resource"] == expected["resource"]
                && actual["offset_frames"] == expected["offset_frames"]
                && actual["start_frames"] == expected["start_frames"]
                && actual["duration_frames"] == expected["duration_frames"]
        });
    add_comparison(
        comparisons,
        "export.fcpxml.main_track",
        main_track_pass,
        json!({"clips": expected_track}),
        json!({"clips": actual_clips}),
        "四段主轨的源入点、时间线偏移与时长均应逐帧一致；resource 应指向 A.mov/B.mov",
        Some("T04 / T16"),
    );

    // 叠画 ov1：T16-B 后连接片段嵌在包含其起点的 c2 内，并按父时间线差计算相对 offset（不再加 c2.in_frame）。
    let nested_asset_clips = nested_nodes_by_tag(&nodes, "asset-clip");
    let overlay_node = nested_asset_clips
        .iter()
        .find(|node| node.attrs.get("lane").is_some_and(|lane| !lane.starts_with('-')));
    let expected_overlay = expected["overlays"].as_array().and_then(|items| items.first());
    if let Some(expected_overlay) = expected_overlay {
        let expected_start = expected_overlay["timeline"][0].as_i64().unwrap_or(0);
        let expected_duration = expected_overlay["timeline"][1].as_i64().unwrap_or(0) - expected_start;
        let expected_source_start = expected_overlay["source"][0].as_i64().unwrap_or(0);
        let parent_c2_start = expected_clips[1]["timeline"][0].as_i64().unwrap_or(500);
        let expected_value = json!({
            "lane": 1,
            "resource": "B.mov",
            "parent_clip": "c2",
            "parent_timeline_start_frame": parent_c2_start,
            "relative_offset_frames": expected_start - parent_c2_start,
            "absolute_timeline_start_frame": expected_start,
            "duration_frames": expected_duration,
            "source_start_frame": expected_source_start,
            "muted": true,
            "crosses_cut_875": true,
        });
        let overlay_block = overlay_node
            .and_then(|_| find_element_block(fcpxml, "<asset-clip", "lane=\"1\"", "</asset-clip>"));
        let actual_value = overlay_node
            .map(|node| {
                let relative_offset = node.attrs.get("offset").and_then(|value| time_to_frames(value)).map(|value| value.round() as i64);
                let absolute_start = relative_offset.map(|offset| parent_c2_start + offset);
                let start = node.attrs.get("start").and_then(|value| time_to_frames(value)).map(|value| value.round() as i64);
                let duration = node.attrs.get("duration").and_then(|value| time_to_frames(value)).map(|value| value.round() as i64);
                let resource = node.attrs.get("ref").and_then(|reference| resource_names.get(reference)).cloned();
                json!({
                    "lane": node.attrs.get("lane").and_then(|value| value.parse::<i64>().ok()),
                    "resource": resource,
                    "parent_clip": "c2",
                    "parent_timeline_start_frame": parent_c2_start,
                    "relative_offset_frames": relative_offset,
                    "absolute_timeline_start_frame": absolute_start,
                    "duration_frames": duration,
                    "source_start_frame": start,
                    "muted": overlay_block.is_some_and(|block| block.contains("<adjust-volume amount=\"-96dB\"/>")),
                    "crosses_cut_875": absolute_start.zip(duration).is_some_and(|(start, duration)| start < 875 && start + duration > 875),
                })
            })
            .unwrap_or(Value::Null);
        let passed = overlay_node.is_some()
            && actual_value["lane"] == expected_value["lane"]
            && actual_value["resource"] == expected_value["resource"]
            && actual_value["relative_offset_frames"] == expected_value["relative_offset_frames"]
            && actual_value["absolute_timeline_start_frame"] == expected_value["absolute_timeline_start_frame"]
            && actual_value["duration_frames"] == expected_value["duration_frames"]
            && actual_value["source_start_frame"] == expected_value["source_start_frame"]
            && actual_value["muted"] == true
            && actual_value["crosses_cut_875"] == true;
        add_comparison(
            comparisons,
            "export.fcpxml.overlay.ov1",
            passed,
            expected_value,
            actual_value,
            "ov1 作为 c2 内的连接 asset-clip，按父时间线差计算相对 offset=300 帧（12s）、绝对时间线 800 帧（32s），不再加 c2.in_frame(100)；时长 150 帧保留且跨 875 剪点，原生软件行为仍需真实导入验证",
            Some("T04 / T16"),
        );
    }

    // 两条字幕标题：T16-B 后按父时间线差计算相对 offset，不再加父片段 in_frame。
    let titles = nested_nodes_by_tag(&nodes, "title");
    for (index, expected_caption) in expected["captions"].as_array().into_iter().flatten().enumerate() {
        let expected_id = expected_caption["id"].as_str().unwrap_or("?");
        let expected_start = expected_caption["timeline"][0].as_i64().unwrap_or(0);
        let expected_end = expected_caption["timeline"][1].as_i64().unwrap_or(0);
        let expected_text = expected_caption["text"].as_str().unwrap_or("");
        let parent_index = if expected_start >= 0 && expected_start < 500 { 0 } else if expected_start < 875 { 1 } else if expected_start < 1375 { 2 } else { 3 };
        let parent_start = expected_clips[parent_index]["timeline"][0].as_i64().unwrap_or(0);
        let parent_in_frame = expected_clips[parent_index]["source"][0].as_i64().unwrap_or(0);
        let expected_value = json!({
            "parent_clip": format!("c{}", parent_index + 1),
            "parent_timeline_start_frame": parent_start,
            "relative_offset_frames": expected_start - parent_start,
            "absolute_timeline_start_frame": expected_start,
            "duration_frames": expected_end - expected_start,
            "text": expected_text,
            "text_editable_as_title": true,
        });
        let title_marker = format!("name=\"Caption {}\"", index + 1);
        let title_block = find_element_block(fcpxml, "<title", &title_marker, "</title>");
        let actual_value = titles
            .get(index)
            .map(|node| {
                let relative_offset = node.attrs.get("offset").and_then(|value| time_to_frames(value)).map(|value| value.round() as i64);
                let absolute_start = relative_offset.map(|offset| parent_start + offset);
                let duration = node.attrs.get("duration").and_then(|value| time_to_frames(value)).map(|value| value.round() as i64);
                json!({
                    "parent_clip": format!("c{}", parent_index + 1),
                    "parent_timeline_start_frame": parent_start,
                    "lane": node.attrs.get("lane").and_then(|value| value.parse::<i64>().ok()),
                    "relative_offset_frames": relative_offset,
                    "absolute_timeline_start_frame": absolute_start,
                    "duration_frames": duration,
                    "text": title_block.and_then(extract_title_text),
                    "text_editable_as_title": node.tag == "title",
                })
            })
            .unwrap_or(Value::Null);
        let passed = titles.get(index).is_some()
            && actual_value["relative_offset_frames"] == expected_value["relative_offset_frames"]
            && actual_value["absolute_timeline_start_frame"] == expected_value["absolute_timeline_start_frame"]
            && actual_value["duration_frames"] == expected_value["duration_frames"]
            && actual_value["text"] == expected_value["text"];
        add_comparison(
            comparisons,
            format!("export.fcpxml.caption.{expected_id}"),
            passed,
            expected_value,
            actual_value,
            format!(
                "字幕 {expected_id} 作为所在父片段 c{} 的连接可编辑 title，相对 offset 为 {} 帧、绝对时间线起点 {expected_start} 帧，不再叠加父片段 in_frame({parent_in_frame})；文本与样式保留",
                parent_index + 1,
                expected_start - parent_start
            ),
            Some("T04 / T16"),
        );
    }

    // 独立配乐：T16-B 后在第一段主轨内输出负 lane 连接 audio asset-clip，offset 为相对父片段起点的 cue 时间，不再加首段 in_frame。
    let sound_node = nested_asset_clips
        .iter()
        .find(|node| node.attrs.get("lane").is_some_and(|lane| lane.starts_with('-')));
    if let Some(expected_music) = expected["audio"].as_array().and_then(|items| items.first()) {
        let expected_start = expected_music["timeline"][0].as_i64().unwrap_or(0);
        let expected_duration = expected_music["timeline"][1].as_i64().unwrap_or(0) - expected_start;
        let expected_gain = expected_music["gain_db"].as_f64().unwrap_or(0.0);
        let parent_start = expected_clips[0]["timeline"][0].as_i64().unwrap_or(0);
        let parent_in_frame = expected_clips[0]["source"][0].as_i64().unwrap_or(0);
        let expected_value = json!({
            "lane": -1,
            "parent_clip": "c1",
            "relative_offset_frames": expected_start - parent_start,
            "absolute_timeline_start_frame": expected_start,
            "duration_frames": expected_duration,
            "source_start_ms": 0,
            "gain_db": expected_gain,
            "resource": "M.wav",
        });
        let sound_block = find_element_block(fcpxml, "<asset-clip", "lane=\"-1\"", "</asset-clip>");
        let actual_value = sound_node
            .map(|node| {
                let relative_offset = node
                    .attrs
                    .get("offset")
                    .and_then(|value| parse_time_seconds(value))
                    .map(|seconds| (seconds * FPS).round() as i64);
                let absolute_start = relative_offset.map(|offset| parent_start + offset);
                let duration_frames = node
                    .attrs
                    .get("duration")
                    .and_then(|value| parse_time_seconds(value))
                    .map(|seconds| (seconds * FPS).round() as i64);
                let start_ms = node
                    .attrs
                    .get("start")
                    .and_then(|value| parse_time_seconds(value))
                    .map(|seconds| (seconds * 1000.0).round() as i64);
                let resource = node.attrs.get("ref").and_then(|reference| resource_names.get(reference)).cloned();
                json!({
                    "lane": node.attrs.get("lane").and_then(|value| value.parse::<i64>().ok()),
                    "parent_clip": "c1",
                    "relative_offset_frames": relative_offset,
                    "absolute_timeline_start_frame": absolute_start,
                    "duration_frames": duration_frames,
                    "source_start_ms": start_ms,
                    "gain_db_present": sound_block.is_some_and(|block| block.contains("<adjust-volume amount=\"-12.0dB\"/>")),
                    "resource": resource,
                })
            })
            .unwrap_or(Value::Null);
        let passed = sound_node.is_some()
            && actual_value["lane"] == -1
            && actual_value["relative_offset_frames"] == expected_value["relative_offset_frames"]
            && actual_value["absolute_timeline_start_frame"] == expected_value["absolute_timeline_start_frame"]
            && actual_value["duration_frames"] == expected_value["duration_frames"]
            && actual_value["source_start_ms"].as_i64() == Some(0)
            && actual_value["gain_db_present"] == true;
        add_comparison(
            comparisons,
            "export.fcpxml.audio.music1",
            passed,
            expected_value,
            actual_value,
            format!(
                "配乐挂在第一段主轨 c1 的 lane=-1，相对 offset 为 cue 的 10000ms（250 帧），不再叠加 c1.in_frame({parent_in_frame})；时长 60000ms、增益 -12.0dB 保留。媒体引用为导入后的 FLAC 规范化文件而非原始 M.wav"
            ),
            Some("T04 / T16"),
        );
    }

    let has_marker_elements = nodes.iter().any(|node| node.tag.to_ascii_lowercase().contains("marker"));
    add_unsupported(
        comparisons,
        "export.fcpxml.markers",
        expected["markers"].clone(),
        json!({"marker_elements": has_marker_elements, "emitted": []}),
        "FCPXML 当前没有输出任何 marker 元素；项目模型也未保存三个同步点",
        Some("T04 / T15 / T16"),
    );

    // 记录实际导出中使用的媒体资源名与规范化路径，供 T02–T04 核对。
    let media_summary: Vec<Value> = nodes
        .iter()
        .filter(|node| node.tag == "media-rep" && node.path.len() == 4 && node.path[1] == "resources")
        .filter_map(|node| node.attrs.get("src").cloned())
        .map(|src| {
            let file_name = src.rsplit('/').next().unwrap_or("").to_string();
            json!({"src": src, "file_name": file_name})
        })
        .collect();
    let expected_sources = expected["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|asset| asset["id"].as_str().and_then(asset_name_for_code))
        .collect::<Vec<_>>();
    let source_file_names: Vec<String> = media_summary
        .iter()
        .filter_map(|entry| entry["file_name"].as_str().map(str::to_string))
        .collect();
    let resource_name_list: Vec<String> = resource_names.values().cloned().collect();
    let all_sources_present = expected_sources.iter().all(|expected_name| {
        resource_name_list.iter().any(|name| name == expected_name)
            && source_file_names.iter().any(|file_name| file_name == expected_name)
    });
    add_comparison(
        comparisons,
        "export.fcpxml.media_resources",
        all_sources_present,
        json!(expected_sources),
        json!({
            "resource_names": resource_name_list,
            "media_reps": media_summary,
            "workspace": workspace.dir,
        }),
        "期望引用原始逻辑素材 A.mov/B.mov/M.wav；当前资源名保留逻辑名，但媒体路径引用工作区内以 UUID 命名的规范化视频副本，且 M 引用 Sound 导入生成的 FLAC 而非原始 WAV，未保存原片重连映射",
        Some("T02 / T03 / T04 / T15"),
    );

    // 让编译器确认函数使用到 revision，防止未来改动漏传。
    let _ = revision;
}

fn srt_time(frame: i64) -> String {
    let total_ms = ((frame.max(0) as f64 / FPS) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let seconds = (total_ms / 1000) % 60;
    let minutes = (total_ms / 60_000) % 60;
    let hours = total_ms / 3_600_000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{ms:03}")
}
