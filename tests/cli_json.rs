//! T09-A: standalone CLI JSON behavior for `project open|locate` and `inspect`.
//!
//! These tests launch the real binary with an isolated `--data` directory and
//! scrub `CUTLINE_URL` / `CUTLINE_INTERNAL_TOKEN` / `CUTLINE_PROJECT_ID` /
//! `CUTLINE_DATA`. They do not invoke FFmpeg or any external network; the
//! session-isolation test only binds a loopback listener to prove no HTTP
//! connection is made.

use std::{
    fs,
    net::TcpListener,
    path::Path,
    process::Command,
};

use cutline::{
    application::{
        inspect::{compact_project_digest, project_view},
        locate,
    },
    project::{Asset, Clip, Revision},
    store::Store,
    time::Rate,
};
use serde_json::{Value, json};
use uuid::Uuid;

struct CliRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn clean_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cutline"));
    for key in [
        "CUTLINE_URL",
        "CUTLINE_INTERNAL_TOKEN",
        "CUTLINE_PROJECT_ID",
        "CUTLINE_DATA",
        "CUTLINE_PORT",
    ] {
        command.env_remove(key);
    }
    command
}

fn run_cmd(mut command: Command) -> CliRun {
    let output = command.output().expect("run cutline binary");
    CliRun {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("utf8 stdout"),
        stderr: String::from_utf8(output.stderr).expect("utf8 stderr"),
    }
}

fn run_args(args: &[&str]) -> CliRun {
    let mut command = clean_command();
    command.args(args);
    run_cmd(command)
}

fn run_project(sub: &str, folder: &Path, data: Option<&Path>) -> CliRun {
    let mut command = clean_command();
    command.arg("project").arg(sub).arg(folder);
    if let Some(data) = data {
        command.arg("--data").arg(data);
    }
    run_cmd(command)
}

fn run_inspect(folder: &Path, data: &Path, extra: &[&str]) -> CliRun {
    let mut command = clean_command();
    command.arg("inspect").arg(folder).arg("--data").arg(data).args(extra);
    run_cmd(command)
}

fn assert_keys_in_order(raw: &str, tokens: &[&str]) {
    let mut offset = 0usize;
    for token in tokens {
        let Some(pos) = raw[offset..].find(token) else {
            panic!("expected {token:?} after byte {offset} in {raw:?}");
        };
        offset += pos + token.len();
    }
}

fn assert_success(run: &CliRun) -> Value {
    assert_eq!(run.code, Some(0), "expected exit 0; stderr={:?}", run.stderr);
    assert!(run.stderr.is_empty(), "stderr must be empty on success: {:?}", run.stderr);
    let raw = run.stdout.strip_suffix('\n').expect("stdout ends with one newline");
    assert!(!raw.contains('\n'), "stdout must be exactly one JSON line: {:?}", run.stdout);
    assert_keys_in_order(raw, &["\"ok\":true"]);
    let value: Value = serde_json::from_str(raw).expect("stdout is valid JSON");
    assert_eq!(value["ok"], true);
    value
}

