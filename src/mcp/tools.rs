//! Shared MCP tool declarations, argument validation and application handlers.
//!
//! Every tool listed by `tools/list` has exactly one declaration here and one
//! validator branch in [`parse_tool_call`], so schema and Rust checks stay in
//! sync. The default handler calls the same application-layer operations as the
//! standalone CLI (T09-A) and never reads Pi session tokens or environment
//! variables (`CUTLINE_URL`, `CUTLINE_INTERNAL_TOKEN`, `CUTLINE_PROJECT_ID`).
//!
//! Only capabilities implemented in this phase are registered:
//! project_open (creates/binds/syncs a project; may import or normalize
//! workspace media), project_locate, read-only inspect, read-only FCPXML/SRT
//! text export, plus per-session job status/cancel. Dedicated import_media,
//! transcription, editing, preview and cover/audio tools are intentionally
//! absent.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    application::{
        ApplicationError,
        inspect::InspectProjectContent,
        locate::{self, InspectOptions, ProjectSummary, RevisionSummary},
    },
    mcp::protocol::RpcError,
    render,
    store::{STORE_LOCKED_CONTEXT, Store},
};

pub const TOOL_PROJECT_OPEN: &str = "project_open";
pub const TOOL_PROJECT_LOCATE: &str = "project_locate";
pub const TOOL_INSPECT_PROJECT: &str = "inspect_project";
pub const TOOL_EXPORT_TIMELINE: &str = "export_timeline";
pub const TOOL_JOB_STATUS: &str = "job_status";
pub const TOOL_JOB_CANCEL: &str = "job_cancel";

pub const ERR_JOB_NOT_FOUND: &str = "job_not_found";
pub const ERR_JOB_LIMIT_EXCEEDED: &str = "job_limit_exceeded";
pub const ERR_REVISION_NOT_FOUND: &str = "revision_not_found";
pub const ERR_RESULT_TOO_LARGE: &str = "result_too_large";
pub const ERR_CANCELLED: &str = "cancelled";
pub const ERR_INTERNAL: &str = "internal";

pub const EXPORT_FORMATS: &[&str] = &["fcpxml", "srt"];
const UUID_PATTERN: &str = "^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Fcpxml,
    Srt,
}

impl ExportFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fcpxml => "fcpxml",
            Self::Srt => "srt",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "fcpxml" => Some(Self::Fcpxml),
            "srt" => Some(Self::Srt),
            _ => None,
        }
    }
}

/// Typed, validated tool call. `job` is only true when the server decides to
/// run an export asynchronously; background tasks invoke handlers with `job: false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCall {
    ProjectOpen {
        folder: String,
    },
    ProjectLocate {
        folder: String,
    },
    InspectProject {
        folder: String,
        compact: bool,
        detail: Option<String>,
        project_id: Option<Uuid>,
    },
    ExportTimeline {
        folder: String,
        format: ExportFormat,
        version: String,
        project_id: Option<Uuid>,
        job: bool,
    },
    JobStatus {
        job_id: Uuid,
    },
    JobCancel {
        job_id: Uuid,
    },
}

fn folder_property() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "本地工作区目录（绝对路径或相对服务器工作目录；必须存在且可访问，不能位于 Cutline 数据目录内）"
    })
}

fn uuid_property(description: &str) -> Value {
    json!({
        "type": "string",
        "format": "uuid",
        "pattern": UUID_PATTERN,
        "description": description
    })
}

