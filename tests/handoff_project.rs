//! T01-C：从 T01-B 素材建立隔离测试项目，输出固定版本与交接比较报告。
//!
//! 默认测试使用临时目录并跳过没有 FFmpeg/FFprobe 的环境；手动生成可交给
//! T02–T04 验证者的项目包到明确输出目录：
//!
//! ```sh
//! CUTLINE_HANDOFF_PROJECT_DIR=/path/to/empty-output \
//!   cargo test --locked --test handoff_project builds_to_requested_directory -- --ignored --nocapture
//! ```

mod support;

use std::collections::BTreeSet;

use support::handoff_media::FfmpegTools;
use support::handoff_project::build_handoff_project_bundle;

#[tokio::test]
async fn builds_fixed_timeline_and_records_exporter_differences() {
    if FfmpegTools::discover().is_err() {
        eprintln!("SKIP builds_fixed_timeline_and_records_exporter_differences: 本机缺少 FFmpeg/FFprobe");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let out_dir = temp.path().join("handoff-bundle");
    let bundle = build_handoff_project_bundle(&out_dir).await.expect("build T01-C handoff bundle");

    assert!(bundle.fcpxml_path.is_file());
    assert!(bundle.srt_path.is_file());
    assert!(bundle.report_path.is_file());
    assert_eq!(bundle.media.directory, out_dir.join("media"));
    assert!(bundle.data_dir.is_dir());
    assert_eq!(bundle.report.schema_version, 1);
    assert_eq!(bundle.report.revision["number"], 1);
    assert_eq!(bundle.report.revision["frames"], 1875);
    assert_eq!(bundle.report.revision["last_frame"], 1874);
    assert_eq!(bundle.report.revision["width"], 1920);
    assert_eq!(bundle.report.revision["height"], 1080);
    assert_eq!(bundle.report.revision["rate"], "25/1");

    // 项目模型与 SRT 应匹配 T01-A；所有不一致项必须进入 differences 并标明后续负责项。
    let mut status_by_id = std::collections::BTreeMap::new();
    for comparison in &bundle.report.comparisons {
        status_by_id.insert(comparison.id.as_str(), comparison.status.as_str());
        assert!(
            matches!(comparison.status.as_str(), "match" | "mismatch" | "unsupported"),
            "unexpected comparison status for {}: {}",
            comparison.id,
            comparison.status
        );
    }
    for id in [
        "project.sequence.video",
        "project.assets",
        "project.clip.c1",
        "project.clip.c2",
        "project.clip.c3",
        "project.clip.c4",
        "project.clips.cuts",
        "project.overlay.ov1",
        "project.caption.cap1",
        "project.caption.cap2",
        "project.audio.music1",
        "project.media_files",
        "export.srt",
        "export.fcpxml.parse",
        "export.fcpxml.format",
        "export.fcpxml.resource_refs",
        "export.fcpxml.main_track",
    ] {
        assert_eq!(status_by_id.get(id), Some(&"match"), "expected {id} to match");
    }
    assert_eq!(status_by_id.get("project.sequence.audio_format"), Some(&"unsupported"));
    assert_eq!(status_by_id.get("project.markers"), Some(&"unsupported"));
    assert_eq!(status_by_id.get("export.fcpxml.overlay.ov1"), Some(&"match"));
    assert_eq!(status_by_id.get("export.fcpxml.caption.cap1"), Some(&"match"));
    assert_eq!(status_by_id.get("export.fcpxml.caption.cap2"), Some(&"match"));
    assert_eq!(status_by_id.get("export.fcpxml.audio.music1"), Some(&"match"));
    assert_eq!(status_by_id.get("export.fcpxml.markers"), Some(&"unsupported"));
    assert_eq!(status_by_id.get("export.fcpxml.media_resources"), Some(&"mismatch"));

    let expected_differences: BTreeSet<&str> = [
        "project.sequence.audio_format",
        "project.markers",
        "export.fcpxml.markers",
        "export.fcpxml.media_resources",
    ]
    .into_iter()
    .collect();
    let actual_differences: BTreeSet<&str> = bundle
        .report
        .differences
        .iter()
        .map(|difference| difference.id.as_str())
        .collect();
    assert_eq!(actual_differences, expected_differences);
    for difference in &bundle.report.differences {
        assert!(!difference.note.is_empty(), "difference {} needs a note", difference.id);
        assert!(difference.follow_up.is_some(), "difference {} needs follow-up owner", difference.id);
    }

    // 报告文件必须是合法 JSON，并能被下一次会话直接读取。
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&bundle.report_path).expect("read report"))
        .expect("saved report must be valid JSON");
    assert_eq!(saved["revision"]["frames"], 1875);
    assert_eq!(saved["timeline"]["clips"].as_array().map(Vec::len), Some(4));
    assert_eq!(saved["timeline"]["overlays"].as_array().map(Vec::len), Some(1));
    assert_eq!(saved["timeline"]["captions"].as_array().map(Vec::len), Some(2));
    assert_eq!(saved["timeline"]["audio"].as_array().map(Vec::len), Some(1));
    assert_eq!(saved["timeline"]["markers"].as_array().map(Vec::len), Some(0));

    let fcpxml = std::fs::read_to_string(&bundle.fcpxml_path).expect("read fcpxml");
    assert!(fcpxml.contains("<fcpxml version=\"1.10\">"));
    assert!(fcpxml.contains("今天讲三个问题"));
    assert!(fcpxml.contains("打开设置，选择导出"));
    let srt = std::fs::read_to_string(&bundle.srt_path).expect("read srt");
    assert!(srt.contains("00:00:04,000 --> 00:00:07,000"));
    assert!(srt.contains("00:00:34,000 --> 00:00:37,000"));

    println!("project workspace: {}", bundle.project_workspace.display());
    println!("project id: {}", bundle.project_id);
    println!("revision: v1 ({})", bundle.revision_id);
    println!("exports: {}", bundle.fcpxml_path.display());
    println!("         {}", bundle.srt_path.display());
    println!("         {}", bundle.report_path.display());
    println!("differences ({}):", bundle.report.differences.len());
    for difference in &bundle.report.differences {
        println!(
            "  - {} [{}]: {}",
            difference.id,
            difference.follow_up.as_deref().unwrap_or("-"),
            difference.note
        );
    }
}

