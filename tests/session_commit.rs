//! T07-A：与传输无关的提交去重测试（同一父版本只允许一次成功、同号同内容重试、同号异内容拒绝、重启后去重）。

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use cutline::{
    project::{Revision, Status, ToolStep, Turn, TurnUsage},
    session::{COMMIT_LEDGER_FILE, CommitError, CommitRequest, commit_revision},
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[allow(dead_code)]
struct Fixture {
    _temp: tempfile::TempDir,
    data_dir: PathBuf,
    store: Store,
    workspace: Arc<Workspace>,
    project_id: Uuid,
}

async fn open_fixture(name: &str) -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store.create(name.into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    Fixture {
        _temp: temp,
        data_dir,
        store,
        workspace,
        project_id: created.id,
    }
}

fn revision(number: usize, parent: Option<Uuid>) -> Revision {
    Revision {
        id: Uuid::new_v4(),
        number,
        parent,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 25,
        focus_frame: 0,
        mix: Default::default(),
        overlays: vec![],
        captions: vec![],
    }
}

fn assert_code(result: Result<impl std::fmt::Debug, CommitError>, code: &str) {
    let error = result.expect_err("expected commit failure");
    assert_eq!(error.code(), code, "unexpected error: {error:?}");
}

#[tokio::test]
async fn same_parent_allows_only_one_commit_and_stale_requests_fail() {
    let fixture = open_fixture("提交父版本冲突").await;
    let first_revision = revision(1, None);
    let first_id = first_revision.id;
    let first = commit_revision(
        &fixture.workspace,
        CommitRequest::new("req-1", None, json!({"edit": "first", "value": 1})),
        |project| {
            assert_eq!(project.current, None);
            Ok(first_revision.clone())
        },
    )
    .await
    .expect("first request commits");
    assert_eq!(first.revision_id, first_id);
    assert_eq!(first.revision_number, 1);
    assert!(!first.replayed);

    let project = fixture.workspace.snapshot().await;
    assert_eq!(project.current, Some(first_id));
    assert_eq!(project.revisions.len(), 1);

    // Second request used the same (now stale) parent and a different request_id.
    let build_called = Arc::new(AtomicBool::new(false));
    let flag = build_called.clone();
    let second = commit_revision(
        &fixture.workspace,
        CommitRequest::new("req-2", None, json!({"edit": "second", "value": 2})),
        move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(revision(2, None))
        },
    )
    .await;
    match second.expect_err("stale parent must fail") {
        CommitError::ParentConflict { expected, current } => {
            assert_eq!(expected, None);
            assert_eq!(current, Some(first_id));
        }
        other => panic!("expected parent conflict, got {other:?}"),
    }
    assert!(!build_called.load(Ordering::SeqCst), "planner must not run for stale parent");

    // A retry-style request with the correct new parent succeeds as v2.
    let second_revision = revision(2, Some(first_id));
    let second_id = second_revision.id;
    let second = commit_revision(
        &fixture.workspace,
        CommitRequest::new("req-3", Some(first_id), json!({"edit": "second", "value": 2})),
        |project| {
            assert_eq!(project.current, Some(first_id));
            Ok(second_revision.clone())
        },
    )
    .await
    .expect("request against current parent commits");
    assert_eq!(second.revision_id, second_id);
    assert_eq!(second.revision_number, 2);
    assert!(!second.replayed);
    let project = fixture.workspace.snapshot().await;
    assert_eq!(project.current, Some(second_id));
    assert_eq!(project.revisions.len(), 2);
}