fn assert_error(run: &CliRun, expected_code: &str, expected_exit: i32) -> Value {
    assert_eq!(
        run.code,
        Some(expected_exit),
        "unexpected exit code; code={expected_code}; stderr={:?}",
        run.stderr
    );
    assert!(run.stdout.is_empty(), "stdout must be empty on error: {:?}", run.stdout);
    let raw = run.stderr.strip_suffix('\n').expect("stderr ends with one newline");
    assert!(!raw.contains('\n'), "stderr must be exactly one JSON line: {:?}", run.stderr);
    assert_keys_in_order(
        raw,
        &["\"ok\":false", "\"error\":{", "\"code\":", "\"message\":"],
    );
    let value: Value = serde_json::from_str(raw).expect("stderr is valid JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], expected_code);
    assert!(value["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
    value
}

fn manifest_bytes(data: &Path, id: Uuid) -> Vec<u8> {
    fs::read(data.join("projects").join(id.to_string()).join("project.json"))
        .expect("read project.json")
}

fn project_dir_count(data: &Path) -> usize {
    let Ok(entries) = fs::read_dir(data.join("projects")) else {
        return 0;
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .count()
}

async fn read_reference(data: &Path, id: Uuid) -> (Value, String, Vec<u8>, usize) {
    let store = Store::open(data).expect("verification Store::open");
    let workspace = store.get(id).await.expect("verification workspace");
    let project = workspace.snapshot().await;
    let view = project_view(&workspace, &project);
    let compact = compact_project_digest(&workspace, &project);
    let bytes = manifest_bytes(data, id);
    (view, compact, bytes, project.revisions.len())
}

async fn seed_revision_project(data: &Path, workspace_dir: &Path, name: &str) -> (Uuid, Uuid) {
    let canonical = workspace_dir.canonicalize().expect("canonical workspace");
    let store = Store::open(data).expect("seed Store::open");
    let created = store.create(name.into()).await.expect("seed create");
    let workspace = store.get(created.id).await.expect("seed workspace");
    let asset = Asset {
        id: Uuid::new_v4(),
        name: "sample.mp4".into(),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames: 100,
        has_audio: true,
        cuts: vec![50],
        samples: vec![0, 50, 99],
        external_path: None,
        workspace_rel: None,
    };
    let clip = Clip {
        id: Uuid::new_v4(),
        asset_id: asset.id,
        in_frame: 0,
        out_frame: 100,
        start_frame: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    };
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Default::default(),
        overlays: vec![],
        captions: vec![],
    };
    let revision_id = revision.id;
    workspace
        .update(move |project| {
            project.workspace_dir = Some(canonical);
            project.rate = Some(Rate { num: 25, den: 1 });
            project.assets.push(asset);
            project.revisions.push(revision);
            project.current = Some(revision_id);
            Ok(())
        })
        .await
        .expect("seed project state");
    let project_id = created.id;
    drop(workspace);
    drop(store);
    (project_id, revision_id)
}

#[tokio::test]
async fn locate_unbound_returns_stable_project_not_found_without_creating_data_or_project() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("empty-workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");

    let first = run_project("locate", &workspace, Some(&data));
    let value = assert_error(&first, "project_not_found", 3);
    assert_eq!(
        value["error"]["message"],
        "当前数据目录中没有绑定到此工作区的项目"
    );
    let second = run_project("locate", &workspace, Some(&data));
    assert_error(&second, "project_not_found", 3);
    assert_eq!(first.stderr, second.stderr, "same input must produce identical stderr");
    assert!(!data.exists(), "locate must not create the data directory");

    let inspect = run_inspect(&workspace, &data, &[]);
    assert_error(&inspect, "project_not_found", 3);
    assert!(!data.exists(), "inspect must not create the data directory");

    // --project on an unbound folder still reports project_not_found first.
    let inspect_with_project = run_inspect(&workspace, &data, &["--project", &Uuid::new_v4().to_string()]);
    assert_error(&inspect_with_project, "project_not_found", 3);
    assert!(!data.exists());

    // Existing but empty data directory: still project_not_found, still no project.
    fs::create_dir_all(&data).expect("empty data dir");
    let locate_existing = run_project("locate", &workspace, Some(&data));
    assert_error(&locate_existing, "project_not_found", 3);
    assert!(!data.join("projects").exists(), "no project tree should be created");
    assert_eq!(project_dir_count(&data), 0);
}

#[tokio::test]
async fn open_empty_directory_is_idempotent_canonical_and_locatable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("empty");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let canon_workspace = workspace.canonicalize().expect("canonical workspace");

    let opened = run_project("open", &workspace, Some(&data));
    let value = assert_success(&opened);
    assert_eq!(value["command"], "project.open");
    let canon_data = data.canonicalize().expect("canonical data dir");
    assert_eq!(value["data_dir"], json!(canon_data));
    let project = &value["project"];
    assert_eq!(project["name"], "empty");
    assert_eq!(project["workspace_dir"], json!(canon_workspace));
    assert_eq!(project["created"], true);
    assert_eq!(project["version_count"], 0);
    assert_eq!(project["current_revision"], Value::Null);
    let id = Uuid::parse_str(project["id"].as_str().expect("project id")).expect("uuid");
    assert_keys_in_order(
        opened.stdout.trim_end(),
        &[
            "\"ok\":true",
            "\"command\":\"project.open\"",
            "\"project\":{",
            "\"id\":",
            "\"name\":",
            "\"workspace_dir\":",
            "\"version_count\":",
            "\"current_revision\":",
            "\"created\":",
            "\"data_dir\":",
        ],
    );
    assert_eq!(project_dir_count(&data), 1);
    let bytes_after_open = manifest_bytes(&data, id);

    // Repeated open: same project, created=false, no new project/revision, manifest untouched.
    let opened_again = run_project("open", &workspace, Some(&data));
    let value_again = assert_success(&opened_again);
    assert_eq!(value_again["command"], "project.open");
    assert_eq!(value_again["project"]["id"], json!(id));
    assert_eq!(value_again["project"]["created"], false);
    assert_eq!(value_again["project"]["version_count"], 0);
    assert_eq!(value_again["project"]["current_revision"], Value::Null);
    assert_eq!(value_again["project"]["workspace_dir"], json!(canon_workspace));
    assert_eq!(project_dir_count(&data), 1);
    assert_eq!(manifest_bytes(&data, id), bytes_after_open, "empty re-open must not rewrite project.json");

    // Locate returns the same project and does not include `created` or mutate the manifest.
    let located = run_project("locate", &workspace, Some(&data));
    let value_located = assert_success(&located);
    assert_eq!(value_located["command"], "project.locate");
    assert_eq!(value_located["project"]["id"], json!(id));
    assert_eq!(value_located["project"]["name"], "empty");
    assert_eq!(value_located["project"]["workspace_dir"], json!(canon_workspace));
    assert_eq!(value_located["project"]["version_count"], 0);
    assert_eq!(value_located["project"]["current_revision"], Value::Null);
    assert!(value_located["project"].get("created").is_none());
    assert_eq!(value_located["data_dir"], json!(canon_data));
    assert_keys_in_order(
        located.stdout.trim_end(),
        &[
            "\"ok\":true",
            "\"command\":\"project.locate\"",
            "\"project\":{",
            "\"id\":",
            "\"name\":",
            "\"workspace_dir\":",
            "\"version_count\":",
            "\"current_revision\":",
            "\"data_dir\":",
        ],
    );
    assert_eq!(manifest_bytes(&data, id), bytes_after_open);

    // Relative path resolves against the command working directory and canonicalizes.
    let mut command = clean_command();
    command.current_dir(temp.path()).args(["project", "locate", "empty", "--data", "data"]);
    let relative = run_cmd(command);
    let value_relative = assert_success(&relative);
    assert_eq!(value_relative["project"]["id"], json!(id));
    assert_eq!(value_relative["project"]["workspace_dir"], json!(canon_workspace));

    // Symlink to the workspace canonicalizes to the same bound folder/project.
    #[cfg(unix)]
    {
        let link = temp.path().join("empty-link");
        std::os::unix::fs::symlink(&workspace, &link).expect("symlink workspace");
        let via_link = run_project("locate", &link, Some(&data));
        let value_link = assert_success(&via_link);
        assert_eq!(value_link["project"]["id"], json!(id));
        assert_eq!(value_link["project"]["workspace_dir"], json!(canon_workspace));
    }

    // Reusable application list API sees the same bound project.
    let listed = locate::list_projects(&data).await.expect("list projects");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].workspace_dir, canon_workspace);
    assert_eq!(listed[0].created, None);
}

