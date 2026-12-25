//! T15-A integration tests: read-only export snapshot fixed to an explicit revision.

use std::{
    collections::BTreeSet,
    fs,
    sync::Arc,
};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    cover::Artwork,
    export::{
        ExportSnapshot, SnapshotMaterial, SnapshotMaterialKind, SnapshotOverlayMode,
        SnapshotOverlaySource, SourceInterval, TimelineInterval, build_export_snapshot,
        build_export_snapshot_for_revision,
    },
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode,
        OverlaySource, Project, Revision, check_quality_warnings,
    },
    store::{Store, Workspace},
    time::{Rate, TICKS_PER_SECOND},
};
use serde_json::{Value, json};
use uuid::Uuid;

const EXPECTED_JSON: &str = include_str!("fixtures/handoff/v1/expected.json");

struct Fixture {
    _tempdir: tempfile::TempDir,
    workspace: Arc<Workspace>,
    project_name: String,
    a_id: Uuid,
    b_id: Uuid,
    unused_asset_id: Uuid,
    music_id: Uuid,
    unused_sound_id: Uuid,
    artwork_used_id: Uuid,
    artwork_unused_id: Uuid,
    v1_id: Uuid,
    v2_id: Uuid,
    v1_clip_ids: [Uuid; 4],
    v1_overlay_id: Uuid,
    v1_caption_ids: [Uuid; 2],
    v2_clip_ids: [Uuid; 2],
    v2_overlay_id: Uuid,
    v2_caption_id: Uuid,
    v1: Revision,
}

