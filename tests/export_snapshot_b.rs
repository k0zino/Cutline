//! T15-B integration tests: fractional rates, nonzero start time, normalized
//! material mappings, missing-source states, path collection and per-object
//! delivery statuses on the read-only export snapshot.

use std::{
    collections::BTreeSet,
    fs,
    sync::Arc,
};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    cover::Artwork,
    export::{
        DEFAULT_START_TIME_TICKS, ExportSnapshot, SnapshotDeliveryStatus, SnapshotMaterial,
        SnapshotMaterialKind, SnapshotObjectDelivery, SnapshotOptions, SnapshotOverlaySource,
        SnapshotSourceStatus, SourceInterval, TimelineInterval, build_export_snapshot,
        build_export_snapshot_at, build_export_snapshot_for_revision_at,
        build_export_snapshot_for_revision_with_options, build_export_snapshot_with_options, collect_material_paths, collect_missing_materials,
    },
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode,
        OverlaySource, Project, Revision, Transition, TransitionKind, check_quality_warnings,
    },
    store::{Store, Workspace},
    time::{Rate, TICKS_PER_SECOND},
};
use serde_json::json;
use uuid::Uuid;

struct Fixture {
    _tempdir: tempfile::TempDir,
    workspace: Arc<Workspace>,
    project: Project,
    a_id: Uuid,
    b_id: Uuid,
    music_id: Uuid,
    artwork_id: Uuid,
    v1_id: Uuid,
    v2_id: Uuid,
    v1: Revision,
}