#[tokio::test]
async fn idempotent_retry_returns_stored_result_and_rejects_different_content() {
    let fixture = open_fixture("提交幂等重试").await;
    let first_revision = revision(1, None);
    let first_id = first_revision.id;
    let outcome = commit_revision(
        &fixture.workspace,
        CommitRequest::new("edit-42", None, json!({"b": [2, 3], "a": {"y": 1, "x": 0}})),
        |_| Ok(first_revision),
    )
    .await
    .expect("first commit");
    assert!(!outcome.replayed);

    // Same request_id + semantically identical content (different object key order);
    // the planner closure must not run and no new revision is created.
    let planner_called = Arc::new(AtomicBool::new(false));
    let flag = planner_called.clone();
    let replay = commit_revision(
        &fixture.workspace,
        CommitRequest::new("edit-42", None, json!({"a": {"x": 0, "y": 1}, "b": [2, 3]})),
        move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(revision(99, None))
        },
    )
    .await
    .expect("identical retry replays");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, first_id);
    assert_eq!(replay.revision_number, 1);
    assert!(!planner_called.load(Ordering::SeqCst), "planner must not run on replay");
    let project = fixture.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 1);
    assert_eq!(project.current, Some(first_id));

    // Same request_id + different content must be rejected.
    assert_code(
        commit_revision(
            &fixture.workspace,
            CommitRequest::new("edit-42", None, json!({"a": {"x": 0, "y": 1}, "b": [2, 4]})),
            |_| Ok(revision(2, None)),
        )
        .await,
        "request_conflict",
    );
    // Same content but different expected_parent is also a different request.
    assert_code(
        commit_revision(
            &fixture.workspace,
            CommitRequest::new("edit-42", Some(Uuid::new_v4()), json!({"b": [2, 3], "a": {"y": 1, "x": 0}})),
            |_| Ok(revision(2, Some(first_id))),
        )
        .await,
        "request_conflict",
    );
    let project = fixture.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 1);
    assert_eq!(project.current, Some(first_id));
}

#[tokio::test]
async fn deduplication_survives_reopening_workspace_and_store() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store.create("重启去重".into()).await.expect("create project");
    let project_id = created.id;
    let workspace = store.get(project_id).await.expect("workspace");
    let first_revision = revision(1, None);
    let first_id = first_revision.id;
    let outcome = commit_revision(
        &workspace,
        CommitRequest::new("persisted-req", None, json!({"instruction": "clip a", "n": 7})),
        |_| Ok(first_revision),
    )
    .await
    .expect("initial commit");
    assert_eq!(outcome.revision_id, first_id);

    // Drop store and workspace to simulate process exit, then reopen the same data directory.
    drop(workspace);
    drop(store);
    let reopened = Store::open(&data_dir).expect("reopen store");
    let workspace = reopened.get(project_id).await.expect("reopened workspace");
    let project = workspace.snapshot().await;
    assert_eq!(project.current, Some(first_id));
    assert_eq!(project.revisions.len(), 1);

    let ledger_path = workspace.dir.join(COMMIT_LEDGER_FILE);
    assert!(ledger_path.is_file(), "commit ledger must be persisted");

    // Same request after restart returns original result without planning or duplicating.
    let planner_called = Arc::new(AtomicBool::new(false));
    let flag = planner_called.clone();
    let replay = commit_revision(
        &workspace,
        CommitRequest::new("persisted-req", None, json!({"n": 7, "instruction": "clip a"})),
        move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(revision(99, None))
        },
    )
    .await
    .expect("retry after reopen replays");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, first_id);
    assert_eq!(replay.revision_number, 1);
    assert!(!planner_called.load(Ordering::SeqCst));
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);

    // Different content with the same request_id is still rejected after restart.
    assert_code(
        commit_revision(
            &workspace,
            CommitRequest::new("persisted-req", None, json!({"instruction": "clip b", "n": 7})),
            |_| Ok(revision(2, None)),
        )
        .await,
        "request_conflict",
    );

    // A new request can commit on top of the restored revision.
    let next_revision = revision(2, Some(first_id));
    let next = commit_revision(
        &workspace,
        CommitRequest::new("next-req", Some(first_id), json!({"instruction": "clip b", "n": 8})),
        |project| {
            assert_eq!(project.current, Some(first_id));
            Ok(next_revision.clone())
        },
    )
    .await
    .expect("second commit after restart");
    assert_eq!(next.revision_number, 2);
    assert!(!next.replayed);
    assert_eq!(workspace.snapshot().await.revisions.len(), 2);
}