impl Fixture {
    async fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&tempdir.path().join("data")).expect("open store");
        let created = store.create("T15-A fixture".into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        drop(store);

        let a_id = Uuid::from_u128(0x1001);
        let b_id = Uuid::from_u128(0x1002);
        let unused_asset_id = Uuid::from_u128(0x1003);
        let music_id = Uuid::from_u128(0x1004);
        let unused_sound_id = Uuid::from_u128(0x1005);
        let artwork_used_id = Uuid::from_u128(0x1006);
        let artwork_unused_id = Uuid::from_u128(0x1007);
        let v1_id = Uuid::from_u128(0x2001);
        let v2_id = Uuid::from_u128(0x2002);
        let v1_clip_ids = [
            Uuid::from_u128(0x2101),
            Uuid::from_u128(0x2102),
            Uuid::from_u128(0x2103),
            Uuid::from_u128(0x2104),
        ];
        let v1_overlay_id = Uuid::from_u128(0x2201);
        let v1_caption_ids = [Uuid::from_u128(0x2301), Uuid::from_u128(0x2302)];
        let v2_clip_ids = [Uuid::from_u128(0x2401), Uuid::from_u128(0x2402)];
        let v2_overlay_id = Uuid::from_u128(0x2501);
        let v2_caption_id = Uuid::from_u128(0x2601);

        let v1 = Revision {
            id: v1_id,
            number: 1,
            parent: None,
            actor: "assistant".into(),
            turn_id: Uuid::from_u128(0x3001),
            clips: vec![
                clip(v1_clip_ids[0], a_id, 50, 550, 0),
                clip(v1_clip_ids[1], b_id, 100, 475, 500),
                clip(v1_clip_ids[2], a_id, 650, 1150, 875),
                clip(v1_clip_ids[3], b_id, 600, 1100, 1375),
            ],
            rate: Rate { num: 25, den: 1 },
            width: 1920,
            height: 1080,
            frames: 1875,
            focus_frame: 25,
            mix: Mix {
                source_gain_db: 0.0,
                duck_music: false,
                cues: vec![
                    Cue::from_parts(music_id, "music", 10_000, 0, 0, 60_000, -12.0, 0, 0).unwrap(),
                ],
            },
            overlays: vec![Overlay {
                id: v1_overlay_id,
                track: 1,
                source: OverlaySource::Asset { id: b_id, in_frame: 1125 },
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
            captions: vec![
                caption(v1_caption_ids[0], 100, 175, "今天讲三个问题"),
                caption(v1_caption_ids[1], 850, 925, "打开设置，选择导出"),
            ],
        };

        let v2 = Revision {
            id: v2_id,
            number: 2,
            parent: Some(v1_id),
            actor: "user".into(),
            turn_id: Uuid::from_u128(0x3002),
            clips: vec![
                clip(v2_clip_ids[0], a_id, 0, 300, 0),
                clip(v2_clip_ids[1], a_id, 300, 750, 300),
            ],
            rate: Rate { num: 25, den: 1 },
            width: 1920,
            height: 1080,
            frames: 750,
            focus_frame: 10,
            mix: Mix {
                source_gain_db: -3.0,
                duck_music: true,
                cues: vec![
                    Cue::from_parts(music_id, "music", 2_000, 1_000, 500, 4_000, -6.0, 100, 200)
                        .unwrap(),
                ],
            },
            overlays: vec![Overlay {
                id: v2_overlay_id,
                track: 2,
                source: OverlaySource::Image { id: artwork_used_id },
                start_frame: 100,
                end_frame: 300,
                mode: OverlayMode::SplitLeft,
                x: 10,
                y: 10,
                width_pct: 30,
                opacity: 90,
                fade_frames: 6,
                scale: 1.1,
                focus_x: 40,
                focus_y: 60,
                speed: 1.0,
                gain_db: -96.0,
            }],
            captions: vec![Caption {
                transcript_asset: Some(a_id),
                id: v2_caption_id,
                start_frame: 50,
                end_frame: 120,
                text: "第二版标题".into(),
                style: CaptionStyle::Title,
                position: CaptionPosition::Top,
                color: CaptionColor::Yellow,
                size: 120,
                highlight: Some("重点".into()),
            }],
        };

        let project_name = "T15-A fixture project".to_string();
        let mut project: Project = created;
        project.name = project_name.clone();
        project.rate = Some(Rate { num: 25, den: 1 });
        project.assets = vec![
            video_asset(a_id, "A.mov", 1500),
            video_asset(b_id, "B.mov", 1500),
            video_asset(unused_asset_id, "unused.mov", 300),
        ];
        project.artwork = vec![
            artwork(artwork_unused_id, "unused.png"),
            artwork(artwork_used_id, "title.png"),
        ];
        project.sounds = vec![
            sound(music_id, "M.wav", 60_000),
            sound(unused_sound_id, "unused.wav", 5_000),
        ];
        project.revisions = vec![v1.clone(), v2];
        project.current = Some(v2_id);
        project.turns = Vec::new();
        project.covers = Vec::new();
        project.workspace_dir = None;
        project.workspace_files = Vec::new();
        project.workspace_issues = Vec::new();

        workspace
            .update(|stored| {
                *stored = project.clone();
                Ok(())
            })
            .await
            .expect("persist fixture project");

        Self {
            _tempdir: tempdir,
            workspace,
            project_name,
            a_id,
            b_id,
            unused_asset_id,
            music_id,
            unused_sound_id,
            artwork_used_id,
            artwork_unused_id,
            v1_id,
            v2_id,
            v1_clip_ids,
            v1_overlay_id,
            v1_caption_ids,
            v2_clip_ids,
            v2_overlay_id,
            v2_caption_id,
            v1,
        }
    }
}

fn clip(id: Uuid, asset_id: Uuid, in_frame: i64, out_frame: i64, start_frame: i64) -> Clip {
    Clip {
        id,
        asset_id,
        in_frame,
        out_frame,
        start_frame,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn caption(id: Uuid, start_frame: i64, end_frame: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id,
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

fn video_asset(id: Uuid, name: &str, frames: i64) -> Asset {
    Asset {
        id,
        name: name.into(),
        extension: "mov".into(),
        width: 1920,
        height: 1080,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
        workspace_rel: None,
    }
}

fn sound(id: Uuid, name: &str, duration_ms: u32) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: name.into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }
}

fn artwork(id: Uuid, name: &str) -> Artwork {
    Artwork {
        id,
        name: name.into(),
        model: None,
        width: 1280,
        height: 720,
        workspace_rel: None,
    }
}

fn asset_id_for_code(fx: &Fixture, code: &str) -> Uuid {
    match code {
        "A" => fx.a_id,
        "B" => fx.b_id,
        "M" => fx.music_id,
        other => panic!("unexpected expected.json asset code {other}"),
    }
}

fn material<'a>(snapshot: &'a ExportSnapshot, id: Uuid) -> &'a SnapshotMaterial {
    snapshot
        .materials
        .iter()
        .find(|material| material.id == id)
        .unwrap_or_else(|| panic!("material {id} missing from snapshot"))
}