impl Fixture {
    async fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&tempdir.path().join("data")).expect("open store");
        let created = store.create("T15-B fixture".into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        drop(store);

        let a_id = Uuid::from_u128(0x1001);
        let b_id = Uuid::from_u128(0x1002);
        let music_id = Uuid::from_u128(0x1004);
        let artwork_id = Uuid::from_u128(0x1006);
        let v1_id = Uuid::from_u128(0x2001);
        let v2_id = Uuid::from_u128(0x2002);
        let v1_overlay_id = Uuid::from_u128(0x2201);
        let v2_overlay_id = Uuid::from_u128(0x2202);
        let v1_clip_ids = [
            Uuid::from_u128(0x2101),
            Uuid::from_u128(0x2102),
            Uuid::from_u128(0x2103),
            Uuid::from_u128(0x2104),
        ];
        let v1_caption_ids = [Uuid::from_u128(0x2301), Uuid::from_u128(0x2302)];
        let v2_clip_id = Uuid::from_u128(0x2401);
        let v2_caption_id = Uuid::from_u128(0x2303);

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
            clips: vec![clip(v2_clip_id, a_id, 0, 300, 0)],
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
                source: OverlaySource::Image { id: artwork_id },
                start_frame: 100,
                end_frame: 300,
                mode: OverlayMode::SplitLeft,
                x: 10,
                y: 10,
                width_pct: 30,
                opacity: 100,
                fade_frames: 0,
                scale: 1.0,
                focus_x: 50,
                focus_y: 50,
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
                highlight: None,
            }],
        };

        let mut project = created;
        project.name = "T15-B fixture project".into();
        project.rate = Some(Rate { num: 25, den: 1 });
        project.assets = vec![
            video_asset(a_id, "A.mov", "mov", 1500, None, None),
            video_asset(b_id, "B.mov", "mov", 1500, None, None),
        ];
        project.artwork = vec![artwork(artwork_id, "title.png")];
        project.sounds = vec![sound(music_id, "M.wav", 60_000)];
        project.revisions = vec![v1.clone(), v2];
        project.current = Some(v2_id);
        project.turns = Vec::new();
        project.covers = Vec::new();
        project.workspace_dir = None;
        project.workspace_files = Vec::new();
        project.workspace_issues = Vec::new();

        fs::write(workspace.dir.join("media").join(format!("{a_id}.mov")), b"source-A").unwrap();
        fs::write(workspace.dir.join("media").join(format!("{b_id}.mov")), b"source-B").unwrap();
        fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
        fs::write(workspace.sound_path(music_id), b"sound-M").unwrap();
        fs::create_dir_all(workspace.dir.join("artwork")).unwrap();
        fs::write(
            workspace.dir.join("artwork").join(format!("{artwork_id}.jpg")),
            b"artwork-title",
        )
        .unwrap();

        workspace
            .update(|stored| {
                *stored = project.clone();
                Ok(())
            })
            .await
            .expect("persist fixture project");

        Self { _tempdir: tempdir, workspace, project, a_id, b_id, music_id, artwork_id, v1_id, v2_id, v1 }
    }

    fn snapshot_v1(&self) -> ExportSnapshot {
        build_export_snapshot(&self.workspace, &self.project, &self.v1)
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

fn video_asset(
    id: Uuid,
    name: &str,
    extension: &str,
    frames: i64,
    external_path: Option<std::path::PathBuf>,
    workspace_rel: Option<String>,
) -> Asset {
    Asset {
        id,
        name: name.into(),
        extension: extension.into(),
        width: 1920,
        height: 1080,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path,
        workspace_rel,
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

fn material(snapshot: &ExportSnapshot, id: Uuid) -> &SnapshotMaterial {
    snapshot
        .materials
        .iter()
        .find(|material| material.id == id)
        .unwrap_or_else(|| panic!("material {id} missing from snapshot"))
}

fn assert_editable(delivery: &SnapshotObjectDelivery) {
    assert_eq!(delivery.status, SnapshotDeliveryStatus::Editable, "{delivery:?}");
    assert_eq!(delivery.reason, None, "{delivery:?}");
    assert!(delivery.is_editable());
}

fn assert_undelivered(delivery: &SnapshotObjectDelivery, needle: &str) {
    assert_eq!(delivery.status, SnapshotDeliveryStatus::Undelivered, "{delivery:?}");
    assert!(!delivery.is_editable());
    let reason = delivery.reason.as_deref().expect("undelivered reason");
    assert!(reason.contains(needle), "reason {reason:?} should contain {needle:?}");
}

fn overlay(id: Uuid, source: OverlaySource, start_frame: i64, end_frame: i64) -> Overlay {
    Overlay {
        id,
        track: 1,
        source,
        start_frame,
        end_frame,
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
    }
}

#[tokio::test]
async fn t01_25fps_frames_and_standard_objects_are_editable() {
    let fx = Fixture::new().await;
    let snapshot = fx.snapshot_v1();

    assert_eq!(snapshot.schema_version, 1);
    assert_eq!(snapshot.project_id, fx.project.id);
    assert_eq!(snapshot.project_name, "T15-B fixture project");
    assert_eq!(snapshot.revision_id, fx.v1_id);
    assert_eq!(snapshot.revision_number, 1);
    assert_eq!(snapshot.parent_revision_id, None);
    assert_eq!(snapshot.actor, "assistant");
    assert_eq!(snapshot.focus_frame, 25);

    let sequence = &snapshot.sequence;
    assert_eq!((sequence.fps_num, sequence.fps_den), (25, 1));
    assert_eq!(sequence.frames, 1875);
    assert_eq!(sequence.last_frame, 1874);
    assert_eq!((sequence.duration_seconds_num, sequence.duration_seconds_den), (75, 1));
    assert_eq!(sequence.duration_ticks, Some(75 * TICKS_PER_SECOND));
    assert_eq!(sequence.start_time_ticks, DEFAULT_START_TIME_TICKS);
    assert_eq!(sequence.start_time_ticks, 0);
    assert_eq!(sequence.ticks_per_second, TICKS_PER_SECOND);
    assert_eq!(sequence.duration_absolute_ticks(), Some(75 * TICKS_PER_SECOND));
    let frame_ticks = TICKS_PER_SECOND / 25;
    assert_eq!(sequence.frame_ticks(0), Some(0));
    assert_eq!(sequence.frame_ticks(1), Some(frame_ticks));
    assert_eq!(sequence.frame_to_ticks(50), Some(2 * TICKS_PER_SECOND));
    assert_eq!(sequence.absolute_frame_ticks(1875), Some(75 * TICKS_PER_SECOND));
    assert_eq!(sequence.absolute_ticks_to_frame(75 * TICKS_PER_SECOND), Some(1875));
    assert_eq!(sequence.absolute_ticks_to_frame(frame_ticks + 1), None);
    assert_eq!(sequence.absolute_frame_seconds(50), Some((2, 1)));

    // Four spine clips match the T01 reference frame-for-frame and are editable.
    let expected_clips = [
        (Uuid::from_u128(0x2101), fx.a_id, 50, 550, 0, 500),
        (Uuid::from_u128(0x2102), fx.b_id, 100, 475, 500, 875),
        (Uuid::from_u128(0x2103), fx.a_id, 650, 1150, 875, 1375),
        (Uuid::from_u128(0x2104), fx.b_id, 600, 1100, 1375, 1875),
    ];
    assert_eq!(snapshot.clips.len(), expected_clips.len());
    for (clip, (id, asset_id, in_frame, out_frame, start, end)) in
        snapshot.clips.iter().zip(expected_clips)
    {
        assert_eq!(clip.clip_id, id);
        assert_eq!(clip.asset_id, asset_id);
        assert_eq!(clip.source, SourceInterval { in_frame, out_frame });
        assert_eq!(clip.timeline, TimelineInterval { start_frame: start, end_frame: end });
        assert_eq!(clip.duration_frames, end - start);
        assert_eq!(
            snapshot.source_interval_ticks(clip.source),
            Some((in_frame * frame_ticks, out_frame * frame_ticks))
        );
        assert_eq!(
            snapshot.absolute_timeline_ticks(clip.timeline),
            Some((start * frame_ticks, end * frame_ticks))
        );
        assert_editable(&clip.delivery);
    }

    let overlay = &snapshot.overlays[0];
    assert_eq!(overlay.track, 2);
    assert_eq!(overlay.timeline, TimelineInterval { start_frame: 800, end_frame: 950 });
    match &overlay.source {
        SnapshotOverlaySource::Asset { asset_id, source } => {
            assert_eq!(*asset_id, fx.b_id);
            assert_eq!(*source, SourceInterval { in_frame: 1125, out_frame: 1275 });
        }
        other => panic!("unexpected overlay source {other:?}"),
    }
    assert_eq!(overlay.muted, true);
    assert_editable(&overlay.delivery);

    assert_eq!(snapshot.captions.len(), 2);
    assert_eq!(snapshot.captions[0].timeline, TimelineInterval { start_frame: 100, end_frame: 175 });
    assert_eq!(snapshot.captions[1].timeline, TimelineInterval { start_frame: 850, end_frame: 925 });
    assert_eq!(snapshot.captions[0].text, "今天讲三个问题");
    assert_eq!(snapshot.captions[1].text, "打开设置，选择导出");
    for caption in &snapshot.captions {
        assert_editable(&caption.delivery);
    }
    assert_eq!(
        snapshot.absolute_timeline_ticks(snapshot.captions[0].timeline),
        Some((100 * frame_ticks, 175 * frame_ticks))
    );

    let cue = &snapshot.mix.cues[0];
    assert_eq!(cue.sound_id, fx.music_id);
    assert_eq!(cue.role, "music");
    assert_eq!(cue.source_frames, Some(SourceInterval { in_frame: 0, out_frame: 1500 }));
    assert_eq!(
        cue.timeline_frames,
        Some(TimelineInterval { start_frame: 250, end_frame: 1750 })
    );
    assert_eq!(
        snapshot.absolute_timeline_ticks(cue.timeline_frames.unwrap()),
        Some((250 * frame_ticks, 1750 * frame_ticks))
    );
    assert_editable(&cue.delivery);

    // Normalized files exist, dedupe paths and expose stable mappings.
    assert_eq!(snapshot.materials.len(), 3);
    for id in [fx.a_id, fx.b_id, fx.music_id] {
        let material = material(&snapshot, id);
        assert_eq!(material.source_status, SnapshotSourceStatus::Available);
        assert!(!material.missing);
        assert_eq!(material.missing_reason, None);
        assert_eq!(material.original_path, None);
        let normalized = material.normalized_path.as_ref().expect("normalized path");
        assert!(normalized.is_file(), "{} must exist", normalized.display());
        assert_eq!(material.resolved_path.as_ref(), Some(normalized));
        assert_eq!(&material.path, normalized);
        assert_editable(&material.delivery);
    }
    let collection = snapshot.path_collection();
    let expected_paths: Vec<_> = [
        fx.workspace.dir.join("media").join(format!("{}.mov", fx.a_id)),
        fx.workspace.dir.join("media").join(format!("{}.mov", fx.b_id)),
        fx.workspace.sound_path(fx.music_id),
    ]
    .into_iter()
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    assert_eq!(collection.paths, expected_paths);
    assert!(collection.missing.is_empty());
    assert_eq!(collect_material_paths(&snapshot), expected_paths);
    assert!(collect_missing_materials(&snapshot).is_empty());
    assert!(collection.paths.iter().all(|path| path.is_file()));

    assert_eq!(snapshot.warnings, check_quality_warnings(&fx.v1));
    assert!(snapshot.warnings.is_empty());
    assert!(snapshot.snapshot_warnings.is_empty(), "{:?}", snapshot.snapshot_warnings);

    let roundtrip: ExportSnapshot =
        serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
    assert_eq!(roundtrip, snapshot);
}

#[tokio::test]
async fn ntsc_30000_1001_long_sequences_do_not_drift() {
    let fx = Fixture::new().await;
    assert_eq!(i128::from(TICKS_PER_SECOND) * 1001 % 30000, 0);
    let frame_ticks = (i128::from(TICKS_PER_SECOND) * 1001 / 30000) as i64;
    assert_eq!(frame_ticks, 8_475_667_200);

    let mut revision = fx.v1.clone();
    revision.rate = Rate { num: 30000, den: 1001 };
    revision.frames = 30_000;
    revision.mix.cues = vec![
        Cue::from_parts(fx.music_id, "effect", 1001, 1001, 0, 1001, -3.0, 10, 20).unwrap(),
        Cue::from_parts(fx.music_id, "ambience", 1000, 0, 0, 1000, -9.0, 0, 0).unwrap(),
    ];

    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &revision);
    let sequence = &snapshot.sequence;
    assert_eq!((sequence.duration_seconds_num, sequence.duration_seconds_den), (1001, 1));
    assert_eq!(sequence.duration_ticks, Some(1001 * TICKS_PER_SECOND));
    assert_eq!(sequence.duration_absolute_ticks(), Some(1001 * TICKS_PER_SECOND));
    assert_eq!(sequence.last_frame, 29_999);
    assert_eq!(sequence.start_time_ticks, 0);

    for frame in [0i64, 1, 29, 30, 15_000, 29_999, 30_000] {
        let expected = frame.checked_mul(frame_ticks).unwrap();
        assert_eq!(sequence.frame_ticks(frame), Some(expected), "frame {frame}");
        assert_eq!(sequence.absolute_frame_ticks(frame), Some(expected), "frame {frame}");
        assert_eq!(sequence.absolute_ticks_to_frame(expected), Some(frame), "frame {frame}");
    }
    let mid = 15_000 * frame_ticks;
    let last = 29_999 * frame_ticks;
    let boundary = 30_000 * frame_ticks;
    assert_eq!(boundary, 1001 * TICKS_PER_SECOND);
    assert_eq!(last + frame_ticks, boundary, "last frame must land exactly on the duration");
    assert_eq!(sequence.absolute_ticks_to_frame(boundary + 1), None);
    assert_eq!(sequence.absolute_ticks_to_frame(frame_ticks - 1), None);
    assert_eq!(sequence.absolute_ticks_to_frame(mid + frame_ticks / 2), None);
    assert_eq!(sequence.absolute_frame_seconds(30_000), Some((1001, 1)));
    assert_eq!(sequence.absolute_frame_seconds(15_000), Some((1001, 2)));

    // 1001 ms = 30 exact frames at 30000/1001; 1000 ms is fractional and stays None.
    assert_eq!(snapshot.mix.cues.len(), 2);
    let exact = &snapshot.mix.cues[0];
    assert_eq!(exact.source_frames, Some(SourceInterval { in_frame: 30, out_frame: 60 }));
    assert_eq!(
        exact.timeline_frames,
        Some(TimelineInterval { start_frame: 30, end_frame: 60 })
    );
    assert_eq!(
        snapshot.absolute_timeline_ticks(exact.timeline_frames.unwrap()),
        Some((30 * frame_ticks, 60 * frame_ticks))
    );
    assert_eq!(snapshot.source_interval_ticks(exact.source_frames.unwrap()), Some((30 * frame_ticks, 60 * frame_ticks)));
    assert_editable(&exact.delivery);
    let inexact = &snapshot.mix.cues[1];
    assert_eq!(inexact.source_frames, None);
    assert_eq!(inexact.timeline_frames, None);
    assert_undelivered(&inexact.delivery, "不能精确换算");
    assert_eq!(snapshot.snapshot_warnings.len(), 1, "{:?}", snapshot.snapshot_warnings);
    assert!(snapshot.snapshot_warnings[0].contains("cue 2"));
    assert!(snapshot.snapshot_warnings[0].contains("无法"));
    assert_eq!(snapshot.warnings, check_quality_warnings(&revision));

    // 30030 frames = 1002.001 s, still exact ticks with no accumulated drift.
    let mut longer = revision.clone();
    longer.frames = 30_030;
    longer.mix = Mix::default();
    let longer_snapshot = build_export_snapshot(&fx.workspace, &fx.project, &longer);
    let longer_sequence = &longer_snapshot.sequence;
    assert_eq!(
        (longer_sequence.duration_seconds_num, longer_sequence.duration_seconds_den),
        (1_002_001, 1000)
    );
    assert_eq!(longer_sequence.last_frame, 30_029);
    assert_eq!(longer_sequence.duration_ticks, Some(30_030 * frame_ticks));
    assert_eq!(longer_sequence.duration_absolute_ticks(), Some(30_030 * frame_ticks));
    assert_eq!(longer_sequence.frame_ticks(30_030), Some(30_030 * frame_ticks));
    assert_eq!(longer_sequence.absolute_ticks_to_frame(30_030 * frame_ticks), Some(30_030));
    assert_eq!(longer_sequence.frame_ticks(30_029).unwrap() + frame_ticks, 30_030 * frame_ticks);
    assert!(longer_snapshot.snapshot_warnings.is_empty(), "{:?}", longer_snapshot.snapshot_warnings);
}

#[tokio::test]
async fn nonzero_start_time_maps_absolute_boundaries_and_source_independently() {
    let fx = Fixture::new().await;
    let start_time_ticks = 3780 * TICKS_PER_SECOND; // 1h03m
    let snapshot = build_export_snapshot_at(&fx.workspace, &fx.project, &fx.v1, start_time_ticks);

    assert_eq!(snapshot.sequence.start_time_ticks, start_time_ticks);
    assert_eq!(snapshot.sequence.frames, 1875);
    assert_eq!(snapshot.sequence.duration_ticks, Some(75 * TICKS_PER_SECOND));
    assert_eq!(
        snapshot.sequence.duration_absolute_ticks(),
        Some(start_time_ticks + 75 * TICKS_PER_SECOND)
    );
    let frame_ticks = TICKS_PER_SECOND / 25;

    assert_eq!(snapshot.absolute_ticks_for_frame(0), Some(start_time_ticks));
    assert_eq!(
        snapshot.absolute_ticks_for_frame(25),
        Some(start_time_ticks + TICKS_PER_SECOND)
    );
    assert_eq!(
        snapshot.absolute_ticks_for_frame(1875),
        Some(start_time_ticks + 75 * TICKS_PER_SECOND)
    );
    assert_eq!(
        snapshot.absolute_timeline_ticks(snapshot.clips[0].timeline),
        Some((start_time_ticks, start_time_ticks + 500 * frame_ticks))
    );
    assert_eq!(
        snapshot.source_interval_ticks(snapshot.clips[0].source),
        Some((50 * frame_ticks, 550 * frame_ticks)),
        "source timing is independent of sequence start time"
    );
    assert_eq!(
        snapshot.absolute_timeline_ticks(snapshot.captions[0].timeline),
        Some((start_time_ticks + 100 * frame_ticks, start_time_ticks + 175 * frame_ticks))
    );
    assert_eq!(
        snapshot.absolute_timeline_ticks(snapshot.overlays[0].timeline),
        Some((start_time_ticks + 800 * frame_ticks, start_time_ticks + 950 * frame_ticks))
    );
    let cue = &snapshot.mix.cues[0];
    assert_eq!(
        snapshot.absolute_timeline_ticks(cue.timeline_frames.unwrap()),
        Some((start_time_ticks + 250 * frame_ticks, start_time_ticks + 1750 * frame_ticks))
    );
    assert_eq!(
        snapshot.source_interval_ticks(cue.source_frames.unwrap()),
        Some((0, 1500 * frame_ticks))
    );

    assert_eq!(snapshot.sequence.absolute_frame_seconds(0), Some((3780, 1)));
    assert_eq!(snapshot.sequence.absolute_frame_seconds(100), Some((3784, 1)));
    assert_eq!(snapshot.sequence.absolute_ticks_to_frame(start_time_ticks), Some(0));
    assert_eq!(
        snapshot.sequence.absolute_ticks_to_frame(start_time_ticks + 100 * frame_ticks),
        Some(100)
    );
    assert_eq!(
        snapshot.sequence.absolute_ticks_to_frame(start_time_ticks + 1875 * frame_ticks),
        Some(1875)
    );
    assert_eq!(snapshot.sequence.absolute_ticks_to_frame(start_time_ticks - 1), None);
    assert_eq!(snapshot.sequence.absolute_ticks_to_frame(start_time_ticks + 1), None);
    assert_eq!(
        snapshot.sequence.absolute_ticks_to_frame(start_time_ticks + frame_ticks + 1),
        None
    );

    for clip in &snapshot.clips {
        assert_editable(&clip.delivery);
    }
    assert_editable(&snapshot.overlays[0].delivery);
    for caption in &snapshot.captions {
        assert_editable(&caption.delivery);
    }
    assert_editable(&cue.delivery);
    assert!(snapshot.snapshot_warnings.is_empty(), "{:?}", snapshot.snapshot_warnings);

    // Default builder keeps start at 0; explicit options/revision helpers match.
    let zero = fx.snapshot_v1();
    assert_eq!(zero.sequence.start_time_ticks, 0);
    assert_ne!(zero, snapshot);
    let via_options = build_export_snapshot_with_options(
        &fx.workspace,
        &fx.project,
        &fx.v1,
        SnapshotOptions::at_start_time_ticks(start_time_ticks),
    );
    assert_eq!(via_options, snapshot);
    assert_eq!(
        build_export_snapshot_for_revision_at(
            &fx.workspace,
            &fx.project,
            fx.v1_id,
            start_time_ticks
        )
        .unwrap(),
        snapshot
    );
    assert_eq!(
        build_export_snapshot_for_revision_with_options(
            &fx.workspace,
            &fx.project,
            fx.v1_id,
            SnapshotOptions::at_start_time_ticks(start_time_ticks),
        )
        .unwrap(),
        snapshot
    );
    let roundtrip: ExportSnapshot =
        serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
    assert_eq!(roundtrip, snapshot);
    assert_eq!(
        serde_json::to_value(&snapshot).unwrap()["sequence"]["start_time_ticks"],
        json!(start_time_ticks)
    );
}

#[tokio::test]
async fn normalized_mapping_missing_external_never_falls_back_to_proxy_and_paths_dedupe() {
    let fx = Fixture::new().await;
    let bound = fx._tempdir.path().join("bound_workspace");
    fs::create_dir_all(&bound).unwrap();
    let mut project = fx.project.clone();
    project.workspace_dir = Some(bound.clone());

    // A: declared external original exists (normalized file also exists but must not win).
    let external_a = bound.join("A.mov");
    fs::write(&external_a, b"original-A").unwrap();
    let asset_a = project.assets.iter_mut().find(|asset| asset.id == fx.a_id).unwrap();
    asset_a.external_path = Some(external_a.clone());
    asset_a.workspace_rel = Some("A.mov".into());

    // B: normalized workspace copy with both original and media copy mapped.
    let original_b = bound.join("B.mov");
    fs::write(&original_b, b"original-B").unwrap();
    let asset_b = project.assets.iter_mut().find(|asset| asset.id == fx.b_id).unwrap();
    asset_b.extension = "mp4".into();
    asset_b.workspace_rel = Some("B.mov".into());
    let normalized_b = fx.workspace.dir.join("media").join(format!("{}.mp4", fx.b_id));
    fs::write(&normalized_b, b"normalized-B").unwrap();

    // C: declared external missing, but a planted media proxy + preview exist.
    let c_id = Uuid::from_u128(0x1008);
    let d_id = Uuid::from_u128(0x1009);
    let missing_c = bound.join("missing").join("C.mov");
    let missing_d = bound.join("missing").join("D.mov");
    let proxy_c = fx.workspace.dir.join("media").join(format!("{c_id}.mov"));
    fs::write(&proxy_c, b"lowres-proxy-C").unwrap();
    let preview_c = fx.workspace.dir.join("revisions").join(fx.v1.id.to_string()).join("preview.mp4");
    fs::create_dir_all(preview_c.parent().unwrap()).unwrap();
    fs::write(&preview_c, b"preview-C").unwrap();
    project.assets.push(video_asset(
        c_id,
        "C.mov",
        "mov",
        1500,
        Some(missing_c.clone()),
        Some("missing/C.mov".into()),
    ));
    // D: declared external missing without any proxy file.
    project.assets.push(video_asset(
        d_id,
        "D.mov",
        "mov",
        1500,
        Some(missing_d.clone()),
        Some("missing/D.mov".into()),
    ));

    let mut revision = fx.v1.clone();
    revision.clips.push(clip(Uuid::from_u128(0x2105), c_id, 0, 50, 1500));
    revision.clips.push(clip(Uuid::from_u128(0x2106), d_id, 0, 50, 1550));

    // Prove the legacy resolver would have returned the planted proxy for C.
    let asset_c = project.asset(c_id).unwrap();
    assert_eq!(fx.workspace.source_path(asset_c), proxy_c);
    assert!(proxy_c.is_file(), "planted proxy must exist");
    let proxy_before = fs::read(&proxy_c).unwrap();
    let preview_before = fs::read(&preview_c).unwrap();

    let snapshot = build_export_snapshot(&fx.workspace, &project, &revision);

    let mat_a = material(&snapshot, fx.a_id);
    assert_eq!(mat_a.source_status, SnapshotSourceStatus::Available);
    assert!(!mat_a.missing);
    assert_eq!(mat_a.original_path, Some(external_a.clone()));
    assert_eq!(
        mat_a.normalized_path,
        Some(fx.workspace.dir.join("media").join(format!("{}.mov", fx.a_id)))
    );
    assert_eq!(mat_a.resolved_path, Some(external_a.clone()));
    assert_eq!(mat_a.path, external_a);
    assert_editable(&mat_a.delivery);

    let mat_b = material(&snapshot, fx.b_id);
    assert_eq!(mat_b.source_status, SnapshotSourceStatus::Available);
    assert!(!mat_b.missing);
    assert_eq!(mat_b.original_path, Some(original_b));
    assert_eq!(mat_b.normalized_path, Some(normalized_b.clone()));
    assert_eq!(mat_b.resolved_path, Some(normalized_b.clone()));
    assert_eq!(mat_b.path, normalized_b);
    assert_editable(&mat_b.delivery);

    let mat_c = material(&snapshot, c_id);
    assert_eq!(mat_c.source_status, SnapshotSourceStatus::MissingExternal);
    assert!(mat_c.missing);
    assert_eq!(mat_c.original_path, Some(missing_c.clone()));
    assert_eq!(mat_c.normalized_path, Some(proxy_c.clone()));
    assert_eq!(mat_c.resolved_path, None, "proxy must never resolve as original");
    assert_eq!(mat_c.path, missing_c, "primary path stays the declared original");
    assert!(
        mat_c.missing_reason.as_deref().unwrap().contains("外部文件缺失"),
        "{:?}",
        mat_c.missing_reason
    );
    assert_undelivered(&mat_c.delivery, "外部文件缺失");

    let mat_d = material(&snapshot, d_id);
    assert_eq!(mat_d.source_status, SnapshotSourceStatus::MissingExternal);
    assert!(mat_d.missing);
    assert_eq!(mat_d.original_path, Some(missing_d.clone()));
    assert_eq!(mat_d.resolved_path, None);
    assert_eq!(mat_d.path, missing_d);
    assert_undelivered(&mat_d.delivery, "外部文件缺失");

    for (clip_index, expected_id, needle) in [(4usize, c_id, "C.mov"), (5usize, d_id, "D.mov")] {
        let clip = &snapshot.clips[clip_index];
        assert_eq!(clip.asset_id, expected_id);
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(!clip.delivery.is_editable());
        let reason = clip.delivery.reason.as_deref().unwrap();
        assert!(reason.contains("外部文件缺失") && reason.contains(needle), "{reason}");
    }
    for clip in &snapshot.clips[..4] {
        assert_editable(&clip.delivery);
    }

    assert_eq!(snapshot.warnings, check_quality_warnings(&revision));
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains(&c_id.to_string()) && warning.contains("外部文件缺失")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains(&d_id.to_string()) && warning.contains("外部文件缺失")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );
    assert_eq!(snapshot.snapshot_warnings.len(), 2, "{:?}", snapshot.snapshot_warnings);

    let collection = snapshot.path_collection();
    let expected_paths: Vec<_> = [
        external_a.clone(),
        normalized_b.clone(),
        fx.workspace.sound_path(fx.music_id),
    ]
    .into_iter()
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    assert_eq!(collection.paths, expected_paths, "paths must be deduped and sorted");
    assert!(collection.paths.iter().all(|path| path.is_file()));
    assert!(!collection.paths.contains(&proxy_c));
    assert!(!collection.paths.contains(&preview_c));
    assert!(!collection.paths.contains(&missing_c));
    assert!(!collection.paths.contains(&missing_d));
    assert_eq!(collect_material_paths(&snapshot), expected_paths);
    assert_eq!(collection.missing.len(), 2);
    for ((missing, expected_id), expected_path) in collection
        .missing
        .iter()
        .zip([c_id, d_id])
        .zip([missing_c.clone(), missing_d.clone()])
    {
        assert_eq!(missing.material_id, expected_id);
        assert_eq!(missing.kind, SnapshotMaterialKind::Video);
        assert_eq!(missing.path, expected_path);
        assert!(missing.reason.contains("外部文件缺失"), "{}", missing.reason);
    }
    assert_eq!(collect_missing_materials(&snapshot), collection.missing);
    let collection_json = serde_json::to_value(&collection).unwrap();
    assert_eq!(collection_json["paths"].as_array().unwrap().len(), 3);
    assert_eq!(collection_json["missing"].as_array().unwrap().len(), 2);

    // Read-only: no files created, proxies/previews untouched.
    assert!(!missing_c.exists());
    assert!(!missing_d.exists());
    assert_eq!(fs::read(&proxy_c).unwrap(), proxy_before);
    assert_eq!(fs::read(&preview_c).unwrap(), preview_before);
    // No extra fallback file was created next to C/D.
    assert!(!fx.workspace.dir.join("media").join(format!("{d_id}.mov")).exists());
}

#[tokio::test]
async fn advanced_properties_and_out_of_bounds_are_reported_without_truncation() {
    let fx = Fixture::new().await;
    let mut revision = fx.v1.clone();
    revision.captions[0].highlight = Some("三个问题".into());
    revision.clips[0].transition_in =
        Some(Transition { kind: TransitionKind::Dissolve, duration_frames: 10 });
    revision.clips[1].speed = 2.0;
    revision.overlays[0].opacity = 80;
    revision.overlays[0].fade_frames = 6;
    revision.mix.cues = vec![
        Cue::from_parts(fx.music_id, "ambience", 2_000, 0, 0, 1_000, -9.0, 0, 0).unwrap(),
        // Starts exactly at sequence end and extends 25 frames beyond it.
        Cue::from_parts(fx.music_id, "effect", 75_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        // Source interval 1475..1525 exceeds the 60 s sound (1500 frames).
        Cue::from_parts(fx.music_id, "effect", 0, 59_000, 0, 2_000, -6.0, 0, 0).unwrap(),
    ];

    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &revision);

    assert_eq!(snapshot.clips[0].delivery.status, SnapshotDeliveryStatus::PartialRender);
    assert!(snapshot.clips[0].delivery.reason.as_deref().unwrap().contains("转场"));
    assert_eq!(snapshot.clips[1].delivery.status, SnapshotDeliveryStatus::PartialRender);
    assert!(snapshot.clips[1].delivery.reason.as_deref().unwrap().contains("变速"));
    assert_editable(&snapshot.clips[2].delivery);
    assert_editable(&snapshot.clips[3].delivery);

    assert_eq!(snapshot.captions[0].delivery.status, SnapshotDeliveryStatus::External);
    assert!(snapshot.captions[0].delivery.reason.as_deref().unwrap().contains("高亮"));
    assert_editable(&snapshot.captions[1].delivery);

    assert_eq!(snapshot.overlays[0].delivery.status, SnapshotDeliveryStatus::PartialRender);
    let overlay_reason = snapshot.overlays[0].delivery.reason.as_deref().unwrap();
    assert!(overlay_reason.contains("透明度") && overlay_reason.contains("淡化"), "{overlay_reason}");

    // Cue 1 is normal.
    assert_editable(&snapshot.mix.cues[0].delivery);
    assert_eq!(
        snapshot.mix.cues[0].timeline_frames,
        Some(TimelineInterval { start_frame: 50, end_frame: 75 })
    );

    // Cue 2 crosses the sequence end: exact interval preserved, never clamped to 1875.
    let cue_over = &snapshot.mix.cues[1];
    assert_eq!(
        cue_over.timeline_frames,
        Some(TimelineInterval { start_frame: 1875, end_frame: 1900 }),
        "cross-boundary cue must not be truncated into a seemingly valid interval"
    );
    assert_eq!(cue_over.source_frames, Some(SourceInterval { in_frame: 0, out_frame: 25 }));
    assert_undelivered(&cue_over.delivery, "超出序列范围");
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains("cue 2") && warning.contains("超出序列范围") && warning.contains("不截断")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );

    // Cue 3 exceeds the source sound duration: exact interval preserved.
    let cue_source = &snapshot.mix.cues[2];
    assert_eq!(
        cue_source.source_frames,
        Some(SourceInterval { in_frame: 1475, out_frame: 1525 }),
        "out-of-material source cue must not be truncated"
    );
    assert_eq!(
        cue_source.timeline_frames,
        Some(TimelineInterval { start_frame: 0, end_frame: 50 })
    );
    assert_undelivered(&cue_source.delivery, "超出声音素材长度");
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains("cue 3")
                && warning.contains("超出声音素材长度")
                && warning.contains("不截断")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );
    assert_eq!(snapshot.snapshot_warnings.len(), 2, "{:?}", snapshot.snapshot_warnings);
    assert_eq!(snapshot.warnings, check_quality_warnings(&revision));
}