#[cfg(windows)]
#[test]
fn legacy_drive_path_reopens_the_same_project_without_rewriting_it() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("旧工作区");
    let data = temp.path().join("data");
    fs::create_dir(&folder).unwrap();
    let opened = assert_success(&run_project("open", &folder, Some(&data)));
    let id = opened["project"]["id"].as_str().unwrap();
    let manifest = data.join("projects").join(id).join("project.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let canonical = folder.canonicalize().unwrap();
    let legacy = canonical.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
    saved["workspace_dir"] = json!(legacy);
    let original = serde_json::to_vec(&saved).unwrap();
    fs::write(&manifest, &original).unwrap();

    for command in ["locate", "open"] {
        let result = assert_success(&run_project(command, &folder, Some(&data)));
        assert_eq!(result["project"]["id"], id);
        assert_eq!(result["project"]["workspace_dir"], json!(canonical));
        assert_eq!(fs::read(&manifest).unwrap(), original);
    }
    assert_eq!(project_dir_count(&data), 1);
}

#[tokio::test]
async fn open_indexes_workspace_docs_without_ffmpeg_or_duplicate_writes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("docs-ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    fs::write(workspace.join("notes.md"), "# 提纲\n").expect("write doc");
    let data = temp.path().join("data");

    let opened = run_project("open", &workspace, Some(&data));
    let value = assert_success(&opened);
    let id = Uuid::parse_str(value["project"]["id"].as_str().expect("id")).expect("uuid");
    assert_eq!(value["project"]["created"], true);
    assert_eq!(value["project"]["name"], "docs-ws");
    assert_eq!(value["project"]["version_count"], 0);
    let bytes = manifest_bytes(&data, id);

    let inspected = run_inspect(&workspace, &data, &[]);
    let inspected_value = assert_success(&inspected);
    assert_eq!(inspected_value["summary"], "0 个素材 · 0 个片段");
    assert_eq!(inspected_value["content"]["workspace_files"], json!(["notes.md"]));
    assert_eq!(inspected_value["content"]["assets"], json!([]));
    assert_eq!(inspected_value["content"]["current_revision"], Value::Null);
    assert_eq!(manifest_bytes(&data, id), bytes, "inspect is read-only");

    let again = run_project("open", &workspace, Some(&data));
    let again_value = assert_success(&again);
    assert_eq!(again_value["project"]["id"], json!(id));
    assert_eq!(again_value["project"]["created"], false);
    assert_eq!(project_dir_count(&data), 1);
    assert_eq!(manifest_bytes(&data, id), bytes, "unchanged doc workspace keeps project.json bytes");
}

#[tokio::test]
async fn inspect_empty_project_matches_application_and_is_byte_stable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("empty");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let canon_workspace = workspace.canonicalize().expect("canonical workspace");

    let opened = assert_success(&run_project("open", &workspace, Some(&data)));
    let id = Uuid::parse_str(opened["project"]["id"].as_str().expect("id")).expect("uuid");
    let (view, compact, bytes_before, revisions) = read_reference(&data, id).await;
    assert_eq!(revisions, 0);
    assert_eq!(view["project_name"], "empty");
    assert_eq!(view["frame_rate"], Value::Null);
    assert_eq!(view["current_revision"], Value::Null);
    assert_eq!(view["current_revision_paths"], Value::Null);
    assert_eq!(view["user_workspace_dir"], json!(canon_workspace));

    // Default inspect -> JSON project_view from application::inspect.
    let first = run_inspect(&workspace, &data, &[]);
    let value = assert_success(&first);
    assert_eq!(value["command"], "inspect");
    assert_eq!(value["project"]["id"], json!(id));
    assert_eq!(value["project"]["name"], "empty");
    assert_eq!(value["project"]["workspace_dir"], json!(canon_workspace));
    assert_eq!(value["project"]["version_count"], 0);
    assert_eq!(value["project"]["current_revision"], Value::Null);
    assert!(value["project"].get("created").is_none());
    assert_eq!(value["summary"], "0 个素材 · 0 个片段");
    assert_eq!(value["content"], view, "default content must be project_view JSON");
    assert_eq!(value["content"]["assets"], json!([]));
    assert_eq!(value["content"]["sounds"], json!([]));
    assert_eq!(value["content"]["background_images"], json!([]));
    assert_keys_in_order(
        first.stdout.trim_end(),
        &[
            "\"ok\":true",
            "\"command\":\"inspect\"",
            "\"project\":{",
            "\"id\":",
            "\"name\":",
            "\"workspace_dir\":",
            "\"version_count\":",
            "\"current_revision\":",
            "\"data_dir\":",
            "\"summary\":",
            "\"content\":",
        ],
    );

    // Repeated default inspect is byte-stable and does not modify project.json.
    let second = run_inspect(&workspace, &data, &[]);
    assert_success(&second);
    assert_eq!(first.stdout, second.stdout, "identical inspect invocations must match byte-for-byte");
    assert_eq!(manifest_bytes(&data, id), bytes_before);
    assert_eq!(project_dir_count(&data), 1);

    // --compact -> compact_project_digest text string.
    let compact_run = run_inspect(&workspace, &data, &["--compact"]);
    let compact_value = assert_success(&compact_run);
    assert_eq!(compact_value["content"], json!(compact));
    let compact_text = compact_value["content"].as_str().expect("compact content is string");
    assert!(compact_text.contains("Assets: (none)"));
    assert!(compact_text.contains("Timeline: empty (expected_revision: null)"));
    assert!(compact_text.contains(&format!("Project \"empty\" | rate: unset")));
    let compact_repeat = run_inspect(&workspace, &data, &["--compact", "--compact"]);
    let compact_repeat_value = assert_success(&compact_repeat);
    assert_eq!(compact_repeat_value["content"], compact_value["content"]);

    // --detail json forces JSON content, including with --compact (application semantics).
    let detail_run = run_inspect(&workspace, &data, &["--detail", "json"]);
    let detail_value = assert_success(&detail_run);
    assert_eq!(detail_value["content"], view);
    let both_run = run_inspect(&workspace, &data, &["--compact", "--detail", "json"]);
    let both_value = assert_success(&both_run);
    assert_eq!(both_value["content"], view);

    // --detail only accepts json; other values are stable argument errors.
    let bad_detail = run_inspect(&workspace, &data, &["--detail", "compact"]);
    let bad_detail_value = assert_error(&bad_detail, "invalid_arguments", 2);
    assert_eq!(bad_detail_value["error"]["message"], "--detail 仅支持 json");
    let bad_detail_again = run_inspect(&workspace, &data, &["--detail", "compact"]);
    assert_eq!(bad_detail.stderr, bad_detail_again.stderr);

    // --project matching and mismatch.
    let id_str = id.to_string();
    let matched = run_inspect(&workspace, &data, &["--project", &id_str]);
    assert_eq!(assert_success(&matched)["project"]["id"], json!(id));
    let other = Uuid::new_v4();
    let other_str = other.to_string();
    let mismatch = run_inspect(&workspace, &data, &["--project", &other_str]);
    let mismatch_value = assert_error(&mismatch, "project_mismatch", 3);
    let message = mismatch_value["error"]["message"].as_str().expect("message");
    assert!(!message.contains(&id_str), "mismatch must not leak located project id");
    assert!(!message.contains(&other_str), "mismatch must not echo other project id");
    let mismatch_again = run_inspect(&workspace, &data, &["--project", &other_str]);
    assert_error(&mismatch_again, "project_mismatch", 3);
    assert_eq!(mismatch.stderr, mismatch_again.stderr);

    let malformed = run_inspect(&workspace, &data, &["--project", "not-a-uuid"]);
    assert_error(&malformed, "invalid_arguments", 2);

    // None of the inspect invocations changed the manifest or created a revision.
    assert_eq!(manifest_bytes(&data, id), bytes_before);
    let (_, _, bytes_after, revisions_after) = read_reference(&data, id).await;
    assert_eq!(revisions_after, 0);
    assert_eq!(bytes_after, bytes_before);
}