#[tokio::test]
async fn t01_fixture_snapshot_matches_independent_expected() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;
    // current points at v2, but the snapshot must be built from explicit v1.
    assert_eq!(project.current, Some(fx.v2_id));
    let snapshot = build_export_snapshot_for_revision(&fx.workspace, &project, fx.v1_id)
        .expect("snapshot v1");
    let expected: Value = serde_json::from_str(EXPECTED_JSON).expect("expected.json");

    assert_eq!(snapshot.schema_version, 1);
    assert_eq!(snapshot.project_id, project.id);
    assert_eq!(snapshot.project_name, fx.project_name);
    assert_eq!(snapshot.revision_id, fx.v1_id);
    assert_eq!(snapshot.revision_number, 1);
    assert_eq!(snapshot.parent_revision_id, None);
    assert_eq!(snapshot.actor, "assistant");
    assert_eq!(snapshot.focus_frame, 25);

    let expected_sequence = &expected["sequence"];
    assert_eq!(snapshot.sequence.width, expected_sequence["width"].as_u64().unwrap() as u32);
    assert_eq!(snapshot.sequence.height, expected_sequence["height"].as_u64().unwrap() as u32);
    assert_eq!(snapshot.sequence.fps_num, expected_sequence["fps_num"].as_u64().unwrap() as u32);
    assert_eq!(snapshot.sequence.fps_den, expected_sequence["fps_den"].as_u64().unwrap() as u32);
    assert_eq!(snapshot.sequence.frames, expected_sequence["frames"].as_i64().unwrap());
    assert_eq!(snapshot.sequence.frames, 1875);
    assert_eq!(snapshot.sequence.last_frame, 1874);
    assert_eq!(snapshot.sequence.duration_seconds_num, 75);
    assert_eq!(snapshot.sequence.duration_seconds_den, 1);
    assert_eq!(snapshot.sequence.duration_ticks, Some(75 * TICKS_PER_SECOND));
    assert_eq!(snapshot.sequence.ticks_per_second, TICKS_PER_SECOND);
    assert_eq!(snapshot.sequence.rate(), Rate { num: 25, den: 1 });

    // Used materials: exactly A, B and M from expected.json.
    let expected_assets = expected["assets"].as_array().unwrap();
    assert_eq!(snapshot.materials.len(), expected_assets.len());
    for expected_asset in expected_assets {
        let code = expected_asset["id"].as_str().unwrap();
        let id = asset_id_for_code(&fx, code);
        let actual = material(&snapshot, id);
        let expected_kind = match expected_asset["kind"].as_str().unwrap() {
            "video" => SnapshotMaterialKind::Video,
            "audio" => SnapshotMaterialKind::Audio,
            other => panic!("unexpected material kind {other}"),
        };
        assert_eq!(actual.kind, expected_kind);
        assert_eq!(actual.name, match code {
            "A" => "A.mov",
            "B" => "B.mov",
            "M" => "M.wav",
            _ => unreachable!(),
        });
        assert_eq!(actual.has_audio, Some(expected_asset["has_audio"].as_bool().unwrap()));
        match code {
            "A" | "B" => {
                assert_eq!(actual.duration_frames, Some(expected_asset["duration_frames"].as_i64().unwrap()));
                assert_eq!(actual.width, Some(1920));
                assert_eq!(actual.height, Some(1080));
                let asset = project.asset(id).unwrap();
                assert_eq!(actual.path, fx.workspace.source_path(asset));
            }
            "M" => {
                assert_eq!(actual.duration_ms, Some(60_000));
                let expected_frames = expected_asset["duration_frames"].as_i64().unwrap();
                assert_eq!(i64::from(actual.duration_ms.unwrap()) * 25 / 1000, expected_frames);
                assert_eq!(actual.audio.as_ref().unwrap().duration_ms, 60_000);
                assert_eq!(actual.path, fx.workspace.sound_path(id));
            }
            _ => unreachable!(),
        }
        assert!(!actual.path.exists(), "snapshot must not create media file {}", actual.path.display());
    }
    for unused in [fx.unused_asset_id, fx.unused_sound_id, fx.artwork_unused_id, fx.artwork_used_id] {
        assert!(
            snapshot.materials.iter().all(|material| material.id != unused),
            "unused or non-v1 material {unused} leaked into snapshot"
        );
    }
    let material_names: Vec<&str> = snapshot.materials.iter().map(|material| material.name.as_str()).collect();
    assert_eq!(material_names, vec!["A.mov", "B.mov", "M.wav"]);

    // Main track clips, frame-for-frame.
    let expected_clips = expected["clips"].as_array().unwrap();
    assert_eq!(snapshot.clips.len(), expected_clips.len());
    for (index, expected_clip) in expected_clips.iter().enumerate() {
        let actual = &snapshot.clips[index];
        assert_eq!(actual.clip_id, fx.v1_clip_ids[index]);
        assert_eq!(actual.asset_id, asset_id_for_code(&fx, expected_clip["asset_id"].as_str().unwrap()));
        assert_eq!(
            actual.source,
            SourceInterval {
                in_frame: expected_clip["source"][0].as_i64().unwrap(),
                out_frame: expected_clip["source"][1].as_i64().unwrap(),
            }
        );
        assert_eq!(
            actual.timeline,
            TimelineInterval {
                start_frame: expected_clip["timeline"][0].as_i64().unwrap(),
                end_frame: expected_clip["timeline"][1].as_i64().unwrap(),
            }
        );
        assert_eq!(actual.duration_frames, actual.timeline.end_frame - actual.timeline.start_frame);
        assert_eq!(actual.scale, 1.0);
        assert_eq!(actual.speed, 1.0);
        assert_eq!((actual.focus_x, actual.focus_y), (50, 50));
        assert_eq!(actual.gain_db, 0.0);
        assert!(actual.transition_in.is_none());
        let linked_audio = actual.gain_db > -95.9
            && material(&snapshot, actual.asset_id).has_audio == Some(true);
        assert_eq!(linked_audio, expected_clip["linked_audio"].as_bool().unwrap());
    }

    // Overlay ov1: global video track 2, exact source/timeline, muted picture-in-picture.
    let expected_overlays = expected["overlays"].as_array().unwrap();
    assert_eq!(snapshot.overlays.len(), expected_overlays.len());
    for (index, expected_overlay) in expected_overlays.iter().enumerate() {
        let actual = &snapshot.overlays[index];
        assert_eq!(actual.id, fx.v1_overlay_id);
        assert_eq!(actual.track, expected_overlay["track"].as_u64().unwrap() as usize);
        assert_eq!(actual.track, 2);
        assert_eq!(
            actual.timeline,
            TimelineInterval {
                start_frame: expected_overlay["timeline"][0].as_i64().unwrap(),
                end_frame: expected_overlay["timeline"][1].as_i64().unwrap(),
            }
        );
        match &actual.source {
            SnapshotOverlaySource::Asset { asset_id, source } => {
                assert_eq!(
                    *asset_id,
                    asset_id_for_code(&fx, expected_overlay["asset_id"].as_str().unwrap())
                );
                assert_eq!(
                    *source,
                    SourceInterval {
                        in_frame: expected_overlay["source"][0].as_i64().unwrap(),
                        out_frame: expected_overlay["source"][1].as_i64().unwrap(),
                    }
                );
            }
            other => panic!("unexpected overlay source {other:?}"),
        }
        assert_eq!(actual.muted, expected_overlay["muted"].as_bool().unwrap());
        assert_eq!(actual.gain_db, -96.0);
        assert_eq!(serde_json::to_value(actual.mode).unwrap(), expected_overlay["mode"]);
        assert_eq!(actual.mode, SnapshotOverlayMode::PictureInPicture);
        assert_eq!((actual.x, actual.y, actual.width_pct, actual.opacity, actual.fade_frames), (72, 8, 24, 100, 0));
        assert_eq!((actual.scale, actual.focus_x, actual.focus_y, actual.speed), (1.0, 50, 50, 1.0));
    }

    // Captions cap1/cap2.
    let expected_captions = expected["captions"].as_array().unwrap();
    assert_eq!(snapshot.captions.len(), expected_captions.len());
    for (index, expected_caption) in expected_captions.iter().enumerate() {
        let actual = &snapshot.captions[index];
        assert_eq!(actual.id, fx.v1_caption_ids[index]);
        assert_eq!(
            actual.timeline,
            TimelineInterval {
                start_frame: expected_caption["timeline"][0].as_i64().unwrap(),
                end_frame: expected_caption["timeline"][1].as_i64().unwrap(),
            }
        );
        assert_eq!(actual.text, expected_caption["text"].as_str().unwrap());
        assert_eq!(actual.style, CaptionStyle::Subtitle);
        assert_eq!(actual.position, CaptionPosition::Bottom);
        assert_eq!(actual.color, CaptionColor::White);
        assert_eq!(actual.size, 100);
        assert_eq!(actual.highlight, None);
        assert_eq!(actual.transcript_asset, None);
        assert_eq!(serde_json::to_value(actual.style).unwrap(), json!("subtitle"));
        assert_eq!(serde_json::to_value(actual.position).unwrap(), json!("bottom"));
        assert_eq!(serde_json::to_value(actual.color).unwrap(), json!("white"));
        assert_eq!(expected_caption["editable"], true);
    }

    // Independent music cue music1, with exact 25 fps source/timeline frames.
    let expected_audio = expected["audio"].as_array().unwrap();
    assert_eq!(snapshot.mix.cues.len(), expected_audio.len());
    assert_eq!(snapshot.mix.source_gain_db, 0.0);
    assert_eq!(snapshot.mix.duck_music, false);
    for (index, expected_cue) in expected_audio.iter().enumerate() {
        let actual = &snapshot.mix.cues[index];
        assert_eq!(actual.sound_id, asset_id_for_code(&fx, expected_cue["asset_id"].as_str().unwrap()));
        assert_eq!(actual.role, expected_cue["role"].as_str().unwrap());
        assert_eq!(actual.at_ms, 10_000);
        assert_eq!(actual.in_ms, 0);
        assert_eq!(actual.sync_ms, 0);
        assert_eq!(actual.duration_ms, 60_000);
        assert!((actual.gain_db - expected_cue["gain_db"].as_f64().unwrap() as f32).abs() < 1e-6);
        assert_eq!((actual.fade_in_ms, actual.fade_out_ms), (0, 0));
        assert_eq!(
            actual.source_frames,
            Some(SourceInterval {
                in_frame: expected_cue["source"][0].as_i64().unwrap(),
                out_frame: expected_cue["source"][1].as_i64().unwrap(),
            })
        );
        assert_eq!(
            actual.timeline_frames,
            Some(TimelineInterval {
                start_frame: expected_cue["timeline"][0].as_i64().unwrap(),
                end_frame: expected_cue["timeline"][1].as_i64().unwrap(),
            })
        );
        assert_eq!(expected_cue["independent"], true);
    }

    assert_eq!(snapshot.warnings, check_quality_warnings(&fx.v1));
    assert!(snapshot.warnings.is_empty());
    assert!(snapshot.snapshot_warnings.is_empty());
}