#[tokio::test]
async fn concurrent_same_parent_requests_and_writer_busy_never_double_commit() {
    let fixture = open_fixture("并发提交").await;
    let successes = Arc::new(AtomicUsize::new(0));
    let called = Arc::new(AtomicUsize::new(0));
    let build = |tag: &'static str| {
        let workspace = fixture.workspace.clone();
        let successes = successes.clone();
        let called = called.clone();
        async move {
            let result = commit_revision(
                &workspace,
                CommitRequest::new(format!("concurrent-{tag}"), None, json!({"edit": tag})),
                move |_| {
                    called.fetch_add(1, Ordering::SeqCst);
                    Ok(revision(1, None))
                },
            )
            .await;
            if result.is_ok() {
                successes.fetch_add(1, Ordering::SeqCst);
            }
            result
        }
    };
    let (first, second) = tokio::join!(build("a"), build("b"));
    assert_eq!(successes.load(Ordering::SeqCst), 1, "only one same-parent request may succeed");
    assert_eq!(called.load(Ordering::SeqCst), 1, "only the winning planner runs");
    let loser = if first.is_err() { first.unwrap_err() } else { second.unwrap_err() };
    assert!(
        matches!(loser, CommitError::ParentConflict { .. } | CommitError::WriterBusy),
        "unexpected losing error: {loser:?}"
    );
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);

    // Explicit writer lock rejection leaves no state or ledger record, and retry works.
    let guard = fixture.workspace.acquire().expect("writer guard");
    let busy_revision = revision(2, fixture.workspace.snapshot().await.current);
    assert_code(
        commit_revision(
            &fixture.workspace,
            CommitRequest::new("busy-req", fixture.workspace.snapshot().await.current, json!({"edit": "busy"})),
            |_| Ok(busy_revision),
        )
        .await,
        "writer_busy",
    );
    drop(guard);
    let parent = fixture.workspace.snapshot().await.current;
    let next = revision(2, parent);
    let outcome = commit_revision(
        &fixture.workspace,
        CommitRequest::new("busy-req", parent, json!({"edit": "busy"})),
        |_| Ok(next.clone()),
    )
    .await
    .expect("retry after writer released succeeds");
    assert_eq!(outcome.revision_id, next.id);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
}

#[tokio::test]
async fn crash_between_project_and_index_replays_from_durable_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store.create("崩溃恢复".into()).await.expect("create project");
    let project_id = created.id;
    let workspace = store.get(project_id).await.expect("workspace");
    let v1 = revision(1, None);
    let v1_id = v1.id;
    let first = commit_revision(
        &workspace,
        CommitRequest::new("crash-req", None, json!({"edit": 1})),
        |_| Ok(v1.clone()),
    )
    .await
    .expect("initial commit");
    assert_eq!(first.revision_id, v1_id);
    let index_path = workspace.dir.join(COMMIT_LEDGER_FILE);
    let journal_directory = workspace.dir.join("commit-journal");
    let journal_files: Vec<_> = std::fs::read_dir(&journal_directory)
        .expect("journal dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    assert_eq!(journal_files.len(), 1, "one durable journal record per request");
    let journal_bytes = std::fs::read(&journal_files[0]).expect("read journal");

    // Simulate a crash after project.json commit but before commits.json index write:
    // only the durable per-request journal remains on disk.
    std::fs::remove_file(&index_path).expect("remove index");
    drop(workspace);
    drop(store);
    let reopened = Store::open(&data_dir).expect("reopen store");
    let workspace = reopened.get(project_id).await.expect("reopen workspace");
    let called = Arc::new(AtomicBool::new(false));
    let flag = called.clone();
    let replay = commit_revision(
        &workspace,
        CommitRequest::new("crash-req", None, json!({"edit": 1})),
        move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(revision(2, Some(v1_id)))
        },
    )
    .await
    .expect("retry after crash window replays from journal");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, v1_id);
    assert_eq!(replay.revision_number, 1);
    assert!(!called.load(Ordering::SeqCst), "planner must not run when replaying");
    assert!(index_path.is_file(), "index is rebuilt from journal on replay");
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);

    // Simulate a crash while the journal still says pending even though project.json
    // already contains the revision; reconciliation must promote it to committed.
    let journal_text = String::from_utf8(journal_bytes).expect("journal utf8");
    assert!(journal_text.contains("\"committed\""));
    std::fs::write(&journal_files[0], journal_text.replace("\"committed\"", "\"pending\""))
        .expect("rewrite journal pending");
    std::fs::remove_file(&index_path).expect("remove rebuilt index");
    let replay_pending = commit_revision(
        &workspace,
        CommitRequest::new("crash-req", None, json!({"edit": 1})),
        |_| panic!("pending reconciliation must replay without planner"),
    )
    .await
    .expect("pending journal reconciles with committed project revision");
    assert!(replay_pending.replayed);
    assert_eq!(replay_pending.revision_id, v1_id);
    let repaired_journal = std::fs::read_to_string(&journal_files[0]).expect("read repaired journal");
    assert!(repaired_journal.contains("\"committed\""));
    assert!(index_path.is_file());
}