#[tokio::test]
async fn existing_project_with_revision_reports_location_and_inspect_summary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("existing-ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let canon_workspace = workspace.canonicalize().expect("canonical workspace");

    let (project_id, revision_id) = seed_revision_project(&data, &workspace, "已有项目").await;
    let bytes_before = manifest_bytes(&data, project_id);

    let located = run_project("locate", &workspace, Some(&data));
    let located_value = assert_success(&located);
    assert_eq!(located_value["command"], "project.locate");
    assert_eq!(located_value["project"]["id"], json!(project_id));
    assert_eq!(located_value["project"]["name"], "已有项目");
    assert_eq!(located_value["project"]["workspace_dir"], json!(canon_workspace));
    assert_eq!(located_value["project"]["version_count"], 1);
    assert_eq!(
        located_value["project"]["current_revision"],
        json!({"id": revision_id, "number": 1})
    );
    assert_eq!(manifest_bytes(&data, project_id), bytes_before, "locate must not rewrite project.json");

    let opened = run_project("open", &workspace, Some(&data));
    let opened_value = assert_success(&opened);
    assert_eq!(opened_value["command"], "project.open");
    assert_eq!(opened_value["project"]["id"], json!(project_id));
    assert_eq!(opened_value["project"]["created"], false);
    assert_eq!(opened_value["project"]["version_count"], 1);
    assert_eq!(
        opened_value["project"]["current_revision"],
        json!({"id": revision_id, "number": 1})
    );
    assert_eq!(project_dir_count(&data), 1);
    assert_eq!(manifest_bytes(&data, project_id), bytes_before, "re-open of empty-bound workspace must not rewrite project.json");

    let (view, compact, _, revisions) = read_reference(&data, project_id).await;
    assert_eq!(revisions, 1);
    assert_eq!(view["current_revision"]["id"], json!(revision_id));
    assert_eq!(view["current_revision"]["number"], 1);
    assert_eq!(view["frame_rate"], json!({"num": 25, "den": 1}));
    assert_eq!(view["assets"][0]["alias"], "a1");

    let inspected = run_inspect(&workspace, &data, &[]);
    let inspected_value = assert_success(&inspected);
    assert_eq!(inspected_value["summary"], "1 个素材 · 1 个片段");
    assert_eq!(inspected_value["project"]["version_count"], 1);
    assert_eq!(
        inspected_value["project"]["current_revision"],
        json!({"id": revision_id, "number": 1})
    );
    assert_eq!(inspected_value["content"], view);

    let compact_run = run_inspect(&workspace, &data, &["--compact"]);
    let compact_value = assert_success(&compact_run);
    assert_eq!(compact_value["content"], json!(compact));
    let text = compact_value["content"].as_str().expect("compact string");
    assert!(text.contains("Current Timeline: v1 (100f / 4.00s, 1920x1080, 1 visual tracks, 0 captions, 0 audio cues)"));
    assert!(text.contains("c1 [track 1]: a1[0..100] -> tl 0..100"));
    assert!(text.contains(&format!("Workspace folder: {}", canon_workspace.display())));

    // Inspect never writes or creates a new version.
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);
    let (_, _, bytes_after, revisions_after) = read_reference(&data, project_id).await;
    assert_eq!(revisions_after, 1);
    assert_eq!(bytes_after, bytes_before);
}