#[tokio::test]
async fn explicit_revision_is_isolated_from_current_and_other_versions() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.current, Some(fx.v2_id));

    let v1_snapshot = build_export_snapshot_for_revision(&fx.workspace, &project, fx.v1_id).unwrap();
    let v2_snapshot = build_export_snapshot_for_revision(&fx.workspace, &project, fx.v2_id).unwrap();

    assert_eq!(v1_snapshot.revision_id, fx.v1_id);
    assert_eq!(v1_snapshot.revision_number, 1);
    assert_eq!(v1_snapshot.parent_revision_id, None);
    assert_eq!(v1_snapshot.clips.iter().map(|clip| clip.clip_id).collect::<Vec<_>>(), fx.v1_clip_ids);
    assert!(v1_snapshot.clips.iter().all(|clip| !fx.v2_clip_ids.contains(&clip.clip_id)));
    assert_eq!(v1_snapshot.overlays.iter().map(|overlay| overlay.id).collect::<Vec<_>>(), vec![fx.v1_overlay_id]);
    assert_eq!(v1_snapshot.captions.iter().map(|caption| caption.id).collect::<Vec<_>>(), fx.v1_caption_ids);
    assert_eq!(v1_snapshot.captions.iter().map(|caption| caption.text.as_str()).collect::<Vec<_>>(), vec!["今天讲三个问题", "打开设置，选择导出"]);
    assert_eq!(v1_snapshot.mix.cues.len(), 1);
    assert_eq!(v1_snapshot.mix.cues[0].at_ms, 10_000);
    assert_eq!(v1_snapshot.materials.len(), 3);
    assert!(v1_snapshot.materials.iter().all(|material| [fx.a_id, fx.b_id, fx.music_id].contains(&material.id)));
    assert!(v1_snapshot.materials.iter().all(|material| material.kind != SnapshotMaterialKind::Image));

    assert_eq!(v2_snapshot.revision_id, fx.v2_id);
    assert_eq!(v2_snapshot.revision_number, 2);
    assert_eq!(v2_snapshot.parent_revision_id, Some(fx.v1_id));
    assert_eq!(v2_snapshot.actor, "user");
    assert_eq!(v2_snapshot.focus_frame, 10);
    assert_eq!(v2_snapshot.sequence.frames, 750);
    assert_eq!(v2_snapshot.sequence.last_frame, 749);
    assert_eq!(v2_snapshot.clips.iter().map(|clip| clip.clip_id).collect::<Vec<_>>(), fx.v2_clip_ids);
    assert!(v2_snapshot.clips.iter().all(|clip| !fx.v1_clip_ids.contains(&clip.clip_id)));
    assert_eq!(v2_snapshot.overlays.iter().map(|overlay| overlay.id).collect::<Vec<_>>(), vec![fx.v2_overlay_id]);
    assert_eq!(v2_snapshot.captions.iter().map(|caption| caption.id).collect::<Vec<_>>(), vec![fx.v2_caption_id]);
    let v2_caption = &v2_snapshot.captions[0];
    assert_eq!(v2_caption.style, CaptionStyle::Title);
    assert_eq!(v2_caption.position, CaptionPosition::Top);
    assert_eq!(v2_caption.color, CaptionColor::Yellow);
    assert_eq!(v2_caption.size, 120);
    assert_eq!(v2_caption.highlight.as_deref(), Some("重点"));
    assert_eq!(v2_caption.transcript_asset, Some(fx.a_id));
    assert_eq!(v2_caption.text, "第二版标题");
    assert_eq!(v2_snapshot.mix.source_gain_db, -3.0);
    assert_eq!(v2_snapshot.mix.duck_music, true);
    assert_eq!(v2_snapshot.mix.cues.len(), 1);
    let v2_cue = &v2_snapshot.mix.cues[0];
    assert_eq!(v2_cue.at_ms, 2_000);
    assert_eq!(v2_cue.in_ms, 1_000);
    assert_eq!(v2_cue.sync_ms, 500);
    assert_eq!(v2_cue.duration_ms, 4_000);
    assert_eq!(v2_cue.gain_db, -6.0);
    assert_eq!((v2_cue.fade_in_ms, v2_cue.fade_out_ms), (100, 200));
    assert_eq!(v2_cue.source_frames, Some(SourceInterval { in_frame: 25, out_frame: 125 }));
    assert_eq!(v2_cue.timeline_frames, Some(TimelineInterval { start_frame: 50, end_frame: 150 }));

    let v2_overlay = &v2_snapshot.overlays[0];
    assert_eq!(v2_overlay.track, 3);
    assert_eq!(v2_overlay.mode, SnapshotOverlayMode::SplitLeft);
    assert_eq!(serde_json::to_value(v2_overlay.mode).unwrap(), json!("split_left"));
    match &v2_overlay.source {
        SnapshotOverlaySource::Image { artwork_id } => assert_eq!(*artwork_id, fx.artwork_used_id),
        other => panic!("expected image overlay, got {other:?}"),
    }
    assert_eq!((v2_overlay.x, v2_overlay.y, v2_overlay.width_pct, v2_overlay.opacity), (10, 10, 30, 90));
    assert_eq!(v2_overlay.fade_frames, 6);
    assert_eq!((v2_overlay.scale, v2_overlay.focus_x, v2_overlay.focus_y), (1.1, 40, 60));
    assert_eq!(v2_overlay.timeline, TimelineInterval { start_frame: 100, end_frame: 300 });

    let image_material = material(&v2_snapshot, fx.artwork_used_id);
    assert_eq!(image_material.kind, SnapshotMaterialKind::Image);
    assert_eq!(image_material.name, "title.png");
    assert_eq!(
        image_material.path,
        fx.workspace.dir.join("artwork").join(format!("{}.jpg", fx.artwork_used_id))
    );
    assert_eq!((image_material.width, image_material.height), (Some(1280), Some(720)));
    assert_eq!(image_material.has_audio, Some(false));
    assert!(v2_snapshot.materials.iter().all(|material| {
        material.id != fx.artwork_unused_id
            && material.id != fx.unused_asset_id
            && material.id != fx.unused_sound_id
            && material.id != fx.b_id
    }));
    assert_eq!(
        v2_snapshot.materials.iter().map(|material| material.id).collect::<BTreeSet<_>>(),
        [fx.a_id, fx.artwork_used_id, fx.music_id].into_iter().collect::<BTreeSet<_>>()
    );

    // Switching current in memory must not change explicitly requested versions.
    let mut switched = project.clone();
    switched.current = Some(fx.v1_id);
    assert_eq!(build_export_snapshot_for_revision(&fx.workspace, &switched, fx.v1_id).unwrap(), v1_snapshot);
    assert_eq!(build_export_snapshot(&fx.workspace, &switched, &fx.v1), v1_snapshot);
    switched.current = None;
    assert_eq!(build_export_snapshot_for_revision(&fx.workspace, &switched, fx.v1_id).unwrap(), v1_snapshot);
    let v2_revision = project.revisions.iter().find(|revision| revision.id == fx.v2_id).unwrap();
    assert_eq!(build_export_snapshot(&fx.workspace, &switched, v2_revision), v2_snapshot);
    switched.current = Some(fx.v2_id);
    assert_eq!(build_export_snapshot(&fx.workspace, &switched, &fx.v1), v1_snapshot);
    assert_eq!(build_export_snapshot_for_revision(&fx.workspace, &switched, fx.v2_id).unwrap(), v2_snapshot);

    // Even after the persisted current switches to v1, explicit v2 still snapshots v2 only.
    fx.workspace
        .update(|stored| {
            stored.current = Some(fx.v1_id);
            Ok(())
        })
        .await
        .unwrap();
    let after_switch = fx.workspace.snapshot().await;
    assert_eq!(after_switch.current, Some(fx.v1_id));
    assert_eq!(build_export_snapshot_for_revision(&fx.workspace, &after_switch, fx.v1_id).unwrap(), v1_snapshot);
    assert_eq!(build_export_snapshot_for_revision(&fx.workspace, &after_switch, fx.v2_id).unwrap(), v2_snapshot);
}