#[tokio::test]
async fn missing_references_and_missing_material_sources_mark_objects_undelivered() {
    let fx = Fixture::new().await;
    let missing_asset = Uuid::from_u128(0xbad1);
    let missing_sound = Uuid::from_u128(0xbad2);
    let missing_artwork = Uuid::from_u128(0xbad3);

    let mut broken = fx.v1.clone();
    broken.clips[0].asset_id = missing_asset;
    broken.mix.cues[0].sound_id = missing_sound;
    broken.overlays[0].source = OverlaySource::Image { id: missing_artwork };

    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &broken);
    assert_undelivered(&snapshot.clips[0].delivery, &missing_asset.to_string());
    assert_undelivered(&snapshot.overlays[0].delivery, &missing_artwork.to_string());
    assert_undelivered(&snapshot.mix.cues[0].delivery, &missing_sound.to_string());
    for clip in &snapshot.clips[1..] {
        assert_editable(&clip.delivery);
    }
    for caption in &snapshot.captions {
        assert_editable(&caption.delivery);
    }
    assert!(snapshot.materials.iter().all(|material| {
        material.id != missing_asset
            && material.id != missing_sound
            && material.id != missing_artwork
    }));
    for missing in [missing_asset, missing_sound, missing_artwork] {
        assert!(
            snapshot
                .snapshot_warnings
                .iter()
                .any(|warning| warning.contains(&missing.to_string())),
            "{missing}: {:?}",
            snapshot.snapshot_warnings
        );
    }

    // Existing material whose declared external original is missing: every
    // referencing clip is undelivered even though an internal media file exists.
    let mut project = fx.project.clone();
    let missing_a = fx._tempdir.path().join("missing-A.mov");
    project
        .assets
        .iter_mut()
        .find(|asset| asset.id == fx.a_id)
        .unwrap()
        .external_path = Some(missing_a.clone());
    let snapshot = build_export_snapshot(&fx.workspace, &project, &fx.v1);
    let mat_a = material(&snapshot, fx.a_id);
    assert_eq!(mat_a.source_status, SnapshotSourceStatus::MissingExternal);
    assert!(mat_a.missing);
    assert_eq!(mat_a.resolved_path, None);
    assert_eq!(mat_a.path, missing_a);
    assert!(fx.workspace.dir.join("media").join(format!("{}.mov", fx.a_id)).is_file());
    for clip in &snapshot.clips {
        if clip.asset_id == fx.a_id {
            assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
            assert!(!clip.delivery.is_editable());
            assert!(
                clip.delivery.reason.as_deref().unwrap().contains("外部文件缺失"),
                "{:?}",
                clip.delivery
            );
        } else {
            assert_editable(&clip.delivery);
        }
    }
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains(&fx.a_id.to_string()) && warning.contains("外部文件缺失")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );
    let collection = snapshot.path_collection();
    assert_eq!(collection.missing.len(), 1);
    assert_eq!(collection.missing[0].material_id, fx.a_id);
    assert!(!collection.paths.contains(&missing_a));
    assert!(!collection.paths.iter().any(|path| {
        path.ends_with(format!("{}.mov", fx.a_id))
    }));
}