fn assert_unauthorized(folder: &Path, data: &Path) {
    for sub in ["locate", "open"] {
        let run = run_project(sub, folder, Some(data));
        assert_error(&run, "unauthorized_directory", 2);
        let repeat = run_project(sub, folder, Some(data));
        assert_error(&repeat, "unauthorized_directory", 2);
        assert_eq!(run.stderr, repeat.stderr, "unauthorized message must be stable for {sub}");
    }
    let inspect = run_inspect(folder, data, &[]);
    assert_error(&inspect, "unauthorized_directory", 2);
}

#[tokio::test]
async fn unauthorized_directories_are_rejected_with_stable_errors_and_no_side_effects() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let data_sub = data.join("sub");
    fs::create_dir_all(&data_sub).expect("data subdir");
    let ordinary_file = temp.path().join("notes.txt");
    fs::write(&ordinary_file, "not a directory").expect("write file");
    let missing = temp.path().join("missing-dir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");

    assert_unauthorized(&data, &data);
    assert_unauthorized(&data_sub, &data);
    assert_unauthorized(&missing, &data);
    assert_unauthorized(&ordinary_file, &data);
    #[cfg(unix)]
    assert_unauthorized(Path::new("/"), &data);

    // Relative path resolving inside the data directory (cwd = temp root).
    for sub in ["locate", "open"] {
        let mut command = clean_command();
        command
            .current_dir(temp.path())
            .args(["project", sub, "data/sub", "--data", "data"]);
        assert_error(&run_cmd(command), "unauthorized_directory", 2);
    }

    // Symlink whose canonical target lies inside the data directory.
    #[cfg(unix)]
    {
        let link = temp.path().join("link-into-data");
        std::os::unix::fs::symlink(&data_sub, &link).expect("symlink into data");
        assert_unauthorized(&link, &data);
    }

    // None of these rejected calls should have created a project tree.
    assert!(!data.join("projects").exists(), "rejected directories must be checked before opening Store");

    // Valid data subdir case proves the same data dir is otherwise usable.
    let opened = run_project("open", &workspace, Some(&data));
    let opened_value = assert_success(&opened);
    assert_eq!(opened_value["project"]["created"], true);
    assert_eq!(project_dir_count(&data), 1);
}

#[tokio::test]
async fn invalid_arguments_are_structured_stable_and_never_use_cwd_or_home() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let ws = workspace.to_str().expect("utf8 workspace");
    let data_str = data.to_str().expect("utf8 data");

    let cases: Vec<Vec<&str>> = vec![
        vec!["project"],
        vec!["project", "bogus", ws],
        vec!["project", "--help", ws],
        vec!["project", "open"],
        vec!["project", "locate"],
        vec!["project", "open", "   "],
        vec!["project", "locate", ""],
        vec!["project", "open", ws, "extra"],
        vec!["project", "open", ws, "--data"],
        vec!["project", "open", ws, "--data", ""],
        vec!["project", "open", ws, "--data", "   "],
        vec!["project", "open", ws, "--data", "--compact"],
        vec!["project", "open", ws, "--bogus"],
        vec!["project", "open", ws, "--data", data_str, "--data", data_str],
        vec!["inspect"],
        vec!["inspect", ""],
        vec!["inspect", "  "],
        vec!["inspect", ws, "extra"],
        vec!["inspect", ws, "--unknown"],
        vec!["inspect", ws, "--detail"],
        vec!["inspect", ws, "--detail", "text"],
        vec!["inspect", ws, "--detail", "json", "--detail", "json"],
        vec!["inspect", ws, "--project"],
        vec!["inspect", ws, "--project", "not-a-uuid"],
        vec!["inspect", ws, "--project", "--compact"],
        vec!["inspect", ws, "--data"],
        vec!["inspect", ws, "--data", data_str, "--data", data_str],
    ];

    for args in &cases {
        let first = run_args(args);
        let value = assert_error(&first, "invalid_arguments", 2);
        assert!(value["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
        let second = run_args(args);
        assert_error(&second, "invalid_arguments", 2);
        assert_eq!(first.stderr, second.stderr, "same argument error must be byte-stable for {args:?}");
    }
    assert!(!data.exists(), "argument errors must not touch the data directory");
}

#[tokio::test]
async fn forged_session_environment_is_ignored_and_no_http_connection_is_made() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let decoy_data = temp.path().join("decoy-env-data");
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback listener");
    let url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let forged_project = Uuid::new_v4().to_string();

    let with_forged_env = |mut command: Command| {
        command
            .env("CUTLINE_URL", &url)
            .env("CUTLINE_INTERNAL_TOKEN", "forged-internal-token")
            .env("CUTLINE_PROJECT_ID", &forged_project)
            .env("CUTLINE_DATA", &decoy_data);
        command
    };

    // Locate before open: still project_not_found (no HTTP/token use).
    let mut command = with_forged_env(clean_command());
    command.args(["project", "locate"]).arg(&workspace).arg("--data").arg(&data);
    assert_error(&run_cmd(command), "project_not_found", 3);

    let mut command = with_forged_env(clean_command());
    command.args(["project", "open"]).arg(&workspace).arg("--data").arg(&data);
    let opened = assert_success(&run_cmd(command));
    let id = opened["project"]["id"].as_str().expect("id").to_owned();
    assert_eq!(opened["project"]["created"], true);
    assert_eq!(opened["data_dir"], json!(data.canonicalize().expect("canonical data")));
    assert_ne!(id, forged_project);

    let mut command = with_forged_env(clean_command());
    command.args(["project", "locate"]).arg(&workspace).arg("--data").arg(&data);
    let located = assert_success(&run_cmd(command));
    assert_eq!(located["project"]["id"], id);

    let mut command = with_forged_env(clean_command());
    command.args(["inspect"]).arg(&workspace).arg("--data").arg(&data);
    let inspected = assert_success(&run_cmd(command));
    assert_eq!(inspected["project"]["id"], id);
    assert_eq!(inspected["summary"], "0 个素材 · 0 个片段");

    let mut command = with_forged_env(clean_command());
    command.args(["inspect"]).arg(&workspace).arg("--data").arg(&data).arg("--compact");
    let compact = assert_success(&run_cmd(command));
    assert_eq!(compact["project"]["id"], id);
    assert!(compact["content"].is_string());

    // No connection was ever queued on the fake CUTLINE_URL listener, and
    // CUTLINE_DATA was ignored because --data took precedence.
    listener.set_nonblocking(true).expect("nonblocking listener");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok((_stream, addr)) => panic!("new CLI commands must not open HTTP connections, got connection from {addr}"),
        Err(error) => panic!("unexpected accept error: {error}"),
    }
    assert!(!decoy_data.exists(), "CUTLINE_DATA must be ignored when --data is provided");
}