#[tokio::test]
async fn snapshot_build_is_read_only_stable_and_excludes_unused_materials() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.current, Some(fx.v2_id));
    let manifest_path = fx.workspace.dir.join("project.json");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let revision_count_before = project.revisions.len();

    let first = build_export_snapshot_for_revision(&fx.workspace, &project, fx.v1_id).unwrap();
    let second = build_export_snapshot_for_revision(&fx.workspace, &project, fx.v1_id).unwrap();
    assert_eq!(first, second);
    let first_json = serde_json::to_string(&first).unwrap();
    let second_json = serde_json::to_string(&second).unwrap();
    assert_eq!(first_json, second_json);

    let explicit = build_export_snapshot(&fx.workspace, &project, &fx.v1);
    assert_eq!(first, explicit);

    let roundtrip: ExportSnapshot = serde_json::from_str(&first_json).unwrap();
    assert_eq!(roundtrip, first);

    // No file or version writes by the snapshot builder.
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    let after = fx.workspace.snapshot().await;
    assert_eq!(after.revisions.len(), revision_count_before);
    assert_eq!(after.current, Some(fx.v2_id));
    for material in &first.materials {
        assert!(!material.path.exists(), "snapshot must stay read-only: {}", material.path.display());
    }

    // Unused project objects never appear in the snapshot.
    for unused in [fx.unused_asset_id, fx.unused_sound_id, fx.artwork_unused_id, fx.artwork_used_id] {
        assert!(first.materials.iter().all(|material| material.id != unused));
    }
    assert_eq!(
        first.materials.iter().map(|material| material.id).collect::<BTreeSet<_>>(),
        [fx.a_id, fx.b_id, fx.music_id].into_iter().collect::<BTreeSet<_>>()
    );

    // Materials are sorted deterministically and do not depend on project vector order.
    let mut reordered = project.clone();
    reordered.assets.reverse();
    reordered.sounds.reverse();
    reordered.artwork.reverse();
    let reordered_snapshot = build_export_snapshot_for_revision(&fx.workspace, &reordered, fx.v1_id).unwrap();
    assert_eq!(reordered_snapshot, first);
    assert_eq!(serde_json::to_string(&reordered_snapshot).unwrap(), first_json);

    let keys: Vec<(u8, &str)> = first
        .materials
        .iter()
        .map(|material| {
            let rank = match material.kind {
                SnapshotMaterialKind::Video => 0,
                SnapshotMaterialKind::Image => 1,
                SnapshotMaterialKind::Audio => 2,
            };
            (rank, material.name.as_str())
        })
        .collect();
    let mut sorted_keys = keys.clone();
    sorted_keys.sort();
    assert_eq!(keys, sorted_keys);

    // Snapshot equality survives project.current switches.
    let mut switched = reordered.clone();
    switched.current = None;
    assert_eq!(build_export_snapshot(&fx.workspace, &switched, &fx.v1), first);
}