#[tokio::test]
async fn statuses_start_time_roundtrip_and_current_switch_are_stable() {
    let fx = Fixture::new().await;
    assert_eq!(fx.project.current, Some(fx.v2_id));
    let start_time_ticks = 3600 * TICKS_PER_SECOND;

    let first = build_export_snapshot_for_revision_at(
        &fx.workspace,
        &fx.project,
        fx.v1_id,
        start_time_ticks,
    )
    .unwrap();
    let second = build_export_snapshot_for_revision_with_options(
        &fx.workspace,
        &fx.project,
        fx.v1_id,
        SnapshotOptions::at_start_time_ticks(start_time_ticks),
    )
    .unwrap();
    assert_eq!(first, second);
    let json = serde_json::to_string(&first).unwrap();
    assert_eq!(serde_json::to_string(&second).unwrap(), json);
    let roundtrip: ExportSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtrip, first);

    // Switching current in memory must not leak objects/statuses into explicit versions.
    let mut switched = fx.project.clone();
    switched.current = Some(fx.v1_id);
    assert_eq!(
        build_export_snapshot_for_revision_with_options(
            &fx.workspace,
            &switched,
            fx.v1_id,
            SnapshotOptions::at_start_time_ticks(start_time_ticks),
        )
        .unwrap(),
        first
    );
    let v2 = build_export_snapshot_for_revision_at(
        &fx.workspace,
        &switched,
        fx.v2_id,
        start_time_ticks,
    )
    .unwrap();
    assert_eq!(v2.revision_id, fx.v2_id);
    assert_eq!(v2.revision_number, 2);
    assert_eq!(v2.parent_revision_id, Some(fx.v1_id));
    assert_eq!(v2.captions[0].text, "第二版标题");
    assert_eq!(v2.clips.len(), 1);
    assert_eq!(v2.clips[0].asset_id, fx.a_id);
    assert!(first.clips.iter().all(|clip| clip.clip_id != v2.clips[0].clip_id));
    assert_editable(&v2.clips[0].delivery);
    assert_editable(&v2.overlays[0].delivery);
    assert_editable(&v2.captions[0].delivery);
    assert_editable(&v2.mix.cues[0].delivery);
    for material in &v2.materials {
        assert_eq!(material.source_status, SnapshotSourceStatus::Available);
        assert_editable(&material.delivery);
        assert!(material.resolved_path.as_ref().is_some_and(|path| path.is_file()));
    }
    assert_eq!(
        v2.materials.iter().map(|material| material.id).collect::<BTreeSet<_>>(),
        [fx.a_id, fx.artwork_id, fx.music_id].into_iter().collect::<BTreeSet<_>>()
    );
    switched.current = None;
    assert_eq!(
        build_export_snapshot_for_revision_at(
            &fx.workspace,
            &switched,
            fx.v1_id,
            start_time_ticks
        )
        .unwrap(),
        first
    );

    // Reordering project vectors must not change snapshot bytes or statuses.
    let mut reordered = fx.project.clone();
    reordered.assets.reverse();
    reordered.sounds.reverse();
    reordered.artwork.reverse();
    let reordered_snapshot = build_export_snapshot_for_revision_at(
        &fx.workspace,
        &reordered,
        fx.v1_id,
        start_time_ticks,
    )
    .unwrap();
    assert_eq!(reordered_snapshot, first);
    assert_eq!(serde_json::to_string(&reordered_snapshot).unwrap(), json);

    // Reading snapshots never persists or switches the stored current revision.
    let after = fx.workspace.snapshot().await;
    assert_eq!(after.current, Some(fx.v2_id));
    assert_eq!(after.revisions.len(), 2);

    let value = serde_json::to_value(&first).unwrap();
    assert_eq!(value["sequence"]["start_time_ticks"], json!(start_time_ticks));
    assert_eq!(value["clips"][0]["delivery"]["status"], json!("editable"));
    assert_eq!(value["materials"][0]["source_status"], json!("available"));
    assert_eq!(value["materials"][0]["delivery"]["status"], json!("editable"));
    assert_eq!(
        serde_json::to_value(SnapshotDeliveryStatus::PartialRender).unwrap(),
        json!("partial_render")
    );
    assert_eq!(
        serde_json::to_value(SnapshotDeliveryStatus::Undelivered).unwrap(),
        json!("undelivered")
    );
    assert_eq!(
        serde_json::to_value(SnapshotSourceStatus::MissingExternal).unwrap(),
        json!("missing_external")
    );
}