#[tokio::test]
async fn data_directory_resolution_prefers_flag_then_env_then_cwd_data() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ws_a = temp.path().join("ws-a");
    let ws_b = temp.path().join("ws-b");
    let ws_c = temp.path().join("ws-c");
    for ws in [&ws_a, &ws_b, &ws_c] {
        fs::create_dir_all(ws).expect("workspace dir");
    }
    let chosen = temp.path().join("chosen-data");
    let env_data = temp.path().join("env-data");
    let ignored = temp.path().join("ignored-data");
    let cwd_dir = temp.path().join("cwd");
    fs::create_dir_all(&cwd_dir).expect("cwd dir");

    // 1) --data wins over CUTLINE_DATA and over cwd/data.
    let mut command = clean_command();
    command
        .current_dir(&cwd_dir)
        .env("CUTLINE_DATA", &ignored)
        .args(["project", "open"])
        .arg(&ws_a)
        .arg("--data")
        .arg(&chosen);
    let chosen_value = assert_success(&run_cmd(command));
    assert_eq!(chosen_value["data_dir"], json!(chosen.canonicalize().expect("canon chosen")));
    assert!(!ignored.exists());
    assert!(!cwd_dir.join("data").exists());

    // 2) CUTLINE_DATA is used when --data is absent.
    let mut command = clean_command();
    command
        .current_dir(&cwd_dir)
        .env("CUTLINE_DATA", &env_data)
        .args(["project", "open"])
        .arg(&ws_b);
    let env_value = assert_success(&run_cmd(command));
    assert_eq!(env_value["data_dir"], json!(env_data.canonicalize().expect("canon env")));
    assert_eq!(env_value["project"]["created"], true);
    let env_id = env_value["project"]["id"].clone();
    assert!(!cwd_dir.join("data").exists());

    let mut command = clean_command();
    command
        .current_dir(&cwd_dir)
        .env("CUTLINE_DATA", &env_data)
        .args(["project", "locate"])
        .arg(&ws_b);
    let env_located = assert_success(&run_cmd(command));
    assert_eq!(env_located["project"]["id"], env_id);
    assert_eq!(env_located["project"]["created"], Value::Null);

    // 3) Neither --data nor non-empty CUTLINE_DATA -> ./data under cwd.
    let mut command = clean_command();
    command
        .current_dir(&cwd_dir)
        .args(["project", "open"])
        .arg(&ws_c);
    let default_value = assert_success(&run_cmd(command));
    let default_data = cwd_dir.join("data").canonicalize().expect("canon default data");
    assert_eq!(default_value["data_dir"], json!(default_data));
    let default_id = default_value["project"]["id"].clone();

    let mut command = clean_command();
    command
        .current_dir(&cwd_dir)
        .env("CUTLINE_DATA", "")
        .args(["project", "locate"])
        .arg(&ws_c);
    let default_located = assert_success(&run_cmd(command));
    assert_eq!(default_located["project"]["id"], default_id);
    assert_eq!(default_located["data_dir"], json!(default_data));
}

#[tokio::test]
async fn locked_store_maps_to_store_locked_and_releases_after_process_exit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let store = Store::open(&data).expect("hold Store lock");

    let locate = run_project("locate", &workspace, Some(&data));
    let value = assert_error(&locate, "store_locked", 1);
    assert_eq!(value["error"]["message"], "Cutline 数据目录正被另一个进程使用");
    let locate_again = run_project("locate", &workspace, Some(&data));
    assert_error(&locate_again, "store_locked", 1);
    assert_eq!(locate.stderr, locate_again.stderr);

    let open = run_project("open", &workspace, Some(&data));
    assert_error(&open, "store_locked", 1);
    let inspect = run_inspect(&workspace, &data, &[]);
    assert_error(&inspect, "store_locked", 1);
    assert!(store.list().await.is_empty(), "failed open must not create a project");
    assert_eq!(project_dir_count(&data), 0);

    drop(store);
    let opened = assert_success(&run_project("open", &workspace, Some(&data)));
    assert_eq!(opened["project"]["created"], true);
    let id = opened["project"]["id"].clone();
    let located = assert_success(&run_project("locate", &workspace, Some(&data)));
    assert_eq!(located["project"]["id"], id);
}

#[tokio::test]
async fn invalid_data_directory_path_maps_to_store_open() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data_file = temp.path().join("data-is-a-file");
    fs::write(&data_file, "not a directory").expect("write data file");

    let locate = run_project("locate", &workspace, Some(&data_file));
    let locate_value = assert_error(&locate, "store_open", 1);
    assert_eq!(locate_value["error"]["message"], "无法打开 Cutline 数据目录");
    let locate_again = run_project("locate", &workspace, Some(&data_file));
    assert_error(&locate_again, "store_open", 1);
    assert_eq!(locate.stderr, locate_again.stderr);

    let open = run_project("open", &workspace, Some(&data_file));
    assert_error(&open, "store_open", 1);
    let open_again = run_project("open", &workspace, Some(&data_file));
    assert_error(&open_again, "store_open", 1);
    assert_eq!(open.stderr, open_again.stderr);

    let inspect = run_inspect(&workspace, &data_file, &[]);
    assert_error(&inspect, "store_open", 1);
    let inspect_again = run_inspect(&workspace, &data_file, &[]);
    assert_error(&inspect_again, "store_open", 1);
    assert_eq!(inspect.stderr, inspect_again.stderr);

    assert_eq!(fs::read_to_string(&data_file).expect("data file intact"), "not a directory");
}