#[tokio::test]
async fn quality_warnings_are_carried_verbatim() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;

    let mut revision = fx.v1.clone();
    // Same-position caption overlap: cap1 [100,175) vs extra caption [150,200).
    revision.captions.push(caption(Uuid::from_u128(0x9999), 150, 200, "重叠字幕"));
    // Bottom PiP overlapping bottom caption cap2 [850,925).
    revision.overlays[0].y = 80;

    let expected_warnings = check_quality_warnings(&revision);
    assert_eq!(expected_warnings.len(), 2, "{expected_warnings:?}");
    assert!(expected_warnings.iter().any(|warning| warning.contains("重叠")));
    assert!(expected_warnings.iter().any(|warning| warning.contains("遮挡")));

    let snapshot = build_export_snapshot(&fx.workspace, &project, &revision);
    assert_eq!(snapshot.warnings, expected_warnings);
    assert!(snapshot.snapshot_warnings.is_empty());
    // Legal revision is not rejected; clips and used materials stay intact.
    assert_eq!(snapshot.clips.len(), 4);
    assert_eq!(snapshot.materials.len(), 3);
    assert_eq!(snapshot.captions.len(), 3);
    assert_eq!(snapshot.overlays.len(), 1);
}

#[tokio::test]
async fn missing_revision_and_inexact_cue_frames_are_reported_without_faking() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.current, Some(fx.v2_id));

    // Unknown revision must fail instead of falling back to current.
    let unknown = Uuid::from_u128(0xdead_beef);
    let error = build_export_snapshot_for_revision(&fx.workspace, &project, unknown).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains(&unknown.to_string()), "{message}");
    assert!(message.contains("找不到"), "{message}");

    // At 30000/1001, 1001 ms is exactly 30 frames; 1000 ms is fractional and must stay None.
    let mut fractional = fx.v1.clone();
    fractional.rate = Rate { num: 30000, den: 1001 };
    fractional.frames = 30_000;
    let exact = Cue::from_parts(fx.music_id, "effect", 1001, 1001, 0, 1001, -3.0, 10, 20).unwrap();
    let inexact = Cue::from_parts(fx.music_id, "ambience", 1000, 0, 0, 1000, -9.0, 0, 0).unwrap();
    fractional.mix.cues = vec![exact, inexact];

    let snapshot = build_export_snapshot(&fx.workspace, &project, &fractional);
    assert_eq!(snapshot.sequence.duration_seconds_num, 1001);
    assert_eq!(snapshot.sequence.duration_seconds_den, 1);
    assert_eq!(snapshot.sequence.duration_ticks, Some(1001 * TICKS_PER_SECOND));
    assert_eq!(snapshot.mix.cues.len(), 2);
    assert_eq!(snapshot.mix.cues[0].role, "effect");
    assert_eq!(snapshot.mix.cues[0].source_frames, Some(SourceInterval { in_frame: 30, out_frame: 60 }));
    assert_eq!(snapshot.mix.cues[0].timeline_frames, Some(TimelineInterval { start_frame: 30, end_frame: 60 }));
    assert_eq!(snapshot.mix.cues[1].role, "ambience");
    assert_eq!(snapshot.mix.cues[1].source_frames, None);
    assert_eq!(snapshot.mix.cues[1].timeline_frames, None);
    assert_eq!(snapshot.snapshot_warnings.len(), 1, "{:?}", snapshot.snapshot_warnings);
    assert!(snapshot.snapshot_warnings[0].contains("cue 2"));
    assert!(snapshot.snapshot_warnings[0].contains("无法"));
    assert_eq!(snapshot.warnings, check_quality_warnings(&fractional));

    // Multi-track overlay source interval follows the model's required_source_frames at non-unit speed.
    let mut speed_revision = fx.v1.clone();
    speed_revision.overlays[0].speed = 2.0;
    let speed_snapshot = build_export_snapshot(&fx.workspace, &project, &speed_revision);
    match &speed_snapshot.overlays[0].source {
        SnapshotOverlaySource::Asset { source, .. } => {
            let needed = speed_revision.overlays[0].required_source_frames();
            assert_eq!(needed, 300);
            assert_eq!(*source, SourceInterval { in_frame: 1125, out_frame: 1425 });
        }
        other => panic!("expected asset overlay, got {other:?}"),
    }
}