#[tokio::test]
async fn relative_external_paths_and_special_file_types_are_deterministic() {
    let fx = Fixture::new().await;
    let bound = fx._tempdir.path().join("relative_bound_workspace");
    fs::create_dir_all(&bound).unwrap();
    // Same file name exists under workspace_dir; a relative external_path must
    // still be rejected instead of resolving against CWD or workspace_dir.
    fs::write(bound.join("A.mov"), b"bound-A").unwrap();
    let relative_external = std::path::PathBuf::from("A.mov");
    let dir_external = bound.join("dir.mov");
    fs::create_dir_all(&dir_external).unwrap();
    let missing_external = bound.join("missing.mov");
    let real_file = bound.join("real.mov");
    fs::write(&real_file, b"real-file").unwrap();

    let rel_id = Uuid::from_u128(0x1101);
    let dir_id = Uuid::from_u128(0x1102);
    let missing_id = Uuid::from_u128(0x1103);
    let link_valid_id = Uuid::from_u128(0x1104);
    let link_dangling_id = Uuid::from_u128(0x1105);

    let mut project = fx.project.clone();
    project.workspace_dir = Some(bound.clone());
    project.assets.push(video_asset(
        rel_id,
        "Rel.mov",
        "mov",
        1500,
        Some(relative_external.clone()),
        Some("A.mov".into()),
    ));
    project.assets.push(video_asset(
        dir_id,
        "Dir.mov",
        "mov",
        1500,
        Some(dir_external.clone()),
        None,
    ));
    project.assets.push(video_asset(
        missing_id,
        "Missing.mov",
        "mov",
        1500,
        Some(missing_external.clone()),
        None,
    ));
    #[cfg(unix)]
    {
        let link_valid = bound.join("link-valid.mov");
        std::os::unix::fs::symlink(&real_file, &link_valid).unwrap();
        project.assets.push(video_asset(
            link_valid_id,
            "LinkValid.mov",
            "mov",
            1500,
            Some(link_valid),
            None,
        ));
        let link_dangling = bound.join("link-dangling.mov");
        std::os::unix::fs::symlink(&missing_external, &link_dangling).unwrap();
        project.assets.push(video_asset(
            link_dangling_id,
            "LinkDangling.mov",
            "mov",
            1500,
            Some(link_dangling),
            None,
        ));
    }

    let mut revision = fx.v1.clone();
    revision.clips.push(clip(Uuid::from_u128(0x3101), rel_id, 0, 10, 1100));
    revision.clips.push(clip(Uuid::from_u128(0x3102), dir_id, 0, 10, 1110));
    revision.clips.push(clip(Uuid::from_u128(0x3103), missing_id, 0, 10, 1120));
    #[cfg(unix)]
    {
        revision.clips.push(clip(Uuid::from_u128(0x3104), link_valid_id, 0, 10, 1130));
        revision.clips.push(clip(Uuid::from_u128(0x3105), link_dangling_id, 0, 10, 1140));
    }

    let snapshot = build_export_snapshot(&fx.workspace, &project, &revision);

    let rel = material(&snapshot, rel_id);
    assert_eq!(rel.source_status, SnapshotSourceStatus::MissingExternal);
    assert!(rel.missing);
    assert_eq!(rel.resolved_path, None);
    assert_eq!(rel.original_path, Some(relative_external.clone()));
    assert_eq!(rel.path, relative_external);
    let rel_reason = rel.missing_reason.as_deref().unwrap();
    assert!(rel_reason.contains("relative_path") && rel_reason.contains("相对路径"), "{rel_reason}");
    assert_undelivered(&rel.delivery, "relative_path");
    assert!(bound.join("A.mov").is_file());
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains(&rel_id.to_string()) && warning.contains("relative_path")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );
    let rel_clip = snapshot
        .clips
        .iter()
        .find(|clip| clip.clip_id == Uuid::from_u128(0x3101))
        .unwrap();
    assert_eq!(rel_clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
    assert!(!rel_clip.delivery.is_editable());
    assert!(rel_clip.delivery.reason.as_deref().unwrap().contains("relative_path"));

    let dir = material(&snapshot, dir_id);
    assert_eq!(dir.source_status, SnapshotSourceStatus::MissingExternal);
    assert!(dir.missing);
    assert_eq!(dir.resolved_path, None);
    assert_eq!(dir.path, dir_external);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains(&dir_id.to_string()) && warning.contains("外部文件缺失")
    }));

    let missing = material(&snapshot, missing_id);
    assert_eq!(missing.source_status, SnapshotSourceStatus::MissingExternal);
    assert_eq!(missing.resolved_path, None);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains(&missing_id.to_string()) && warning.contains("外部文件缺失")
    }));

    #[cfg(unix)]
    {
        let link_valid = material(&snapshot, link_valid_id);
        assert_eq!(link_valid.source_status, SnapshotSourceStatus::Available);
        assert!(!link_valid.missing);
        let resolved = link_valid.resolved_path.as_ref().expect("symlink resolves to file");
        assert_eq!(resolved, &bound.join("link-valid.mov"));
        assert!(resolved.is_file());
        assert_editable(&link_valid.delivery);

        let link_dangling = material(&snapshot, link_dangling_id);
        assert_eq!(link_dangling.source_status, SnapshotSourceStatus::MissingExternal);
        assert!(link_dangling.missing);
        assert_eq!(link_dangling.resolved_path, None);
        assert!(snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains(&link_dangling_id.to_string()) && warning.contains("外部文件缺失")
        }));
    }
}