/// Single source of truth for `tools/list`. Schemas match the validators in
/// [`parse_tool_call`] (required fields, types, enums, UUID format and
/// `additionalProperties: false`).
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": TOOL_PROJECT_OPEN,
            "description": "打开或创建绑定到授权工作区目录的 Cutline 项目并同步工作区（复用既有绑定；可能扫描、导入/规范化工作区媒体并生成封面/海报；不创建剪辑版本）。数据目录由服务器启动参数固定。",
            "inputSchema": {
                "type": "object",
                "properties": { "folder": folder_property() },
                "required": ["folder"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_PROJECT_LOCATE,
            "description": "只读定位已绑定到授权工作区目录的项目；不扫描、不创建项目或数据目录、不创建版本。",
            "inputSchema": {
                "type": "object",
                "properties": { "folder": folder_property() },
                "required": ["folder"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_INSPECT_PROJECT,
            "description": "只读检查项目：返回与 CLI `inspect` 一致的项目摘要和内容（默认 project_view JSON，compact 返回短文本，detail=json 强制 JSON）。不创建版本、不泄露会话令牌；复用 Store 打开锁/中断 turn 恢复副作用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": folder_property(),
                    "compact": {
                        "type": "boolean",
                        "default": false,
                        "description": "返回紧凑文本摘要（如同时指定 detail=json 则以 JSON 为准）"
                    },
                    "detail": {
                        "type": "string",
                        "enum": ["json"],
                        "description": "detail 目前仅支持 \"json\"；省略该字段（显式 null 不接受）"
                    },
                    "project_id": uuid_property("可选期望项目 UUID；与 folder 定位到的项目不匹配时返回 project_mismatch；省略该字段（显式 null 不接受）")
                },
                "required": ["folder"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_EXPORT_TIMELINE,
            "description": "只读导出指定版本的时间线文本（FCPXML 1.10 或 SRT），不落盘、不创建版本。job=true 时返回可查询的任务号，后台执行同一只读导出。FCPXML 仅为文本导出，不代表已在 Final Cut Pro 中导入验证。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": folder_property(),
                    "format": {
                        "type": "string",
                        "enum": EXPORT_FORMATS,
                        "description": "导出格式：fcpxml 或 srt"
                    },
                    "version": {
                        "type": "string",
                        "minLength": 1,
                        "default": "current",
                        "description": "版本引用：默认 current；解析时去除首尾空白，current/latest 大小写不敏感，后缀别名 v1/r1/rev1/version1 大小写不敏感并接受前导零（如 v01），也接受完整修订 UUID；省略该字段（显式 null 不接受）"
                    },
                    "project_id": uuid_property("可选期望项目 UUID；与 folder 定位到的项目不匹配时返回 project_mismatch；省略该字段（显式 null 不接受）"),
                    "job": {
                        "type": "boolean",
                        "default": false,
                        "description": "为 true 时在后台执行并立即返回任务号；用 job_status / job_cancel 查询或取消"
                    }
                },
                "required": ["folder", "format"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_JOB_STATUS,
            "description": "查询当前 MCP 服务器会话内某个导出任务的状态（queued/running/completed/failed/cancelled）、时间戳、结果或结构化错误。",
            "inputSchema": {
                "type": "object",
                "properties": { "job_id": uuid_property("export_timeline(job=true) 返回的任务 UUID") },
                "required": ["job_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_JOB_CANCEL,
            "description": "取消当前 MCP 服务器会话内正在排队或运行的导出任务；重复取消幂等并保持已终止状态，已完成/失败的任务不会被改写。",
            "inputSchema": {
                "type": "object",
                "properties": { "job_id": uuid_property("任务 UUID") },
                "required": ["job_id"],
                "additionalProperties": false
            }
        }),
    ]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderArgs {
    folder: String,
}

fn deserialize_optional_non_null_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(deserializer)? {
        Some(value) => Ok(Some(value)),
        None => Err(serde::de::Error::custom("可选字段不能为 null；请省略该字段")),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectArgs {
    folder: String,
    #[serde(default)]
    compact: bool,
    #[serde(default, deserialize_with = "deserialize_optional_non_null_string")]
    detail: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null_string")]
    project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportArgs {
    folder: String,
    format: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null_string")]
    version: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null_string")]
    project_id: Option<String>,
    #[serde(default)]
    job: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobArgs {
    job_id: String,
}

fn parse_uuid_arg(raw: &str, field: &str) -> Result<Uuid, RpcError> {
    let bytes = raw.as_bytes();
    let hyphen_positions = [8usize, 13, 18, 23];
    let canonical_shape = bytes.len() == 36
        && hyphen_positions.iter().all(|&index| bytes.get(index) == Some(&b'-'))
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| hyphen_positions.contains(&index) || byte.is_ascii_hexdigit());
    if !canonical_shape {
        return Err(RpcError::invalid_params(format!("{field} 需要有效的 UUID")));
    }
    Uuid::parse_str(raw).map_err(|_| RpcError::invalid_params(format!("{field} 需要有效的 UUID")))
}

fn require_non_empty_folder(folder: String) -> Result<String, RpcError> {
    if folder.is_empty() {
        return Err(RpcError::invalid_params("folder 不能为空"));
    }
    Ok(folder)
}

fn decode_args<T: for<'de> Deserialize<'de>>(arguments: &Value) -> Result<T, RpcError> {
    if !arguments.is_object() {
        return Err(RpcError::invalid_params("arguments 必须是对象"));
    }
    serde_json::from_value(arguments.clone()).map_err(|error| RpcError::invalid_params(format!("参数无效: {error}")))
}

/// Validate tool name + raw arguments against the same constraints as the
/// published inputSchema. Unknown tools and malformed arguments become JSON-RPC
/// `-32602` errors; business errors happen later inside handlers.
pub fn parse_tool_call(name: &str, arguments: &Value) -> Result<ToolCall, RpcError> {
    match name {
        TOOL_PROJECT_OPEN => {
            let args: FolderArgs = decode_args(arguments)?;
            Ok(ToolCall::ProjectOpen { folder: require_non_empty_folder(args.folder)? })
        }
        TOOL_PROJECT_LOCATE => {
            let args: FolderArgs = decode_args(arguments)?;
            Ok(ToolCall::ProjectLocate { folder: require_non_empty_folder(args.folder)? })
        }
        TOOL_INSPECT_PROJECT => {
            let args: InspectArgs = decode_args(arguments)?;
            let folder = require_non_empty_folder(args.folder)?;
            if let Some(detail) = &args.detail
                && detail != "json"
            {
                return Err(RpcError::invalid_params("detail 仅支持 \"json\""));
            }
            let project_id = match args.project_id.as_deref() {
                Some(raw) => Some(parse_uuid_arg(raw, "project_id")?),
                None => None,
            };
            Ok(ToolCall::InspectProject { folder, compact: args.compact, detail: args.detail, project_id })
        }
        TOOL_EXPORT_TIMELINE => {
            let args: ExportArgs = decode_args(arguments)?;
            let folder = require_non_empty_folder(args.folder)?;
            let format = ExportFormat::parse(&args.format)
                .ok_or_else(|| RpcError::invalid_params("format 仅支持 \"fcpxml\" 或 \"srt\""))?;
            let version = args.version.unwrap_or_else(|| "current".to_string());
            if version.is_empty() {
                return Err(RpcError::invalid_params("version 不能为空"));
            }
            let project_id = match args.project_id.as_deref() {
                Some(raw) => Some(parse_uuid_arg(raw, "project_id")?),
                None => None,
            };
            Ok(ToolCall::ExportTimeline { folder, format, version, project_id, job: args.job })
        }
        TOOL_JOB_STATUS => {
            let args: JobArgs = decode_args(arguments)?;
            Ok(ToolCall::JobStatus { job_id: parse_uuid_arg(&args.job_id, "job_id")? })
        }
        TOOL_JOB_CANCEL => {
            let args: JobArgs = decode_args(arguments)?;
            Ok(ToolCall::JobCancel { job_id: parse_uuid_arg(&args.job_id, "job_id")? })
        }
        other => Err(RpcError::invalid_params(format!("未知工具: {other}"))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn cancelled() -> Self {
        Self::new(ERR_CANCELLED, "请求已取消")
    }

    pub fn envelope(&self) -> Value {
        json!({
            "ok": false,
            "error": {
                "code": self.code,
                "message": self.message,
            }
        })
    }
}

impl From<ApplicationError> for ToolError {
    fn from(error: ApplicationError) -> Self {
        Self { code: error.code, message: error.message }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ToolError {}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send + 'a>>;

/// Pluggable tool executor. Production uses [`ApplicationHandler`]; tests can
/// inject a controlled handler without exposing any backdoor in the CLI binary.
pub trait ToolHandler: Send + Sync {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a>;
}

#[derive(Serialize)]
struct ProjectEnvelope<'a> {
    ok: bool,
    command: &'static str,
    project: &'a ProjectSummary,
    data_dir: &'a Path,
}

#[derive(Serialize)]
#[serde(untagged)]
enum InspectContent {
    Json(Value),
    Compact(String),
}

#[derive(Serialize)]
struct InspectEnvelope<'a> {
    ok: bool,
    command: &'static str,
    project: &'a ProjectSummary,
    data_dir: &'a Path,
    summary: &'a str,
    content: InspectContent,
}

#[derive(Serialize)]
struct ExportEnvelope<'a> {
    ok: bool,
    command: &'static str,
    project: &'a ProjectSummary,
    data_dir: &'a Path,
    format: &'static str,
    version: RevisionSummary,
    content: String,
    note: &'static str,
}

fn to_json<T: Serialize>(payload: &T) -> Result<Value, ToolError> {
    serde_json::to_value(payload).map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化工具结果"))
}

fn ensure_not_cancelled(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::cancelled())
    } else {
        Ok(())
    }
}

fn map_store_error(error: anyhow::Error) -> ToolError {
    let application = if error.chain().any(|cause| cause.to_string().contains(STORE_LOCKED_CONTEXT)) {
        ApplicationError::new(locate::ERR_STORE_LOCKED, "Cutline 数据目录正被另一个进程使用")
    } else {
        ApplicationError::new(locate::ERR_STORE_OPEN, "无法打开 Cutline 数据目录")
    };
    ToolError::from(application)
}

/// Open an existing store without creating the data directory or project tree.
fn open_existing_store(data_dir: &Path) -> Result<Store, ToolError> {
    if !data_dir.exists() {
        return Err(ToolError::new(locate::ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目"));
    }
    if !data_dir.is_dir() {
        return Err(ToolError::new(locate::ERR_STORE_OPEN, "无法打开 Cutline 数据目录"));
    }
    if !data_dir.join("projects").is_dir() {
        return Err(ToolError::new(locate::ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目"));
    }
    Store::open_quiet(data_dir).map_err(map_store_error)
}

/// Default MCP handler backed by the same application operations as T09-A/CLI.
///
/// The data directory is fixed at construction time. Store access is serialized
/// with an async gate so concurrent MCP requests inside one server process do
/// not trip the store's exclusive `.lock`; external processes still conflict as
/// designed (`store_locked`). Like the standalone CLI, each Store-based call
/// opens `Store::open_quiet` (suppressing sibling warnings) and therefore keeps
/// the existing lock acquisition and interrupted-running-turn recovery
/// side effects; read-only inspect/export otherwise never write project.json,
/// create revisions or write export files.
pub struct ApplicationHandler {
    data_dir: PathBuf,
    store_gate: AsyncMutex<()>,
}

impl ApplicationHandler {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir, store_gate: AsyncMutex::new(()) }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    async fn open_project(&self, folder: &str, cancel: &CancellationToken) -> Result<Value, ToolError> {
        ensure_not_cancelled(cancel)?;
        let _guard = self.store_gate.lock().await;
        ensure_not_cancelled(cancel)?;
        let outcome = locate::open_project(folder, &self.data_dir).await.map_err(ToolError::from)?;
        ensure_not_cancelled(cancel)?;
        to_json(&ProjectEnvelope {
            ok: true,
            command: "project.open",
            project: &outcome.project,
            data_dir: &outcome.data_dir,
        })
    }

    async fn locate_project(&self, folder: &str, cancel: &CancellationToken) -> Result<Value, ToolError> {
        ensure_not_cancelled(cancel)?;
        let _guard = self.store_gate.lock().await;
        ensure_not_cancelled(cancel)?;
        let outcome = locate::locate_project(folder, &self.data_dir).await.map_err(ToolError::from)?;
        ensure_not_cancelled(cancel)?;
        to_json(&ProjectEnvelope {
            ok: true,
            command: "project.locate",
            project: &outcome.project,
            data_dir: &outcome.data_dir,
        })
    }

    async fn inspect_project(
        &self,
        folder: &str,
        compact: bool,
        detail: Option<String>,
        project_id: Option<Uuid>,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        ensure_not_cancelled(cancel)?;
        let _guard = self.store_gate.lock().await;
        ensure_not_cancelled(cancel)?;
        let options = InspectOptions { compact, detail, expected_project: project_id };
        let outcome = locate::inspect_project_at(folder, &self.data_dir, &options)
            .await
            .map_err(ToolError::from)?;
        ensure_not_cancelled(cancel)?;
        let content = match outcome.content {
            InspectProjectContent::Json(value) => InspectContent::Json(value),
            InspectProjectContent::CompactText(text) => InspectContent::Compact(text),
        };
        to_json(&InspectEnvelope {
            ok: true,
            command: "inspect",
            project: &outcome.project,
            data_dir: &outcome.data_dir,
            summary: &outcome.summary,
            content,
        })
    }

    async fn export_timeline(
        &self,
        folder: &str,
        format: ExportFormat,
        version: &str,
        project_id: Option<Uuid>,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        ensure_not_cancelled(cancel)?;
        let _guard = self.store_gate.lock().await;
        ensure_not_cancelled(cancel)?;
        let workspace_dir = locate::authorize_workspace_dir(folder, &self.data_dir)
            .map_err(ToolError::from)?;
        let store = open_existing_store(&self.data_dir)?;
        let workspace = store
            .find_by_workspace_dir(&workspace_dir)
            .await
            .ok_or_else(|| ToolError::new(locate::ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目"))?;
        let snapshot = workspace.snapshot().await;
        if let Some(expected) = project_id
            && expected != snapshot.id
        {
            return Err(ToolError::new(locate::ERR_PROJECT_MISMATCH, "项目与定位到的工作区不匹配"));
        }
        let revision_id = snapshot
            .resolve_revision_id(version)
            .map_err(|error| ToolError::new(ERR_REVISION_NOT_FOUND, format!("无法导出指定版本: {error}")))?;
        let revision = snapshot
            .revision(revision_id)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
        ensure_not_cancelled(cancel)?;
        let (content, note) = match format {
            ExportFormat::Srt => (render::export_srt(revision), "SRT 文本导出，未写入磁盘"),
            ExportFormat::Fcpxml => (
                render::export_fcpxml(&workspace, &snapshot, revision),
                "FCPXML 文本导出，未在 Final Cut Pro 中实际导入验证",
            ),
        };
        ensure_not_cancelled(cancel)?;
        let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
        let data_dir = store.data_dir().to_path_buf();
        let version = RevisionSummary { id: revision.id, number: revision.number };
        to_json(&ExportEnvelope {
            ok: true,
            command: "export.timeline",
            project: &project,
            data_dir: &data_dir,
            format: format.as_str(),
            version,
            content,
            note,
        })
    }
}

impl ToolHandler for ApplicationHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::ProjectOpen { folder } => self.open_project(&folder, &cancel).await,
                ToolCall::ProjectLocate { folder } => self.locate_project(&folder, &cancel).await,
                ToolCall::InspectProject { folder, compact, detail, project_id } => {
                    self.inspect_project(&folder, compact, detail, project_id, &cancel).await
                }
                ToolCall::ExportTimeline { folder, format, version, project_id, job } => {
                    if job {
                        return Err(ToolError::new(ERR_INTERNAL, "异步导出必须由 MCP 任务层调度"));
                    }
                    self.export_timeline(&folder, format, &version, project_id, &cancel).await
                }
                ToolCall::JobStatus { .. } | ToolCall::JobCancel { .. } => {
                    Err(ToolError::new(ERR_INTERNAL, "任务查询由 MCP 任务层处理"))
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_and_validation_share_names_and_constraints() {
        let definitions = tool_definitions();
        let names: Vec<&str> = definitions.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                TOOL_PROJECT_OPEN,
                TOOL_PROJECT_LOCATE,
                TOOL_INSPECT_PROJECT,
                TOOL_EXPORT_TIMELINE,
                TOOL_JOB_STATUS,
                TOOL_JOB_CANCEL
            ]
        );
        for tool in &definitions {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            assert!(tool["inputSchema"]["required"].is_array());
            assert!(tool["description"].as_str().is_some_and(|text| !text.is_empty()));
        }

        assert!(parse_tool_call(TOOL_PROJECT_OPEN, &json!({"folder": "/tmp/ws"})).is_ok());
        assert_eq!(parse_tool_call(TOOL_PROJECT_OPEN, &json!({})).unwrap_err().code, -32602);
        assert_eq!(
            parse_tool_call(TOOL_PROJECT_OPEN, &json!({"folder": "/tmp/ws", "data_dir": "/tmp/x"})).unwrap_err().code,
            -32602
        );
        assert_eq!(
            parse_tool_call(TOOL_EXPORT_TIMELINE, &json!({"folder": "/tmp/ws", "format": "mp4"})).unwrap_err().code,
            -32602
        );
        assert!(parse_tool_call(
            TOOL_EXPORT_TIMELINE,
            &json!({"folder": "/tmp/ws", "format": "fcpxml", "version": "v1", "job": true})
        )
        .is_ok());
        assert_eq!(
            parse_tool_call(TOOL_INSPECT_PROJECT, &json!({"folder": "/tmp/ws", "detail": "text"}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_tool_call(TOOL_INSPECT_PROJECT, &json!({"folder": "/tmp/ws", "project_id": "not-a-uuid"}))
                .unwrap_err()
                .code,
            -32602
        );
        // Optional string fields accept omission but reject explicit null to match inputSchema.
        assert!(parse_tool_call(TOOL_INSPECT_PROJECT, &json!({"folder": "/tmp/ws"})).is_ok());
        for args in [
            json!({"folder": "/tmp/ws", "detail": null}),
            json!({"folder": "/tmp/ws", "project_id": null}),
        ] {
            assert_eq!(parse_tool_call(TOOL_INSPECT_PROJECT, &args).unwrap_err().code, -32602);
        }
        for args in [
            json!({"folder": "/tmp/ws", "format": "srt", "version": null}),
            json!({"folder": "/tmp/ws", "format": "srt", "project_id": null}),
        ] {
            assert_eq!(parse_tool_call(TOOL_EXPORT_TIMELINE, &args).unwrap_err().code, -32602);
        }
        assert_eq!(parse_tool_call("apply_edit", &json!({})).unwrap_err().code, -32602);
    }
}