#[tokio::test]
async fn two_workspace_handles_after_store_drop_allow_only_one_commit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store1 = Store::open(&data_dir).expect("open first store");
    let created = store1.create("双句柄".into()).await.expect("create project");
    let project_id = created.id;
    let workspace1 = store1.get(project_id).await.expect("workspace 1");
    drop(store1);
    let store2 = Store::open(&data_dir).expect("open second store");
    let workspace2 = store2.get(project_id).await.expect("workspace 2");
    assert!(!Arc::ptr_eq(&workspace1, &workspace2));

    let rev_a = revision(1, None);
    let rev_b = revision(1, None);
    let id_a = rev_a.id;
    let id_b = rev_b.id;
    let request_a = CommitRequest::new("handle-a", None, json!({"a": 1}));
    let request_b = CommitRequest::new("handle-b", None, json!({"b": 2}));
    let (result_a, result_b) = tokio::join!(
        commit_revision(&workspace1, request_a, |_| Ok(rev_a)),
        commit_revision(&workspace2, request_b, |_| Ok(rev_b)),
    );
    let successes = usize::from(result_a.is_ok()) + usize::from(result_b.is_ok());
    assert_eq!(successes, 1, "only one workspace handle may commit the same parent");
    let winner_id = if result_a.is_ok() { id_a } else { id_b };
    let loser = if let Err(error) = result_a { error } else { result_b.unwrap_err() };
    assert_eq!(loser.code(), "parent_conflict", "unexpected loser error: {loser:?}");

    drop(workspace1);
    drop(workspace2);
    drop(store2);
    let reopened = Store::open(&data_dir).expect("reopen store");
    let workspace = reopened.get(project_id).await.expect("reopen workspace");
    let project = workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 1, "no committed revision may be lost");
    assert_eq!(project.current, Some(winner_id));
    let index: Value = serde_json::from_slice(
        &std::fs::read(workspace.dir.join(COMMIT_LEDGER_FILE)).expect("read index"),
    )
    .expect("parse index");
    assert_eq!(index["requests"].as_object().map(|map| map.len()), Some(1));
}

#[tokio::test]
async fn strict_ledger_and_journal_validation_rejects_damage_and_ghost_records() {
    let fixture = open_fixture("严格账本").await;
    let v1 = revision(1, None);
    let v1_id = v1.id;
    commit_revision(
        &fixture.workspace,
        CommitRequest::new("used", None, json!({"x": 1})),
        |_| Ok(v1.clone()),
    )
    .await
    .expect("seed commit");
    let index_path = fixture.workspace.dir.join(COMMIT_LEDGER_FILE);
    let valid_index = std::fs::read(&index_path).expect("valid index bytes");

    for bad in [
        b"{}".as_slice(),
        br#"{"schema_version":1}"#.as_slice(),
        br#"{"requests":{}}"#.as_slice(),
        br#"{"schema_version":1,"requests":{},"mystery":true}"#.as_slice(),
        br#"{"schema_version":1,"requests":{"ghost":{"parent":null,"content":"{}","revision_id":"00000000-0000-0000-0000-000000000099","revision_number":2}}}"#.as_slice(),
        br#"{"schema_version":1,"requests":{"ghost":{"parent":null,"content":"{}","revision_id":"00000000-0000-0000-0000-000000000099"}}}"#.as_slice(),
        br#"{"schema_version":1,"requests":{"used":{"parent":null,"content":"{\"x\":1}","revision_id":"00000000-0000-0000-0000-000000000099","revision_number":1,"extra":1}}}"#.as_slice(),
    ] {
        std::fs::write(&index_path, bad).expect("write bad index");
        let error = commit_revision(
            &fixture.workspace,
            CommitRequest::new("used", None, json!({"x": 1})),
            |_| panic!("planner must not run when ledger is corrupt"),
        )
        .await
        .expect_err("damaged index must be rejected");
        assert_eq!(error.code(), "corrupt_ledger", "index bytes: {}", String::from_utf8_lossy(bad));
        assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    }

    // Valid index entries are also checked against actual project revisions (ghost record).
    let ghost = format!(
        r#"{{"schema_version":1,"requests":{{"ghost":{{"parent":null,"content":"{{}}","revision_id":"{}","revision_number":2}}}}}}"#,
        Uuid::new_v4()
    );
    std::fs::write(&index_path, ghost).expect("write ghost index");
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("new", Some(v1_id), json!({"x": 2})),
        |_| Ok(revision(2, Some(v1_id))),
    )
    .await
    .expect_err("ghost record must be rejected");
    assert_eq!(error.code(), "corrupt_ledger");

    // Restore healthy index, then damage the per-request journal.
    std::fs::write(&index_path, &valid_index).expect("restore index");
    let journal_dir = fixture.workspace.dir.join("commit-journal");
    let journal_path = std::fs::read_dir(&journal_dir)
        .expect("journal dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .next()
        .expect("journal path");
    let valid_journal = std::fs::read(&journal_path).expect("valid journal");
    std::fs::write(&journal_path, b"{broken").expect("write bad journal");
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("used", None, json!({"x": 1})),
        |_| panic!("planner must not run"),
    )
    .await
    .expect_err("damaged journal must be rejected");
    assert_eq!(error.code(), "corrupt_ledger");
    std::fs::write(&journal_path, &valid_journal).expect("restore journal");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dangling_target = fixture.workspace.dir.join("missing-index-target.json");
        std::fs::remove_file(&index_path).expect("remove index");
        symlink(&dangling_target, &index_path).expect("create dangling index symlink");
        let error = commit_revision(
            &fixture.workspace,
            CommitRequest::new("used", None, json!({"x": 1})),
            |_| panic!("planner must not run"),
        )
        .await
        .expect_err("dangling index symlink must not be treated as missing ledger");
        assert_eq!(error.code(), "corrupt_ledger");
        assert!(std::fs::symlink_metadata(&index_path).expect("symlink metadata").file_type().is_symlink());
        std::fs::remove_file(&index_path).expect("remove symlink");
        std::fs::write(&index_path, &valid_index).expect("restore index after symlink test");
    }

    let replay = commit_revision(
        &fixture.workspace,
        CommitRequest::new("used", None, json!({"x": 1})),
        |_| panic!("healthy index replays"),
    )
    .await
    .expect("healthy ledger still replays");
    assert!(replay.replayed);
}