#[tokio::test]
async fn corrupt_or_mismatched_sibling_projects_never_pollute_cli_output() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("valid-ws");
    let unbound = temp.path().join("unbound-ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    fs::create_dir_all(&unbound).expect("unbound dir");
    let data = temp.path().join("data");

    let opened = assert_success(&run_project("open", &workspace, Some(&data)));
    let id = Uuid::parse_str(opened["project"]["id"].as_str().expect("id")).expect("uuid");
    let valid_manifest = manifest_bytes(&data, id);
    let projects_root = data.join("projects");

    // Sibling 1: corrupt project.json.
    let corrupt_dir = projects_root.join(Uuid::new_v4().to_string());
    fs::create_dir_all(&corrupt_dir).expect("corrupt dir");
    fs::write(corrupt_dir.join("project.json"), b"{not valid json").expect("write corrupt manifest");

    // Sibling 2: valid project payload whose internal id differs from its directory name.
    let mismatch_dir = projects_root.join(Uuid::new_v4().to_string());
    fs::create_dir_all(&mismatch_dir).expect("mismatch dir");
    fs::write(mismatch_dir.join("project.json"), &valid_manifest).expect("write mismatch manifest");

    // Sibling 3 (Unix): unreadable project.json (if running as root it becomes another id mismatch).
    let mut expected_siblings = 2usize;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let unreadable_dir = projects_root.join(Uuid::new_v4().to_string());
        fs::create_dir_all(&unreadable_dir).expect("unreadable dir");
        let manifest = unreadable_dir.join("project.json");
        fs::write(&manifest, &valid_manifest).expect("write unreadable manifest");
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        expected_siblings += 1;
    }
    let expected_projects = expected_siblings + 1;

    // Success paths: stderr stays empty and stdout stays one JSON line despite warning-worthy siblings.
    let located = assert_success(&run_project("locate", &workspace, Some(&data)));
    assert_eq!(located["project"]["id"], json!(id));
    let reopened = assert_success(&run_project("open", &workspace, Some(&data)));
    assert_eq!(reopened["project"]["id"], json!(id));
    assert_eq!(reopened["project"]["created"], false);
    let inspected = assert_success(&run_inspect(&workspace, &data, &[]));
    assert_eq!(inspected["project"]["id"], json!(id));
    assert_eq!(inspected["summary"], "0 个素材 · 0 个片段");
    assert_eq!(project_dir_count(&data), expected_projects);
    assert_eq!(manifest_bytes(&data, id), valid_manifest);

    // Failure path with corrupt siblings: stderr is exactly one JSON object, no warning prefix.
    let failed = run_project("locate", &unbound, Some(&data));
    let failed_value = assert_error(&failed, "project_not_found", 3);
    assert_eq!(failed_value["ok"], false);
    assert!(!failed.stderr.contains("Cutline:"), "warnings must not leak into stderr: {:?}", failed.stderr);
    let failed_inspect = run_inspect(&unbound, &data, &[]);
    assert_error(&failed_inspect, "project_not_found", 3);
    assert!(!failed_inspect.stderr.contains("Cutline:"));

    // Opening the previously unbound directory still works with corrupt siblings present.
    let created = assert_success(&run_project("open", &unbound, Some(&data)));
    assert_eq!(created["project"]["created"], true);
    assert_ne!(created["project"]["id"], json!(id));
    let located_again = assert_success(&run_project("locate", &workspace, Some(&data)));
    assert_eq!(located_again["project"]["id"], json!(id));
}

#[cfg(unix)]
#[tokio::test]
async fn leading_and_trailing_spaces_in_folder_and_data_paths_are_preserved() {
    let temp = tempfile::tempdir().expect("tempdir");
    let plain_ws = temp.path().join("padded");
    let spaced_ws = temp.path().join("padded ");
    fs::create_dir_all(&plain_ws).expect("plain workspace dir");
    fs::create_dir_all(&spaced_ws).expect("spaced workspace dir");
    let ghost_plain = temp.path().join("ghost");
    fs::create_dir_all(&ghost_plain).expect("ghost plain dir");
    let spaced_data = temp.path().join("data ");
    let plain_data = temp.path().join("data");

    let canon_plain_ws = plain_ws.canonicalize().expect("canon plain ws");
    let canon_spaced_ws = spaced_ws.canonicalize().expect("canon spaced ws");
    assert_ne!(canon_plain_ws, canon_spaced_ws);

    // Relative arguments with trailing spaces: must resolve to the spaced siblings, not trimmed names.
    let mut command = clean_command();
    command
        .current_dir(temp.path())
        .args(["project", "open", "padded ", "--data", "data "]);
    let opened = assert_success(&run_cmd(command));
    let id = Uuid::parse_str(opened["project"]["id"].as_str().expect("id")).expect("uuid");
    assert_eq!(opened["project"]["workspace_dir"], json!(canon_spaced_ws));
    assert_ne!(opened["project"]["workspace_dir"], json!(canon_plain_ws));
    assert_eq!(opened["project"]["name"], "padded ");
    assert_eq!(opened["project"]["created"], true);
    let canon_spaced_data = spaced_data.canonicalize().expect("canon spaced data");
    assert_eq!(opened["data_dir"], json!(canon_spaced_data));
    assert!(spaced_data.is_dir());
    assert!(!plain_data.exists(), "trailing-space --data must not fall back to sibling without space");
    assert_eq!(project_dir_count(&spaced_data), 1);

    // Absolute Path arguments preserve their trailing space too.
    let located = assert_success(&run_project("locate", &spaced_ws, Some(&spaced_data)));
    assert_eq!(located["project"]["id"], json!(id));
    assert_eq!(located["project"]["workspace_dir"], json!(canon_spaced_ws));
    assert_eq!(located["data_dir"], json!(canon_spaced_data));

    // The sibling without the trailing space is still unbound in the spaced data dir.
    assert_error(&run_project("locate", &plain_ws, Some(&spaced_data)), "project_not_found", 3);

    // Nonexistent "ghost " must not be trimmed to the existing "ghost" sibling.
    assert_unauthorized(&temp.path().join("ghost "), &spaced_data);

    // A plain data path (no space) is distinct and stays nonexistent for read-only locate.
    assert_error(&run_project("locate", &spaced_ws, Some(&plain_data)), "project_not_found", 3);
    assert!(!plain_data.exists());

    let inspected = assert_success(&run_inspect(&spaced_ws, &spaced_data, &[]));
    assert_eq!(inspected["project"]["id"], json!(id));
    assert_eq!(inspected["project"]["workspace_dir"], json!(canon_spaced_ws));
    assert_eq!(inspected["data_dir"], json!(canon_spaced_data));
    assert_eq!(inspected["content"]["project_name"], "padded ");
    assert_eq!(project_dir_count(&spaced_data), 1);
    assert_eq!(project_dir_count(&plain_data), 0);
}