#[tokio::test]
async fn refuses_non_empty_output_directory_without_touching_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let out_dir = temp.path().join("existing-output");
    std::fs::create_dir_all(&out_dir).expect("create existing output");
    let sentinel = out_dir.join("original.mov");
    std::fs::write(&sentinel, b"original bytes must survive").expect("write sentinel");
    let error = build_handoff_project_bundle(&out_dir)
        .await
        .expect_err("non-empty output directory must be refused");
    let message = format!("{error:#}");
    assert!(message.contains("非空"), "error should explain refusal: {message}");
    assert_eq!(std::fs::read(&sentinel).expect("read sentinel"), b"original bytes must survive");
    let entries: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("list output")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["original.mov".to_string()]);
}

#[tokio::test]
#[ignore = "manual: set CUTLINE_HANDOFF_PROJECT_DIR to build a reusable T01-C project bundle in an empty directory"]
async fn builds_to_requested_directory() {
    let out_dir = std::path::PathBuf::from(
        std::env::var_os("CUTLINE_HANDOFF_PROJECT_DIR")
            .expect("set CUTLINE_HANDOFF_PROJECT_DIR to a new or empty output directory"),
    );
    let bundle = build_handoff_project_bundle(&out_dir)
        .await
        .expect("build T01-C project bundle into requested directory");
    println!("bundle directory: {}", bundle.out_dir.display());
    println!("project workspace: {}", bundle.project_workspace.display());
    println!("project id: {}", bundle.project_id);
    println!("revision: v1 ({})", bundle.revision_id);
    println!("fcpxml: {}", bundle.fcpxml_path.display());
    println!("srt: {}", bundle.srt_path.display());
    println!("report: {}", bundle.report_path.display());
    println!("differences: {}", bundle.report.differences.len());
    for difference in &bundle.report.differences {
        println!(
            "  - {} [{}]: {}",
            difference.id,
            difference.follow_up.as_deref().unwrap_or("-"),
            difference.note
        );
    }
    assert!(bundle.fcpxml_path.is_file());
    assert!(bundle.srt_path.is_file());
    assert!(bundle.report_path.is_file());
}