#[tokio::test]
async fn unresolved_references_are_recorded_as_snapshot_warnings() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;
    let missing_asset = Uuid::from_u128(0xbad1);
    let missing_sound = Uuid::from_u128(0xbad2);
    let missing_artwork = Uuid::from_u128(0xbad3);

    let mut broken = fx.v1.clone();
    broken.clips[0].asset_id = missing_asset;
    broken.mix.cues[0].sound_id = missing_sound;
    broken.overlays.push(Overlay {
        id: Uuid::from_u128(0xbad4),
        track: 1,
        source: OverlaySource::Image { id: missing_artwork },
        start_frame: 10,
        end_frame: 20,
        mode: OverlayMode::Full,
        x: 0,
        y: 0,
        width_pct: 100,
        opacity: 100,
        fade_frames: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: -96.0,
    });

    let snapshot = build_export_snapshot(&fx.workspace, &project, &broken);
    assert_eq!(snapshot.clips.len(), 4);
    assert_eq!(snapshot.overlays.len(), 2);
    assert_eq!(snapshot.mix.cues.len(), 1);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains(&missing_asset.to_string())));
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains(&missing_sound.to_string())));
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains(&missing_artwork.to_string())));
    assert!(snapshot.materials.iter().all(|material| {
        material.id != missing_asset && material.id != missing_sound && material.id != missing_artwork
    }));
    // A is still used by c3 and B by c2/c4/ov1; the broken references are not added as fake materials.
    assert_eq!(
        snapshot.materials.iter().map(|material| material.id).collect::<BTreeSet<_>>(),
        [fx.a_id, fx.b_id].into_iter().collect::<BTreeSet<_>>()
    );
    assert_eq!(snapshot.warnings, check_quality_warnings(&broken));
}