#[tokio::test]
async fn extreme_clip_and_overlay_intervals_and_invalid_speeds_do_not_panic() {
    let fx = Fixture::new().await;
    let mut revision = fx.v1.clone();

    let ids = [
        Uuid::from_u128(0x4001),
        Uuid::from_u128(0x4002),
        Uuid::from_u128(0x4003),
        Uuid::from_u128(0x4004),
        Uuid::from_u128(0x4005),
        Uuid::from_u128(0x4006),
        Uuid::from_u128(0x4007),
    ];
    let mut zero = clip(ids[0], fx.a_id, 0, 100, 0);
    zero.speed = 0.0;
    let mut negative = clip(ids[1], fx.a_id, 0, 100, 100);
    negative.speed = -1.0;
    let mut nan = clip(ids[2], fx.a_id, 0, 100, 200);
    nan.speed = f32::NAN;
    let mut inf = clip(ids[3], fx.a_id, 0, 100, 300);
    inf.speed = f32::INFINITY;
    let extreme_source = clip(ids[4], fx.a_id, i64::MIN, i64::MAX, 0);
    let start_overflow = clip(ids[5], fx.a_id, 0, 100, i64::MAX);
    let negative_start = clip(ids[6], fx.a_id, 0, 100, i64::MIN);
    revision.clips.extend([
        zero,
        negative,
        nan,
        inf,
        extreme_source,
        start_overflow,
        negative_start,
    ]);

    let ov_minmax_id = Uuid::from_u128(0x5001);
    let ov_zero_speed_id = Uuid::from_u128(0x5002);
    let ov_source_overflow_id = Uuid::from_u128(0x5003);
    let mut ov_zero_speed = overlay(
        ov_zero_speed_id,
        OverlaySource::Asset { id: fx.b_id, in_frame: 0 },
        100,
        200,
    );
    ov_zero_speed.speed = 0.0;
    revision.overlays.extend([
        overlay(
            ov_minmax_id,
            OverlaySource::Asset { id: fx.b_id, in_frame: 0 },
            i64::MIN,
            i64::MAX,
        ),
        ov_zero_speed,
        overlay(
            ov_source_overflow_id,
            OverlaySource::Asset { id: fx.b_id, in_frame: i64::MAX },
            300,
            400,
        ),
    ]);

    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &revision);
    let find_clip = |id: Uuid| snapshot.clips.iter().find(|clip| clip.clip_id == id).unwrap();
    let find_overlay = |id: Uuid| snapshot.overlays.iter().find(|overlay| overlay.id == id).unwrap();

    // Unchanged baseline objects stay editable.
    for clip in &snapshot.clips[..4] {
        assert_editable(&clip.delivery);
    }
    assert_editable(&snapshot.overlays[0].delivery);

    for (id, speed) in [
        (ids[0], 0.0f32),
        (ids[1], -1.0f32),
        (ids[2], f32::NAN),
        (ids[3], f32::INFINITY),
    ] {
        let clip = find_clip(id);
        assert_eq!(clip.source, SourceInterval { in_frame: 0, out_frame: 100 });
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(!clip.delivery.is_editable());
        assert!(clip.delivery.reason.as_deref().unwrap().contains("速度无效"));
        assert!(
            snapshot.snapshot_warnings.iter().any(|warning| {
                warning.contains(&id.to_string()) && warning.contains("速度无效")
            }),
            "speed {speed}: {:?}",
            snapshot.snapshot_warnings
        );
    }

    let extreme = find_clip(ids[4]);
    assert_eq!(
        extreme.source,
        SourceInterval { in_frame: i64::MIN, out_frame: i64::MAX }
    );
    assert_eq!(extreme.timeline, TimelineInterval { start_frame: 0, end_frame: 0 });
    assert_eq!(extreme.duration_frames, 0);
    assert_undelivered(&extreme.delivery, "源长度溢出");
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains(&ids[4].to_string()) && warning.contains("源长度溢出")
    }));

    let overflow_start = find_clip(ids[5]);
    assert_eq!(overflow_start.source, SourceInterval { in_frame: 0, out_frame: 100 });
    assert_eq!(
        overflow_start.timeline,
        TimelineInterval { start_frame: i64::MAX, end_frame: i64::MAX }
    );
    assert_eq!(overflow_start.duration_frames, 0);
    assert_undelivered(&overflow_start.delivery, "时间线结束帧溢出");
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains(&ids[5].to_string()) && warning.contains("时间线结束帧溢出")
    }));

    let min_start = find_clip(ids[6]);
    assert_eq!(min_start.source, SourceInterval { in_frame: 0, out_frame: 100 });
    assert_eq!(
        min_start.timeline,
        TimelineInterval { start_frame: i64::MIN, end_frame: i64::MIN + 100 }
    );
    assert_eq!(min_start.duration_frames, 100);
    assert_undelivered(&min_start.delivery, "时间线区间");
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains(&ids[6].to_string()) && warning.contains("时间线区间")
    }));

    let ov_minmax = find_overlay(ov_minmax_id);
    assert_eq!(
        ov_minmax.timeline,
        TimelineInterval { start_frame: i64::MIN, end_frame: i64::MAX }
    );
    assert_eq!(ov_minmax.duration_frames, 0);
    assert_undelivered(&ov_minmax.delivery, "持续时间溢出");
    match &ov_minmax.source {
        SnapshotOverlaySource::Asset { source, .. } => {
            assert_eq!(*source, SourceInterval { in_frame: 0, out_frame: 0 });
        }
        other => panic!("unexpected source {other:?}"),
    }

    let ov_zero = find_overlay(ov_zero_speed_id);
    assert_eq!(ov_zero.duration_frames, 100);
    assert_undelivered(&ov_zero.delivery, "速度无效");
    match &ov_zero.source {
        SnapshotOverlaySource::Asset { source, .. } => {
            assert_eq!(*source, SourceInterval { in_frame: 0, out_frame: 0 });
        }
        other => panic!("unexpected source {other:?}"),
    }

    let ov_overflow = find_overlay(ov_source_overflow_id);
    assert_eq!(ov_overflow.duration_frames, 100);
    assert_undelivered(&ov_overflow.delivery, "源结束帧溢出");
    match &ov_overflow.source {
        SnapshotOverlaySource::Asset { source, .. } => {
            assert_eq!(
                *source,
                SourceInterval { in_frame: i64::MAX, out_frame: i64::MAX }
            );
        }
        other => panic!("unexpected source {other:?}"),
    }
    for (id, needle) in [
        (ov_minmax_id, "持续时间溢出"),
        (ov_zero_speed_id, "速度无效"),
        (ov_source_overflow_id, "源结束帧溢出"),
    ] {
        assert!(
            snapshot.snapshot_warnings.iter().any(|warning| {
                warning.contains(&id.to_string()) && warning.contains(needle)
            }),
            "{id}: {:?}",
            snapshot.snapshot_warnings
        );
    }
}