#[tokio::test]
async fn whitespace_only_cutline_data_is_rejected_without_creating_blank_dirs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let cwd = temp.path().join("cwd");
    fs::create_dir_all(&cwd).expect("cwd dir");
    let ws = workspace.to_str().expect("utf8 workspace");

    for blank in ["   ", "\t\n"] {
        for args in [
            vec!["project", "open", ws],
            vec!["project", "locate", ws],
            vec!["inspect", ws],
        ] {
            let mut command = clean_command();
            command.current_dir(&cwd).env("CUTLINE_DATA", blank).args(&args);
            let run = run_cmd(command);
            let value = assert_error(&run, "invalid_arguments", 2);
            assert_eq!(value["error"]["message"], "CUTLINE_DATA 不能只包含空白字符");
            let entries: Vec<_> = fs::read_dir(&cwd)
                .expect("read cwd")
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name())
                .collect();
            assert!(entries.is_empty(), "whitespace CUTLINE_DATA must not create any directory: {entries:?}");
        }
    }
    // Win32 trims trailing spaces, so probing a blank child path can report
    // the parent itself. Check actual directory entries on all platforms.
    for entry in fs::read_dir(temp.path()).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_string_lossy().trim().is_empty(), "{name:?}");
    }

    // --data still takes precedence over an invalid whitespace CUTLINE_DATA.
    let chosen = temp.path().join("chosen-data");
    let mut command = clean_command();
    command
        .current_dir(&cwd)
        .env("CUTLINE_DATA", "   ")
        .args(["project", "open", ws, "--data"])
        .arg(&chosen);
    let opened = assert_success(&run_cmd(command));
    assert_eq!(opened["project"]["created"], true);
    assert_eq!(opened["data_dir"], json!(chosen.canonicalize().expect("canon chosen")));
    assert!(fs::read_dir(&cwd).expect("read cwd").next().is_none(), "cwd must stay empty");
}

#[tokio::test]
async fn legacy_help_and_pi_shell_helper_keep_existing_behavior() {
    let help = run_args(&["--help"]);
    assert_eq!(help.code, Some(0), "stderr: {}", help.stderr);
    assert!(help.stderr.is_empty());
    assert!(help.stdout.contains("cutline [workspace_folder] [--open] [--desktop]"));
    assert!(help.stdout.contains("cutline tool <tool_name> ['<json_args>']"));
    assert!(help.stdout.contains("cutline project open <folder> [--data <dir>]"));
    assert!(help.stdout.contains("cutline inspect <folder> [--data <dir>]"));

    // No session env: old helper still reports the missing CUTLINE_URL error.
    let tool = run_args(&["tool", "inspect_project"]);
    assert_ne!(tool.code, Some(0));
    assert!(tool.stdout.is_empty());
    assert!(tool.stderr.contains("缺少 CUTLINE_URL"), "stderr: {}", tool.stderr);

    let import = run_args(&["import", "video", "/tmp/does-not-exist.mp4"]);
    assert_ne!(import.code, Some(0));
    assert!(import.stdout.is_empty());
    assert!(import.stderr.contains("缺少 CUTLINE_URL"), "stderr: {}", import.stderr);

    // The old helper still reads CUTLINE_PROJECT_ID and CUTLINE_INTERNAL_TOKEN in order.
    let mut command = clean_command();
    command
        .env("CUTLINE_URL", "http://127.0.0.1:1")
        .args(["tool", "inspect_project"]);
    let missing_project = run_cmd(command);
    assert_ne!(missing_project.code, Some(0));
    assert!(missing_project.stderr.contains("缺少 CUTLINE_PROJECT_ID"), "stderr: {}", missing_project.stderr);

    let mut command = clean_command();
    command
        .env("CUTLINE_URL", "http://127.0.0.1:1")
        .env("CUTLINE_PROJECT_ID", Uuid::new_v4().to_string())
        .args(["tool", "inspect_project"]);
    let missing_token = run_cmd(command);
    assert_ne!(missing_token.code, Some(0));
    assert!(missing_token.stderr.contains("缺少 CUTLINE_INTERNAL_TOKEN"), "stderr: {}", missing_token.stderr);
}