#[tokio::test]
async fn planner_duplicate_id_or_number_is_rejected_without_burning_request_id() {
    let fixture = open_fixture("规划重复编号").await;
    let v1 = revision(1, None);
    let v1_id = v1.id;
    commit_revision(
        &fixture.workspace,
        CommitRequest::new("r1", None, json!({"n": 1})),
        |_| Ok(v1.clone()),
    )
    .await
    .expect("commit v1");

    let duplicate_id = Revision { id: v1_id, ..revision(2, Some(v1_id)) };
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("r2", Some(v1_id), json!({"n": 2})),
        |_| Ok(duplicate_id.clone()),
    )
    .await
    .expect_err("duplicate revision id must fail");
    assert_eq!(error.code(), "storage_error");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);

    let duplicate_number = Revision { id: Uuid::new_v4(), ..revision(1, Some(v1_id)) };
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("r2", Some(v1_id), json!({"n": 2})),
        |_| Ok(duplicate_number.clone()),
    )
    .await
    .expect_err("duplicate revision number must fail");
    assert_eq!(error.code(), "storage_error");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);

    let gap_number = Revision { id: Uuid::new_v4(), ..revision(3, Some(v1_id)) };
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("r2", Some(v1_id), json!({"n": 2})),
        |_| Ok(gap_number),
    )
    .await
    .expect_err("non-consecutive revision number must fail");
    assert_eq!(error.code(), "storage_error");

    // Request id was not burned by rejected planner output.
    let v2 = revision(2, Some(v1_id));
    let v2_id = v2.id;
    let ok = commit_revision(
        &fixture.workspace,
        CommitRequest::new("r2", Some(v1_id), json!({"n": 2})),
        |_| Ok(v2.clone()),
    )
    .await
    .expect("valid planner succeeds with same request id");
    assert_eq!(ok.revision_id, v2_id);
    assert_eq!(ok.revision_number, 2);
    assert!(!ok.replayed);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
}

