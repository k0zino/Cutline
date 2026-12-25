//! Transport-independent session primitives.
//!
//! T07-A provides an idempotent revision commit ledger with crash-safe recovery.
//! Local sockets, named pipes, workspace leases and artifact publishing are
//! provided by the independent `transport`, `lease` and `publish` submodules.

pub mod lease;
pub mod publish;
pub mod transport;

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    fs,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    project::{Project, Revision},
    store::Workspace,
};

pub const COMMIT_LEDGER_SCHEMA_VERSION: u32 = 1;
pub const COMMIT_LEDGER_FILE: &str = "commits.json";
/// Per-request durable journal records used to recover between project commit and index update.
pub const COMMIT_JOURNAL_DIR: &str = "commit-journal";
const MAX_REQUEST_ID_LEN: usize = 256;

static DIR_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();

fn directory_lock(directory: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let key = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let locks = DIR_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Transport-independent commit request keyed by `request_id`.
#[derive(Clone, Debug)]
pub struct CommitRequest {
    pub request_id: String,
    pub expected_parent: Option<Uuid>,
    /// Canonicalized internally; object key order does not affect idempotency.
    pub content: Value,
}

impl CommitRequest {
    pub fn new(request_id: impl Into<String>, expected_parent: Option<Uuid>, content: Value) -> Self {
        Self {
            request_id: request_id.into(),
            expected_parent,
            content,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitOutcome {
    pub revision_id: Uuid,
    pub revision_number: usize,
    /// `true` when this call returned the stored result for an earlier commit.
    pub replayed: bool,
}

#[derive(Debug)]
pub enum CommitError {
    InvalidRequest(String),
    ParentConflict {
        expected: Option<Uuid>,
        current: Option<Uuid>,
    },
    RequestConflict {
        request_id: String,
    },
    WriterBusy,
    CorruptLedger(String),
    Storage(anyhow::Error),
}

impl CommitError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::ParentConflict { .. } => "parent_conflict",
            Self::RequestConflict { .. } => "request_conflict",
            Self::WriterBusy => "writer_busy",
            Self::CorruptLedger(_) => "corrupt_ledger",
            Self::Storage(_) => "storage_error",
        }
    }
}

impl fmt::Display for CommitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(formatter, "无效的提交请求：{message}"),
            Self::ParentConflict { expected, current } => write!(
                formatter,
                "版本已变化：期望父版本 {expected:?}，当前版本 {current:?}"
            ),
            Self::RequestConflict { request_id } => {
                write!(formatter, "request_id「{request_id}」已用于不同的请求内容")
            }
            Self::WriterBusy => formatter.write_str("当前项目正在处理素材或执行剪辑"),
            Self::CorruptLedger(message) => write!(formatter, "提交去重记录损坏：{message}"),
            Self::Storage(error) => write!(formatter, "{error:#}"),
        }
    }
}

impl std::error::Error for CommitError {}