#[tokio::test]
async fn extreme_rates_and_duration_overflow_are_safe_and_undeliverable() {
    let fx = Fixture::new().await;
    let extreme_rate = Rate { num: 1, den: u32::MAX };
    assert!(extreme_rate.ticks(i64::MAX).is_err());
    assert!(extreme_rate.ticks(1).is_err());

    let mut extreme = fx.v1.clone();
    extreme.rate = extreme_rate;
    extreme.frames = i64::MAX;
    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &extreme);
    assert_eq!(snapshot.sequence.frames, i64::MAX);
    assert!(!snapshot.sequence.time_representable);
    assert!(!snapshot.sequence.duration_seconds_exact);
    assert_eq!(
        (snapshot.sequence.duration_seconds_num, snapshot.sequence.duration_seconds_den),
        (0, 0)
    );
    assert_eq!(snapshot.sequence.duration_ticks, None);
    assert_eq!(snapshot.sequence.duration_absolute_ticks(), None);
    assert_eq!(snapshot.sequence.frame_ticks(1), None);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains("无法对齐")));
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains("时长秒数")));
    for clip in &snapshot.clips {
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(!clip.delivery.is_editable());
        assert!(clip.delivery.reason.as_deref().unwrap().contains("无法对齐"));
    }
    for overlay in &snapshot.overlays {
        assert_eq!(overlay.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }
    for caption in &snapshot.captions {
        assert_eq!(caption.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }
    for cue in &snapshot.mix.cues {
        assert_eq!(cue.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }

    let mut huge_ntsc = fx.v1.clone();
    huge_ntsc.rate = Rate { num: 30000, den: 1001 };
    huge_ntsc.frames = i64::MAX;
    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &huge_ntsc);
    assert_eq!(snapshot.sequence.frame_ticks(1), Some(8_475_667_200));
    assert_eq!(snapshot.sequence.duration_ticks, None);
    assert!(!snapshot.sequence.duration_seconds_exact);
    assert_eq!(
        (snapshot.sequence.duration_seconds_num, snapshot.sequence.duration_seconds_den),
        (0, 0),
        "overflow must not be clamped into a fake reduced rational"
    );
    assert!(!snapshot.sequence.time_representable);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains("时长秒数") && warning.contains("30000/1001")
    }));
    assert!(snapshot.snapshot_warnings.iter().any(|warning| warning.contains("tick")));
    for clip in &snapshot.clips {
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(clip.delivery.reason.as_deref().unwrap().contains("精确表示"));
    }
    for caption in &snapshot.captions {
        assert_eq!(caption.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(caption.delivery.reason.as_deref().unwrap().contains("精确表示"));
    }
    for cue in &snapshot.mix.cues {
        assert_eq!(cue.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }
}

#[tokio::test]
async fn unaligned_invalid_rates_and_negative_frames_are_not_editable() {
    let fx = Fixture::new().await;
    let rate_23 = Rate { num: 23, den: 1 };
    assert!(rate_23.ticks(1).is_err());

    let mut unaligned = fx.v1.clone();
    unaligned.rate = rate_23;
    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &unaligned);
    assert_eq!(snapshot.sequence.frame_ticks(1), None);
    assert_eq!(snapshot.sequence.duration_ticks, None);
    assert!(!snapshot.sequence.time_representable);
    assert!(snapshot.snapshot_warnings.iter().any(|warning| {
        warning.contains("无法对齐") && warning.contains("23/1")
    }));
    for clip in &snapshot.clips {
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(!clip.delivery.is_editable());
        assert!(clip.delivery.reason.as_deref().unwrap().contains("无法对齐"));
    }
    for overlay in &snapshot.overlays {
        assert_eq!(overlay.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(overlay.delivery.reason.as_deref().unwrap().contains("无法对齐"));
    }
    for caption in &snapshot.captions {
        assert_eq!(caption.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(caption.delivery.reason.as_deref().unwrap().contains("无法对齐"));
    }
    let cue = &snapshot.mix.cues[0];
    assert!(cue.source_frames.is_some() && cue.timeline_frames.is_some());
    assert_eq!(cue.delivery.status, SnapshotDeliveryStatus::Undelivered);
    assert!(cue.delivery.reason.as_deref().unwrap().contains("无法对齐"));

    let mut invalid_rate = fx.v1.clone();
    invalid_rate.rate = Rate { num: 0, den: 1 };
    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &invalid_rate);
    assert!(!snapshot.sequence.time_representable);
    assert!(!snapshot.sequence.duration_seconds_exact);
    assert_eq!(
        (snapshot.sequence.duration_seconds_num, snapshot.sequence.duration_seconds_den),
        (0, 0)
    );
    assert!(snapshot
        .snapshot_warnings
        .iter()
        .any(|warning| warning.contains("序列帧率无效")));
    for clip in &snapshot.clips {
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(clip.delivery.reason.as_deref().unwrap().contains("序列帧率无效"));
    }
    for caption in &snapshot.captions {
        assert_eq!(caption.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(caption.delivery.reason.as_deref().unwrap().contains("序列帧率无效"));
    }

    for frames in [-10i64, i64::MIN] {
        let mut negative = fx.v1.clone();
        negative.frames = frames;
        let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &negative);
        assert_eq!(snapshot.sequence.frames, frames);
        assert_eq!(snapshot.sequence.last_frame, frames.saturating_sub(1));
        assert!(!snapshot.sequence.time_representable);
        assert_eq!(snapshot.sequence.duration_ticks, None);
        assert!(!snapshot.sequence.duration_seconds_exact);
        assert_eq!(
            (snapshot.sequence.duration_seconds_num, snapshot.sequence.duration_seconds_den),
            (0, 0)
        );
        assert!(
            snapshot.snapshot_warnings.iter().any(|warning| {
                warning.contains("非法序列帧数") && warning.contains("帧数为负")
            }),
            "{:?}",
            snapshot.snapshot_warnings
        );
        for clip in &snapshot.clips {
            assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
            assert!(!clip.delivery.is_editable());
            assert!(clip.delivery.reason.as_deref().unwrap().contains("非法序列帧数"));
        }
        for caption in &snapshot.captions {
            assert_eq!(caption.delivery.status, SnapshotDeliveryStatus::Undelivered);
        }
    }

    // Existing zero-frame convention: last_frame = -1, exact zero duration, no warning.
    let mut zero = fx.v1.clone();
    zero.clips.clear();
    zero.overlays.clear();
    zero.captions.clear();
    zero.mix = Mix::default();
    zero.frames = 0;
    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &zero);
    assert_eq!(snapshot.sequence.frames, 0);
    assert_eq!(snapshot.sequence.last_frame, -1);
    assert_eq!(
        (snapshot.sequence.duration_seconds_num, snapshot.sequence.duration_seconds_den),
        (0, 1)
    );
    assert!(snapshot.sequence.duration_seconds_exact);
    assert_eq!(snapshot.sequence.duration_ticks, Some(0));
    assert_eq!(snapshot.sequence.duration_absolute_ticks(), Some(0));
    assert!(snapshot.sequence.time_representable);
    assert!(snapshot.snapshot_warnings.is_empty(), "{:?}", snapshot.snapshot_warnings);
}