#[tokio::test]
async fn invalid_rate_and_missing_transcript_reference_warn_without_fake_frames() {
    let fx = Fixture::new().await;
    let project = fx.workspace.snapshot().await;

    let mut invalid_rate = fx.v1.clone();
    invalid_rate.rate = Rate { num: 0, den: 1 };
    let snapshot = build_export_snapshot(&fx.workspace, &project, &invalid_rate);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains("序列帧率无效")));
    assert!(snapshot
        .mix
        .cues
        .iter()
        .all(|cue| cue.source_frames.is_none() && cue.timeline_frames.is_none()));

    let missing_asset = Uuid::from_u128(0xbeef);
    let mut missing_transcript = fx.v1.clone();
    missing_transcript.captions[0].transcript_asset = Some(missing_asset);
    let snapshot = build_export_snapshot(&fx.workspace, &project, &missing_transcript);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains("转写来源素材") && warning.contains(&missing_asset.to_string())
    }));
    assert_eq!(snapshot.captions[0].transcript_asset, Some(missing_asset));
    assert!(snapshot.materials.iter().all(|material| material.id != missing_asset));
}

#[test]
fn snapshot_material_kinds_and_mode_serialize_clearly() {
    assert_eq!(serde_json::to_value(SnapshotMaterialKind::Audio).unwrap(), json!("audio"));
    assert_eq!(serde_json::to_value(SnapshotOverlayMode::PictureInPicture).unwrap(), json!("picture_in_picture"));
}