impl From<anyhow::Error> for CommitError {
    fn from(error: anyhow::Error) -> Self {
        Self::Storage(error)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CommitRecord {
    parent: Option<Uuid>,
    content: String,
    revision_id: Uuid,
    revision_number: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitLedger {
    schema_version: u32,
    requests: BTreeMap<String, CommitRecord>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum JournalState {
    Pending,
    Committed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalRecord {
    schema_version: u32,
    request_id: String,
    state: JournalState,
    record: CommitRecord,
}

fn corrupt_ledger(message: impl Into<String>) -> CommitError {
    CommitError::CorruptLedger(message.into())
}

/// Commit a planned revision exactly once for a `request_id`.
///
/// The outer directory lock serializes commits across `Workspace` handles in
/// this process, and the workspace writer guard still rejects busy writers.
/// A pending journal record is fsynced before `project.json` is updated; on
/// replay/restart, a pending record whose revision exists in `project.json` is
/// reconciled as committed. Therefore a crash or a failed index update after
/// the project commit still yields the original result on retry instead of a
/// parent conflict.
pub async fn commit_revision<F>(
    workspace: &Workspace,
    request: CommitRequest,
    build: F,
) -> Result<CommitOutcome, CommitError>
where
    F: FnOnce(&Project) -> anyhow::Result<Revision>,
{
    validate_request_id(&request.request_id)?;
    let canonical_content = canonical_json(&request.content);

    let dir_lock = directory_lock(&workspace.dir);
    let _directory_guard = dir_lock.lock().await;
    let _writer = workspace.acquire().map_err(|_| CommitError::WriterBusy)?;

    let directory = workspace.dir.clone();
    let disk_project = read_disk_project(&directory)?;
    let mut index = load_index(&directory)?;
    let journal = load_journal(&directory)?;
    let mut index_changed = false;

    // Reconcile durable journal records with the project manifest and index.
    for (request_id, entry) in &journal {
        if entry.schema_version != COMMIT_LEDGER_SCHEMA_VERSION {
            return Err(corrupt_ledger(format!(
                "journal {} 不支持的 schema_version {}",
                request_id, entry.schema_version
            )));
        }
        if entry.request_id != *request_id {
            return Err(corrupt_ledger(format!(
                "journal 文件名与 request_id 不一致：{request_id}"
            )));
        }
        if let Some(existing) = index.get(request_id) {
            if existing != &entry.record {
                return Err(corrupt_ledger(format!(
                    "提交索引与 journal 对请求 {request_id} 的记录不一致"
                )));
            }
            continue;
        }
        let committed_in_project = project_has_revision(&disk_project, &entry.record);
        match entry.state {
            JournalState::Committed => {
                if !committed_in_project {
                    return Err(corrupt_ledger(format!(
                        "journal 记录 {request_id} 标记为已提交，但项目中没有对应版本 {}",
                        entry.record.revision_id
                    )));
                }
                index.insert(request_id.clone(), entry.record.clone());
                index_changed = true;
            }
            JournalState::Pending => {
                if committed_in_project {
                    index.insert(request_id.clone(), entry.record.clone());
                    index_changed = true;
                }
                // A pending record whose revision is not in the project was never committed;
                // the request may be planned and committed again.
            }
        }
    }
    for (request_id, record) in &index {
        if !project_has_revision(&disk_project, record) {
            return Err(corrupt_ledger(format!(
                "提交记录 {request_id} 指向项目中不存在的版本 {}",
                record.revision_id
            )));
        }
    }

    if let Some(record) = index.get(&request.request_id) {
        if record.parent == request.expected_parent && record.content == canonical_content {
            // Repair a missing/stale journal or index entry on replay when possible.
            let _ = write_journal(&directory, &request.request_id, JournalState::Committed, record);
            if index_changed {
                let _ = write_index(&directory, &index);
            }
            return Ok(CommitOutcome {
                revision_id: record.revision_id,
                revision_number: record.revision_number,
                replayed: true,
            });
        }
        return Err(CommitError::RequestConflict {
            request_id: request.request_id,
        });
    }

    if let Some(pending) = journal.get(&request.request_id)
        && pending.state == JournalState::Pending
        && !project_has_revision(&disk_project, &pending.record)
        && (pending.record.parent != request.expected_parent || pending.record.content != canonical_content)
    {
        return Err(CommitError::RequestConflict {
            request_id: request.request_id,
        });
    }

    if disk_project.current != request.expected_parent {
        return Err(CommitError::ParentConflict {
            expected: request.expected_parent,
            current: disk_project.current,
        });
    }

    let revision = build(&disk_project).map_err(CommitError::Storage)?;
    if revision.parent != request.expected_parent {
        return Err(CommitError::Storage(anyhow::anyhow!(
            "规划的版本父级 {:?} 与请求父版本 {:?} 不一致",
            revision.parent,
            request.expected_parent
        )));
    }
    if disk_project.revisions.iter().any(|existing| existing.id == revision.id) {
        return Err(CommitError::Storage(anyhow::anyhow!(
            "版本 {} 已存在，拒绝重复提交",
            revision.id
        )));
    }
    if disk_project.revisions.iter().any(|existing| existing.number == revision.number) {
        return Err(CommitError::Storage(anyhow::anyhow!(
            "版本编号 {} 已存在，拒绝重复提交",
            revision.number
        )));
    }
    let expected_number = disk_project.revisions.len() + 1;
    if revision.number != expected_number {
        return Err(CommitError::Storage(anyhow::anyhow!(
            "版本编号应为 {expected_number}，规划结果为 {}",
            revision.number
        )));
    }
    let record = CommitRecord {
        parent: request.expected_parent,
        content: canonical_content,
        revision_id: revision.id,
        revision_number: revision.number,
    };
    let outcome = CommitOutcome {
        revision_id: revision.id,
        revision_number: revision.number,
        replayed: false,
    };

    // Durable pending journal record is written before project.json is touched.
    write_journal(&directory, &request.request_id, JournalState::Pending, &record)
        .map_err(CommitError::Storage)?;

    let revision_for_update = revision.clone();
    let expected_parent = request.expected_parent;
    let update_directory = directory.clone();
    let update_result = workspace
        .update(|project| {
            let latest = read_disk_project_sync(&update_directory)?;
            if latest.current != expected_parent {
                anyhow::bail!("版本已变化");
            }
            // Merge only the disk-authoritative revision list/current cursor; keep in-memory
            // live turn state (reply, usage, live step details) untouched in this handle.
            project.revisions = latest.revisions;
            project.current = Some(revision_for_update.id);
            project.revisions.push(revision_for_update.clone());
            Ok(())
        })
        .await;
    if let Err(error) = update_result {
        let _ = remove_journal(&directory, &request.request_id);
        let current = read_disk_project(&directory).ok().and_then(|project| project.current);
        if current != Some(revision.id) && current != expected_parent {
            return Err(CommitError::ParentConflict {
                expected: expected_parent,
                current,
            });
        }
        return Err(CommitError::Storage(error));
    }

    // The project commit is now authoritative. Finalize journal and index best-effort:
    // a pending/committed journal record is enough for replay recovery.
    index.insert(request.request_id.clone(), record.clone());
    let _ = write_journal(&directory, &request.request_id, JournalState::Committed, &record);
    let _ = write_index(&directory, &index);
    Ok(outcome)
}

fn project_has_revision(project: &Project, record: &CommitRecord) -> bool {
    project.revisions.iter().any(|revision| {
        revision.id == record.revision_id
            && revision.number == record.revision_number
            && revision.parent == record.parent
    })
}

fn validate_request_id(request_id: &str) -> Result<(), CommitError> {
    if request_id.trim().is_empty() {
        return Err(CommitError::InvalidRequest("request_id 不能为空".into()));
    }
    if request_id.len() > MAX_REQUEST_ID_LEN {
        return Err(CommitError::InvalidRequest(format!(
            "request_id 最长 {MAX_REQUEST_ID_LEN} 字节"
        )));
    }
    if request_id != request_id.trim() || request_id.chars().any(char::is_control) {
        return Err(CommitError::InvalidRequest(
            "request_id 不能包含首尾空白或控制字符".into(),
        ));
    }
    Ok(())
}

fn read_disk_project(directory: &Path) -> Result<Project, CommitError> {
    read_disk_project_sync(directory).map_err(CommitError::Storage)
}

fn read_disk_project_sync(directory: &Path) -> anyhow::Result<Project> {
    let path = directory.join("project.json");
    let bytes = fs::read(&path).with_context(|| format!("无法读取项目清单 {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("项目清单解析失败 {}", path.display()))
}

fn load_index(directory: &Path) -> Result<BTreeMap<String, CommitRecord>, CommitError> {
    let path = directory.join(COMMIT_LEDGER_FILE);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(CommitError::Storage(
            anyhow::Error::new(error).context(format!("无法检查提交索引 {}", path.display())),
        )),
        Ok(metadata) if !metadata.file_type().is_file() => Err(corrupt_ledger(format!(
            "{} 已存在但不是普通文件",
            path.display()
        ))),
        Ok(_) => {
            let bytes = fs::read(&path).map_err(|error| {
                CommitError::Storage(
                    anyhow::Error::new(error).context(format!("无法读取提交索引 {}", path.display())),
                )
            })?;
            parse_index(&bytes)
        }
    }
}

fn parse_index(bytes: &[u8]) -> Result<BTreeMap<String, CommitRecord>, CommitError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| corrupt_ledger(format!("提交索引不是有效 JSON：{error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| corrupt_ledger("提交索引顶层必须是对象"))?;
    if object.len() != 2
        || !object.contains_key("schema_version")
        || !object.contains_key("requests")
    {
        return Err(corrupt_ledger(
            "提交索引顶层必须恰好包含 schema_version 与 requests",
        ));
    }
    if object["schema_version"].as_u64() != Some(u64::from(COMMIT_LEDGER_SCHEMA_VERSION)) {
        return Err(corrupt_ledger(format!(
            "提交索引不支持的 schema_version：{}",
            object["schema_version"]
        )));
    }
    let requests = object["requests"]
        .as_object()
        .ok_or_else(|| corrupt_ledger("提交索引 requests 必须是对象"))?;
    for (request_id, record) in requests {
        validate_request_id(request_id).map_err(|error| {
            corrupt_ledger(format!("提交索引包含无效 request_id {request_id:?}：{error}"))
        })?;
        validate_record_value(record, request_id)?;
    }
    let ledger: CommitLedger = serde_json::from_value(value)
        .map_err(|error| corrupt_ledger(format!("提交索引字段类型无效：{error}")))?;
    Ok(ledger.requests)
}

fn validate_record_value(value: &Value, request_id: &str) -> Result<(), CommitError> {
    let object = value.as_object().ok_or_else(|| {
        corrupt_ledger(format!("提交记录 {request_id} 必须是对象"))
    })?;
    for key in ["parent", "content", "revision_id", "revision_number"] {
        if !object.contains_key(key) {
            return Err(corrupt_ledger(format!("提交记录 {request_id} 缺少字段 {key}")));
        }
    }
    if object.len() != 4 {
        return Err(corrupt_ledger(format!("提交记录 {request_id} 含有未知字段")));
    }
    if !object["parent"].is_null() {
        let parent = object["parent"].as_str().ok_or_else(|| {
            corrupt_ledger(format!("提交记录 {request_id} 的 parent 类型无效"))
        })?;
        Uuid::parse_str(parent).map_err(|_| {
            corrupt_ledger(format!("提交记录 {request_id} 的 parent 不是 UUID"))
        })?;
    }
    if !object["content"].is_string() {
        return Err(corrupt_ledger(format!("提交记录 {request_id} 的 content 必须是字符串")));
    }
    let revision_id = object["revision_id"].as_str().ok_or_else(|| {
        corrupt_ledger(format!("提交记录 {request_id} 的 revision_id 类型无效"))
    })?;
    Uuid::parse_str(revision_id).map_err(|_| {
        corrupt_ledger(format!("提交记录 {request_id} 的 revision_id 不是 UUID"))
    })?;
    let revision_number = object["revision_number"].as_u64().ok_or_else(|| {
        corrupt_ledger(format!("提交记录 {request_id} 的 revision_number 必须是正整数"))
    })?;
    if revision_number == 0 || usize::try_from(revision_number).is_err() {
        return Err(corrupt_ledger(format!(
            "提交记录 {request_id} 的 revision_number 超出范围"
        )));
    }
    Ok(())
}

fn load_journal(directory: &Path) -> Result<BTreeMap<String, JournalRecord>, CommitError> {
    let journal_directory = directory.join(COMMIT_JOURNAL_DIR);
    let metadata = match fs::symlink_metadata(&journal_directory) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => {
            return Err(CommitError::Storage(
                anyhow::Error::new(error).context(format!("无法检查提交 journal {}", journal_directory.display())),
            ));
        }
        Ok(metadata) => metadata,
    };
    if !metadata.file_type().is_dir() {
        return Err(corrupt_ledger(format!(
            "{} 已存在但不是目录",
            journal_directory.display()
        )));
    }
    let entries = fs::read_dir(&journal_directory).map_err(|error| {
        CommitError::Storage(
            anyhow::Error::new(error).context(format!("无法读取提交 journal {}", journal_directory.display())),
        )
    })?;
    let mut records = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            CommitError::Storage(anyhow::Error::new(error).context("读取提交 journal 条目失败"))
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Some(key) = name.strip_suffix(".json") else {
            return Err(corrupt_ledger(format!("提交 journal 含有非 .json 条目：{name}")));
        };
        let file_type = entry.file_type().map_err(|error| {
            CommitError::Storage(anyhow::Error::new(error).context(format!("无法检查提交 journal 条目 {name}")))
        })?;
        if !file_type.is_file() {
            return Err(corrupt_ledger(format!("提交 journal 条目 {name} 不是普通文件")));
        }
        let bytes = fs::read(entry.path()).map_err(|error| {
            CommitError::Storage(
                anyhow::Error::new(error).context(format!("无法读取提交 journal 条目 {name}")),
            )
        })?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| corrupt_ledger(format!("提交 journal 条目 {name} 不是有效 JSON：{error}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| corrupt_ledger(format!("提交 journal 条目 {name} 必须是对象")))?;
        if object.len() != 4
            || !object.contains_key("schema_version")
            || !object.contains_key("request_id")
            || !object.contains_key("state")
            || !object.contains_key("record")
        {
            return Err(corrupt_ledger(format!(
                "提交 journal 条目 {name} 必须恰好包含 schema_version、request_id、state、record"
            )));
        }
        if object["schema_version"].as_u64() != Some(u64::from(COMMIT_LEDGER_SCHEMA_VERSION)) {
            return Err(corrupt_ledger(format!("提交 journal 条目 {name} 不支持的 schema_version")));
        }
        let request_id = object["request_id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| corrupt_ledger(format!("提交 journal 条目 {name} 缺少 request_id")))?;
        validate_request_id(&request_id).map_err(|error| {
            corrupt_ledger(format!("提交 journal 条目 {name} 的 request_id 无效：{error}"))
        })?;
        if request_id.trim().is_empty() || request_id_key(&request_id) != key {
            return Err(corrupt_ledger(format!(
                "提交 journal 条目 {name} 与 request_id 不一致"
            )));
        }
        validate_record_value(&object["record"], &request_id)?;
        let journal: JournalRecord = serde_json::from_value(value)
            .map_err(|error| corrupt_ledger(format!("提交 journal 条目 {name} 字段无效：{error}")))?;
        if records.insert(request_id.clone(), journal).is_some() {
            return Err(corrupt_ledger(format!("提交 journal 重复 request_id {request_id}")));
        }
    }
    Ok(records)
}

fn request_id_key(request_id: &str) -> String {
    // Stable FNV-1a 128-bit key for the per-request journal filename; the full
    // request_id is stored and verified inside the file.
    let mut hash: u128 = 0x6c62272e07bb014262b821756295c58d;
    for byte in request_id.as_bytes() {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
    }
    format!("{hash:032x}")
}

fn write_journal(
    directory: &Path,
    request_id: &str,
    state: JournalState,
    record: &CommitRecord,
) -> anyhow::Result<()> {
    let journal_directory = directory.join(COMMIT_JOURNAL_DIR);
    fs::create_dir_all(&journal_directory)
        .with_context(|| format!("无法创建提交 journal 目录 {}", journal_directory.display()))?;
    let path = journal_directory.join(format!("{}.json", request_id_key(request_id)));
    let value = json!({
        "schema_version": COMMIT_LEDGER_SCHEMA_VERSION,
        "request_id": request_id,
        "state": state,
        "record": record,
    });
    write_json_atomic(&path, &value)
}

fn remove_journal(directory: &Path, request_id: &str) -> std::io::Result<()> {
    let path = directory
        .join(COMMIT_JOURNAL_DIR)
        .join(format!("{}.json", request_id_key(request_id)));
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_index(directory: &Path, requests: &BTreeMap<String, CommitRecord>) -> anyhow::Result<()> {
    let value = serde_json::to_value(CommitLedger {
        schema_version: COMMIT_LEDGER_SCHEMA_VERSION,
        requests: requests.clone(),
    })?;
    write_json_atomic(&directory.join(COMMIT_LEDGER_FILE), &value)
}

fn write_json_atomic(path: &Path, value: &Value) -> anyhow::Result<()> {
    let directory = path
        .parent()
        .with_context(|| format!("路径缺少目录：{}", path.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)
        .with_context(|| format!("无法在 {} 创建临时文件", directory.display()))?;
    serde_json::to_writer_pretty(temp.as_file_mut(), value)
        .context("无法序列化提交记录")?;
    temp.as_file_mut().write_all(b"\n")?;
    temp.as_file_mut().flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .map_err(|error| anyhow::anyhow!(error.error))
        .with_context(|| format!("无法保存 {}", path.display()))?;
    Ok(())
}

/// Canonical JSON text: object keys sorted, array order preserved, no whitespace.
fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, &mut out);
    out
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            out.push_str(&serde_json::to_string(text).expect("string serialization cannot fail"));
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("key serialization cannot fail"));
                out.push(':');
                write_canonical_json(item, out);
            }
            out.push('}');
        }
    }
}