#[tokio::test]
async fn zero_duration_cue_uses_duration_reason_without_false_source_overflow() {
    let fx = Fixture::new().await;
    let mut revision = fx.v1.clone();
    revision.mix.cues = vec![
        Cue::from_parts(fx.music_id, "music", 10_000, 0, 0, 0, -12.0, 0, 0).unwrap(),
    ];
    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &revision);
    let cue = &snapshot.mix.cues[0];
    assert_eq!(cue.duration_ms, 0);
    assert_eq!(cue.delivery.status, SnapshotDeliveryStatus::Undelivered);
    assert!(!cue.delivery.is_editable());
    let reason = cue.delivery.reason.as_deref().unwrap();
    assert!(reason.contains("时长为 0"), "{reason}");
    assert!(!reason.contains("超出声音素材长度"), "{reason}");
    assert!(
        snapshot
            .snapshot_warnings
            .iter()
            .any(|warning| warning.contains("cue 1") && warning.contains("时长为 0")),
        "{:?}",
        snapshot.snapshot_warnings
    );
    assert!(
        snapshot
            .snapshot_warnings
            .iter()
            .all(|warning| !warning.contains("超出声音素材长度")),
        "{:?}",
        snapshot.snapshot_warnings
    );
}

#[tokio::test]
async fn extreme_start_time_plus_duration_is_not_reported_representable() {
    let fx = Fixture::new().await;
    let snapshot = build_export_snapshot_at(&fx.workspace, &fx.project, &fx.v1, i64::MAX);
    assert!(!snapshot.sequence.time_representable);
    assert_eq!(snapshot.sequence.absolute_frame_ticks(1), None);
    assert_eq!(snapshot.sequence.duration_absolute_ticks(), None);
    assert!(
        snapshot.snapshot_warnings.iter().any(|warning| {
            warning.contains("起始时间与时长相加超出 tick 可表示范围")
        }),
        "{:?}",
        snapshot.snapshot_warnings
    );
    for clip in &snapshot.clips {
        assert_eq!(clip.delivery.status, SnapshotDeliveryStatus::Undelivered);
        assert!(!clip.delivery.is_editable());
    }
    for caption in &snapshot.captions {
        assert_eq!(caption.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }
    for overlay in &snapshot.overlays {
        assert_eq!(overlay.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }
    for cue in &snapshot.mix.cues {
        assert_eq!(cue.delivery.status, SnapshotDeliveryStatus::Undelivered);
    }

    // One tick below overflow still keeps the sequence representable and editable.
    let duration_ticks = fx.v1.rate.ticks(fx.v1.frames).expect("fixture duration ticks");
    let safe_start = i64::MAX - duration_ticks;
    let safe = build_export_snapshot_at(&fx.workspace, &fx.project, &fx.v1, safe_start);
    assert!(safe.sequence.time_representable);
    assert_eq!(safe.sequence.duration_absolute_ticks(), Some(i64::MAX));
    assert!(safe.clips.iter().all(|clip| clip.delivery.is_editable()));
}