#[tokio::test]
async fn live_turn_state_survives_commit() {
    let fixture = open_fixture("实时回合状态").await;
    let turn = Turn::new("测试提交时保留实时状态".into(), None, Some("mock-model".into()));
    let turn_id = turn.id;
    fixture
        .workspace
        .begin(turn, CancellationToken::new())
        .await
        .expect("begin turn");
    fixture
        .workspace
        .append_reply(turn_id, "正在处理片段", false)
        .await;
    fixture
        .workspace
        .add_usage(
            turn_id,
            TurnUsage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: 15,
                ..Default::default()
            },
        )
        .await;
    let step_id = Uuid::new_v4();
    fixture
        .workspace
        .start_step(
            turn_id,
            ToolStep {
                id: step_id,
                tool: "inspect_project".into(),
                status: Status::Running,
                summary: String::new(),
                detail: None,
            },
        )
        .await
        .expect("start step");
    fixture
        .workspace
        .update_step_live(turn_id, step_id, Some("实时步骤摘要".into()), Some("实时细节".into()))
        .await;

    let revision = revision(1, None);
    let revision_id = revision.id;
    commit_revision(
        &fixture.workspace,
        CommitRequest::new("live-state-req", None, json!({"edit": "keep-live"})),
        |_| Ok(revision.clone()),
    )
    .await
    .expect("commit during active turn");

    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(revision_id));
    let live_turn = snapshot
        .turns
        .iter()
        .find(|turn| turn.id == turn_id)
        .expect("turn still present");
    assert_eq!(live_turn.reply, "正在处理片段");
    let usage = live_turn.usage.as_ref().expect("usage still present");
    assert_eq!((usage.input_tokens, usage.output_tokens, usage.total_tokens), (10, 5, 15));
    let step = live_turn
        .steps
        .iter()
        .find(|step| step.id == step_id)
        .expect("step still present");
    assert_eq!(step.summary, "实时步骤摘要");
    assert_eq!(step.detail.as_deref(), Some("实时细节"));

    let disk: Value = serde_json::from_slice(
        &std::fs::read(fixture.workspace.dir.join("project.json")).expect("read disk project"),
    )
    .expect("parse disk project");
    assert_eq!(disk["current"], json!(revision_id));
    assert_eq!(disk["turns"][0]["reply"], "正在处理片段");
    assert_eq!(disk["turns"][0]["usage"]["total_tokens"], 15);
}

#[tokio::test]
async fn invalid_requests_corrupt_ledger_and_bad_planned_parent_are_rejected_cleanly() {
    let fixture = open_fixture("提交错误边界").await;
    for bad_id in ["", "   ", " padded", "padded ", "a\u{0007}b"] {
        assert_code(
            commit_revision(
                &fixture.workspace,
                CommitRequest::new(bad_id, None, json!({})),
                |_| Ok(revision(1, None)),
            )
            .await,
            "invalid_request",
        );
    }
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 0);

    // Planner returns a revision linked to the wrong parent.
    let wrong_parent_builder = revision(1, None);
    let wrong_parent_revision = Revision {
        parent: Some(Uuid::new_v4()),
        ..wrong_parent_builder
    };
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("wrong-parent", None, json!({"edit": "x"})),
        |_| Ok(wrong_parent_revision.clone()),
    )
    .await
    .expect_err("wrong planned parent must fail");
    assert_eq!(error.code(), "storage_error");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 0);

    // Corrupt ledger is reported instead of silently reset or double-committing.
    let ledger_path = fixture.workspace.dir.join(COMMIT_LEDGER_FILE);
    std::fs::write(&ledger_path, b"{not json").expect("write corrupt ledger");
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("after-corrupt", None, json!({"edit": "x"})),
        |_| Ok(revision(1, None)),
    )
    .await
    .expect_err("corrupt ledger must fail");
    assert_eq!(error.code(), "corrupt_ledger");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 0);

    std::fs::write(&ledger_path, br#"{"schema_version":99,"requests":{}}"#).expect("write wrong version");
    let error = commit_revision(
        &fixture.workspace,
        CommitRequest::new("wrong-version", None, json!({"edit": "x"})),
        |_| Ok(revision(1, None)),
    )
    .await
    .expect_err("unsupported ledger version must fail");
    assert_eq!(error.code(), "corrupt_ledger");

    // A valid empty ledger shape works again.
    std::fs::write(&ledger_path, br#"{"schema_version":1,"requests":{}}"#).expect("write valid ledger");
    let good = revision(1, None);
    let committed = commit_revision(
        &fixture.workspace,
        CommitRequest::new("after-repair", None, json!({"edit": "ok"})),
        |_| Ok(good.clone()),
    )
    .await
    .expect("healthy ledger commits");
    assert_eq!(committed.revision_id, good.id);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}
