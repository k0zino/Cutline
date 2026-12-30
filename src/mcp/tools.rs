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
//! text export, per-session job status/cancel, and the restricted action-based
//! `project_task` used by no-shell hosts (open/import/view evidence/transcribe/
//! edit/preview/export with workspace-confined paths; no arbitrary shell or
//! host filesystem access).

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    future::Future,
    io::{Read as _, Write as _},
    ops::Deref,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod paths;
mod speech;

use crate::{
    agent::{self, Outcome, Provider, ToolContent},
    application::{
        ApplicationError,
        edit::{
            self as edit_application, ApplyEditPayload, EditApplicationContent,
            EditApplicationError, EditApplicationOutcome, EditCommitCredential, EditExecutionOptions,
        },
        inspect::InspectProjectContent,
        locate::{self, InspectOptions, ProjectSummary, RevisionSummary},
    },
    media::Engines,
    mcp::protocol::RpcError,
    preview_tasks::worker as preview_worker,
    project::{PreviewError, PreviewState, PreviewStatus, Project, Status, Turn},
    render, session,
    session::transport::{
        TransportError,
        owner::{
            OwnerClient, OwnerError, OwnerPrepareResult, OwnerToolResult, WorkspaceOwners,
        },
    },
    store::{STORE_LOCKED_CONTEXT, Store, Workspace},
};

use crate::export::{
    bundle::{
        DELIVERY_COMPATIBILITY_DETAIL_JSON, DELIVERY_COMPATIBILITY_DETAIL_TEXT,
        DELIVERY_VERSION_INFO_RELATIVE_PATH, DeliveryPackageCompatibilityDetail,
        DeliveryPackageVersionInfo, FixedDeliveryPackageOptions, FixedDeliveryPackageResult,
        publish_fixed_delivery_package, validate_delivery_package_references,
    },
    delivery::DeliveryManifest,
    package::{
        DELIVERY_FCPXML_RELATIVE_PATH, DELIVERY_MANIFEST_FILENAME, DELIVERY_PUBLISH_REPORT_JSON,
        DELIVERY_PUBLISH_REPORT_TEXT, DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_RECONNECT_REPORT_TEXT, DELIVERY_SRT_RELATIVE_PATH, DeliveryPublishError,
        DeliveryPublishFailureKind, DeliveryPublishReport,
    },
};

pub const TOOL_PROJECT_OPEN: &str = "project_open";
pub const TOOL_PROJECT_LOCATE: &str = "project_locate";
pub const TOOL_INSPECT_PROJECT: &str = "inspect_project";
pub const TOOL_EXPORT_TIMELINE: &str = "export_timeline";
pub const TOOL_PROJECT_TASK: &str = "project_task";
pub const TOOL_JOB_STATUS: &str = "job_status";
pub const TOOL_JOB_CANCEL: &str = "job_cancel";

pub const ERR_JOB_NOT_FOUND: &str = "job_not_found";
pub const ERR_JOB_LIMIT_EXCEEDED: &str = "job_limit_exceeded";
pub const ERR_REVISION_NOT_FOUND: &str = "revision_not_found";
pub const ERR_RESULT_TOO_LARGE: &str = "result_too_large";
pub const ERR_CANCELLED: &str = "cancelled";
pub const ERR_INTERNAL: &str = "internal";
pub const ERR_ACTION_FAILED: &str = "action_failed";
pub const ERR_UNAUTHORIZED_PATH: &str = "unauthorized_path";
pub const ERR_OUTPUT_EXISTS: &str = "output_exists";
pub const ERR_OUTPUT_CONFLICT: &str = "output_conflict";
pub const ERR_PREVIEW_UNAVAILABLE: &str = "preview_unavailable";
pub const ERR_PREVIEW_FAILED: &str = "preview_failed";
pub const ERR_WORKSPACE_BUSY: &str = "workspace_busy";
pub const ERR_INVALID_REQUEST: &str = "invalid_request";
pub const ERR_INVALID_EDIT: &str = "invalid_edit";
pub const ERR_PARENT_CONFLICT: &str = "parent_conflict";
pub const ERR_REQUEST_CONFLICT: &str = "request_conflict";
pub const ERR_CORRUPT_LEDGER: &str = "corrupt_ledger";
pub const ERR_EDIT_DEPENDENCY_CHANGED: &str = "edit_dependency_changed";
pub const ERR_STORAGE: &str = "storage";
pub const ERR_OWNER_UNCONFIRMED: &str = "owner_unconfirmed";

pub const EXPORT_FORMATS: &[&str] = &["fcpxml", "srt"];
const UUID_PATTERN: &str = "^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskExportFormat {
    Fcpxml,
    Srt,
    Mp4,
    Package,
}

impl TaskExportFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fcpxml => "fcpxml",
            Self::Srt => "srt",
            Self::Mp4 => "mp4",
            Self::Package => "package",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "fcpxml" => Some(Self::Fcpxml),
            "srt" => Some(Self::Srt),
            "mp4" => Some(Self::Mp4),
            "package" => Some(Self::Package),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskImportKind {
    Video,
    Sound,
    Artwork,
}

impl TaskImportKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Sound => "sound",
            Self::Artwork => "artwork",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSampleTarget {
    Source,
    Timeline,
}

impl TaskSampleTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Timeline => "timeline",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ProjectTaskAction {
    Open,
    Import {
        kind: TaskImportKind,
        path: String,
        name: Option<String>,
        compact: bool,
    },
    ViewFrames {
        target: Option<TaskSampleTarget>,
        id: Option<String>,
        frames: Option<Vec<i64>>,
        start_frame: Option<i64>,
        end_frame: Option<i64>,
        count: Option<usize>,
        cols: Option<usize>,
        compact: bool,
    },
    Transcribe {
        target: Option<TaskSampleTarget>,
        id: Option<String>,
        language: Option<String>,
        force: bool,
        words_for: Vec<usize>,
        compact: bool,
    },
    Edit {
        input: Value,
    },
    Preview {
        version: String,
        project_id: Option<Uuid>,
        retry: bool,
    },
    Export {
        format: TaskExportFormat,
        version: String,
        project_id: Option<Uuid>,
        path: Option<String>,
        overwrite: bool,
        /// Internal owner-route operation identity used only for crash/lost-
        /// response recovery of this exact export attempt. Public input never
        /// accepts this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operation_id: Option<String>,
    },
    SpeechIndexBuild {
        input: Value,
    },
    SpeechIndex {
        input: Value,
    },
    SpeechAnalyze {
        input: Value,
    },
    SpeechCandidates {
        input: Value,
    },
    ApplyPauseCandidate {
        input: Value,
    },
    SpeechReview {
        input: Value,
    },
    SpeechAudition {
        input: Value,
    },
    SpeechPreviewRetry {
        input: Value,
    },
    JobStatus {
        job_id: Uuid,
    },
    JobCancel {
        job_id: Uuid,
    },
}

impl ProjectTaskAction {
    fn supports_job(&self) -> bool {
        matches!(
            self,
            Self::Import { .. }
                | Self::Transcribe { .. }
                | Self::Edit { .. }
                | Self::Export { .. }
                | Self::SpeechIndexBuild { .. }
                | Self::SpeechAnalyze { .. }
                | Self::ApplyPauseCandidate { .. }
        )
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Import { .. } => "import",
            Self::ViewFrames { .. } => "view_frames",
            Self::Transcribe { .. } => "transcribe",
            Self::Edit { .. } => "apply_edit",
            Self::Preview { .. } => "preview",
            Self::Export { .. } => "export",
            Self::SpeechIndexBuild { .. } => "speech_index_build",
            Self::SpeechIndex { .. } => "speech_index",
            Self::SpeechAnalyze { .. } => "speech_analyze",
            Self::SpeechCandidates { .. } => "speech_candidates",
            Self::ApplyPauseCandidate { .. } => "apply_pause_candidate",
            Self::SpeechReview { .. } => "speech_review",
            Self::SpeechAudition { .. } => "speech_audition",
            Self::SpeechPreviewRetry { .. } => "speech_preview_retry",
            Self::JobStatus { .. } => "job_status",
            Self::JobCancel { .. } => "job_cancel",
        }
    }
}

/// Typed, validated tool call. `job` is only true when the server decides to
/// run an export or project task asynchronously; background tasks invoke
/// handlers with `job: false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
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
    ProjectTask {
        folder: String,
        action: ProjectTaskAction,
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
            "description": "打开或创建绑定到授权工作区目录的 Cutline 项目：首次创建/未绑定项目时扫描并同步工作区媒体（可能导入/规范化素材并生成封面/海报），已绑定项目重开时复用现有项目且不重新扫描导入原片或既有交付，需要新增素材请调用 project_task action=import；不创建剪辑版本。数据目录由服务器启动参数固定。",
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
            "description": "只读导出指定版本的时间线文本（FCPXML 1.10 或 SRT），不落盘、不创建版本。job=true 时在入队时把版本（含默认/current）固定为 revision UUID 后返回可查询任务号，后台执行同一只读导出；取消已入队任务不调用后端/不产出内容。FCPXML 仅为文本导出，不代表已在 Final Cut Pro 中导入验证。",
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
                        "description": "为 true 时在入队时固定版本 UUID 并在后台执行，立即返回任务号；用 job_status / job_cancel 查询或取消；终态 completed/failed/cancelled 及取消落盘规则遵循 job_status/job_cancel 描述"
                    }
                },
                "required": ["folder", "format"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_PROJECT_TASK,
            "description": "无 Shell 宿主的受限项目任务入口：按 action 打开项目、导入工作区内媒体、查看画面/故事板、语音转写、提交剪辑、检查/导出产物、查询/取消任务。不接收任意命令，不暴露宿主文件系统读写；import 与 export 路径必须位于已授权工作区内。apply_edit 要求显式 expected_revision（空时间线 JSON null；固定版本号或 UUID；拒绝缺失、伪 null 与 current/latest 等浮动别名），带 request_id 时必填项目真实 project_id 与稳定业务号；成功/重放/已提交后预览失败均返回顶层 commit 凭据（request_id/committed/revision_id/revision_number/replayed/preview_state），并保留 project/result/summary 与图片块；同号重放取回原提交，同号异内容拒绝；带 proof 重放时从固定原版本已有预览只读提取证明帧图片，预览不可用/超限/紧凑均给出图片块或 images_omitted+retrieval 取回说明；预览服务要求持久化状态为 playable（旧项目无记录但存在可信普通文件时按兼容逻辑推导 playable）且文件是固定 revision 目录内的普通非符号链接文件；failed/saved/pending/generating 旧文件一律拒绝读取/导出/转写；symlink/目录/特殊文件/目录外目标按 preview_missing/untrusted_preview_path 拒绝，不读取链接目标；权限/IO 错误 fail-closed 为 preview_permission_error/preview_io_error；可信预览在交给 FFmpeg/取帧/导出/转写前以非跟随打开+对象身份校验复制到私有临时文件并在结束后清理，硬链接仍属本地 revision 目录写权限信任边界。preview 默认只读查询，input.retry=true 对固定版本恢复 saved/failed/丢失预览（经 B02 worker，同 UUID 新代次），已可播放或活跃任务返回无变更/活动状态。各 action 的 input 字段见描述与 SKILL，job=true 支持 import/transcribe/apply_edit/export/speech_index_build/speech_analyze/apply_pause_candidate。export format=\"package\" 固定版本成包交付（schema cutline.export.package.v1；默认 cutline-exports/cutline-v{N}-package；包含 FCPXML 1.10、UTF-8 SRT、manifest 与媒体副本及 compatibility 报告；FCPXML 仅文件层未在 Final Cut Pro 真机验证，不是 Premiere 原生工程/.prproj；同版本同路径重发复用未修改包 reused_existing=true，改过或任意目录拒绝覆盖；单文件 MP4 只复制固定版本预览，不重新编码）。口播（K5）：apply_edit 遇到 input.schema=\"cutline.speech.v1\" 分流到既有严格口播应用层（只允许 schema/project_id/expected_revision/index_snapshot/request_id/edits；拒绝与手动帧操作混传，remove_words/restore_pause 均按索引短 ID；同号重放取回同一 commit）；speech_index_build 从固定版本已转写素材建立可校验索引；speech_index 只读分页返回短 ID 词句/缺口/接缝与恢复候选；speech_analyze 只读版本+索引生成候选与证据（默认按需采集本地音频窗口，不写版本）；speech_candidates 只读分页候选；apply_pause_candidate 只接受五字段受限候选提交；speech_review 只读风险报告（默认 top3）；speech_audition 返回 A/B 试听清单与本地相对引用；speech_preview_retry 经 B02 worker 对固定版本恢复预览且不增版。无需用户手填帧号。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": folder_property(),
                    "action": {
                        "type": "string",
                        "enum": [
                            "open",
                            "import",
                            "view_frames",
                            "transcribe",
                            "apply_edit",
                            "preview",
                            "export",
                            "speech_index_build",
                            "speech_index",
                            "speech_analyze",
                            "speech_candidates",
                            "apply_pause_candidate",
                            "speech_review",
                            "speech_audition",
                            "speech_preview_retry",
                            "job_status",
                            "job_cancel"
                        ],
                        "description": "受限动作。open 无 input；import input={kind:\"video\"|\"sound\"|\"artwork\",path,name?,compact?}；view_frames input={target?,id?,frames?,start_frame?,end_frame?,count?,cols?,compact?}；transcribe input={target?,id?,language?,force?,words_for?,compact?}；apply_edit input 为严格剪辑对象（project_id?、request_id?、expected_revision 必填且必须显式给出固定版本号/UUID 或空时间线 JSON null，拒绝 current/latest/null 字符串等浮动别名；operations、keep_segments、cut_segments、trim_silences、auto_captions、canvas、overlays、overlay_ops、captions、caption_ops、mix、cue_ops、source_gain_db、duck_music、proof、compact），带 request_id 时 project_id 必填，未知字段或混合协议字段直接 -32602 拒绝；preview input={version?,project_id?,retry?}（retry=true 经 B02 worker 对固定版本恢复 saved/failed/丢失预览；已可播/活跃任务返回无变更/活动状态）；export input={format:\"srt\"|\"fcpxml\"|\"mp4\"|\"package\",version?,project_id?,path?,overwrite?}（format=\"package\" 为固定版本成包交付：schema cutline.export.package.v1，默认目录 cutline-exports/cutline-vN-package，写入 exports/handoff.fcpxml、exports/handoff.srt、manifest.json、媒体副本及 compatibility/ 报告；返回实际 path/format/version/media/warnings/steps/targets；同版本同路径重发复用未修改包 reused_existing=true 不新建/不覆盖，改过或任意目录拒绝；FCPXML 仅文件层未在 Final Cut Pro 真机验证，不是 Premiere 原生工程/.prproj，不得标为 Pr 原生；不调用预览 worker/FFmpeg；单文件 MP4 仍只复制固定版本可播预览副本，不重新编码）；speech_index_build input={project_id?,expected_revision,index_snapshot?,language?,compact?}（expected_revision 显式 JSON null 仅用于报告空时间线；写索引侧车不增版）；speech_index input={index_snapshot,offset?,limit?(1..=50),clip_id?,compact?}（只读分页词句/缺口/joins/restore_candidates）；speech_analyze input={project_id?,expected_revision,index_snapshot,mode?:\"natural\"|\"tight\"|\"preserve_original\",audio_windows?,recording_demo_ranges?,protected_ranges?,speaker_profiles?,pause_contexts?,policy?,auto_audio?,compact?}（分析侧车不增版；省略音频窗口时从本地音频静音能量与可信转写构造证据）；speech_candidates input={project_id?,index_snapshot,analysis_id?,kind?:\"word\"|\"pause\"|\"all\",offset?,limit?(1..=100),compact?}；apply_pause_candidate input={project_id,expected_revision,index_snapshot,request_id,candidate_id}（服务端复验候选指纹、锁、音频与完整无词缺口后单次 T07 提交）；speech_review input={version,project_id?,seam_id?,offset?,limit?(1..=100),prior_review?,prior_review_fingerprint?,audio?,compact?}（固定版本只读风险报告；默认 top3，未确认/未试听分列）；speech_audition input={version,project_id?,seam_id,context_ms?(100..=30000),side?:\"a\"|\"b\",compact?}（A/B 试听清单与本地相对引用，不返回绝对路径/音频字节）；speech_preview_retry input={version,project_id?,compact?}（固定版本经 B02 worker 预览重试，不增版）；job_status/job_cancel input={job_id}。"
                    },
                    "input": {
                        "type": "object",
                        "description": "动作参数对象；省略该字段或显式 null 对 open 之外的动作无效。"
                    },
                    "job": {
                        "type": "boolean",
                        "default": false,
                        "description": "支持 import/transcribe/apply_edit/export/speech_index_build/speech_analyze/apply_pause_candidate；为 true 时在入队时固定版本/素材目标（含 export/transcribe 的 current），返回任务 UUID，用 job_status/job_cancel 查询或取消。completed 任务在 result 中保存成功信封或已提交后错误信封（result.ok=false/error.code/result.commit 如 preview_failed）；failed 任务只有 error 且 result=null；cancelled 仅在确认未提交/未发布时给出且 result/error 为 null。口播任务完成后同样读取 result.ok/error.code/commit，并以相同 request_id 重放取回同一提交。"
                    }
                },
                "required": ["folder", "action"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_JOB_STATUS,
            "description": "查询当前 MCP 服务器会话内某个任务（export_timeline 或 project_task）的状态（queued/running/completed/failed/cancelled）、时间戳、结果或结构化错误。completed 可能携带成功结果或已提交后的错误信封（result.ok=false/result.error/result.commit，如图片省略说明）；failed 携带 error.code/message 且无 result；cancelled 无 result/error；运行中已请求取消但尚未确认时保留 state=running 并附 cancel_requested=true/cancel_confirmation=\"pending_verification\"。",
            "inputSchema": {
                "type": "object",
                "properties": { "job_id": uuid_property("export_timeline(job=true) 返回的任务 UUID") },
                "required": ["job_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_JOB_CANCEL,
            "description": "取消当前 MCP 服务器会话内正在排队或运行的任务：排队任务立即 cancelled 且不调用后端；运行中仅当确认未提交/未发布时终态 cancelled，已提交编辑/已发布导出返回实际 completed 结果与 commit/版本/产物；无法在有限等待内确认时保持 state=running 并返回 cancel_requested=true/cancel_confirmation=\"pending_verification\"，不得谎报 cancelled。重复取消/已完成或失败任务不改写终态或 finished_at。",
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

fn deserialize_optional_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    match Option::<T>::deserialize(deserializer)? {
        Some(value) => Ok(Some(value)),
        None => Err(serde::de::Error::custom("可选字段不能为 null；请省略该字段")),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectTaskArgs {
    action: String,
    folder: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    input: Option<Value>,
    #[serde(default)]
    job: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskImportInput {
    kind: TaskImportKind,
    path: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    name: Option<String>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskViewFramesInput {
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    target: Option<TaskSampleTarget>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    frames: Option<Vec<i64>>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    start_frame: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    end_frame: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    count: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    cols: Option<usize>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskTranscribeInput {
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    target: Option<TaskSampleTarget>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    language: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    words_for: Vec<usize>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskPreviewInput {
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    version: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    project_id: Option<String>,
    #[serde(default)]
    retry: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskExportInput {
    format: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    version: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    project_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    path: Option<String>,
    #[serde(default)]
    overwrite: bool,
}

const EDIT_INPUT_KEYS: &[&str] = &[
    "expected_revision",
    "project_id",
    "request_id",
    "operations",
    "keep_segments",
    "cut_segments",
    "trim_silences",
    "auto_captions",
    "mix",
    "cue_ops",
    "source_gain_db",
    "duck_music",
    "canvas",
    "overlays",
    "overlay_ops",
    "captions",
    "caption_ops",
    "proof",
    "compact",
];

fn rpc_invalid_params(message: impl Into<String>) -> RpcError {
    let message: String = message.into();
    RpcError::invalid_params(redact_error_text(&message))
}

fn parse_task_input<T: for<'de> Deserialize<'de>>(input: Option<Value>, action: &str) -> Result<T, RpcError> {
    let Some(value) = input else {
        return Err(rpc_invalid_params(format!("{action} 需要 input 对象")));
    };
    if !value.is_object() {
        return Err(rpc_invalid_params(format!("{action} 的 input 必须是对象")));
    }
    serde_json::from_value(value)
        .map_err(|_| rpc_invalid_params(format!("{action} 的 input 参数无效")))
}

fn parse_optional_project_id(raw: Option<&str>) -> Result<Option<Uuid>, RpcError> {
    match raw {
        Some(raw) => Ok(Some(parse_uuid_arg(raw, "project_id")?)),
        None => Ok(None),
    }
}

fn parse_task_version(raw: Option<String>) -> Result<String, RpcError> {
    let version = raw.unwrap_or_else(|| "current".to_string());
    if version.is_empty() {
        return Err(rpc_invalid_params("version 不能为空"));
    }
    Ok(version)
}

/// K1 shallow request-identity validation at the protocol parameter layer.
/// Semantic checks that need the project snapshot (project mismatch, stale
/// parent, revision lookup, ledger conflicts) remain business errors from B01.
fn validate_edit_identity(map: &Map<String, Value>) -> Result<(), RpcError> {
    let Some(expected) = map.get("expected_revision") else {
        return Err(rpc_invalid_params(
            "apply_edit.input 缺少必填字段 expected_revision（空时间线请显式传 JSON null）",
        ));
    };
    match expected {
        Value::Null => {}
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "null" | "none" | "empty" | "current" | "latest"
                )
            {
                return Err(rpc_invalid_params(
                    "apply_edit.input.expected_revision 必须是固定的版本号、版本 UUID 或显式 JSON null；不接受空字符串、字符串 null/none/empty 或 current/latest 等浮动别名",
                ));
            }
        }
        _ => {
            return Err(rpc_invalid_params(
                "apply_edit.input.expected_revision 必须是字符串或 JSON null",
            ));
        }
    }

    let request_id = match map.get("request_id") {
        None => None,
        Some(Value::String(raw)) => {
            session::validate_request_id(raw).map_err(|_| {
                rpc_invalid_params("apply_edit.input.request_id 无效")
            })?;
            Some(raw.as_str())
        }
        Some(_) => {
            return Err(rpc_invalid_params(
                "apply_edit.input.request_id 必须是字符串",
            ));
        }
    };

    match map.get("project_id") {
        None => {
            if request_id.is_some() {
                return Err(rpc_invalid_params(
                    "apply_edit.input 带 request_id 时必须同时提供 project_id",
                ));
            }
        }
        Some(Value::String(raw)) => {
            raw.trim().parse::<Uuid>().map_err(|_| {
                rpc_invalid_params("apply_edit.input.project_id 需要有效的 UUID")
            })?;
        }
        Some(_) => {
            return Err(rpc_invalid_params(
                "apply_edit.input.project_id 必须是 UUID 字符串",
            ));
        }
    }
    Ok(())
}

fn parse_project_task(args: ProjectTaskArgs) -> Result<ToolCall, RpcError> {
    let folder = require_non_empty_folder(args.folder)?;
    let action = match args.action.as_str() {
        "open" => {
            if let Some(input) = args.input
                && input.as_object().is_none_or(|object| !object.is_empty())
            {
                return Err(rpc_invalid_params("open 不接受 input 字段（或传空对象 {}）"));
            }
            ProjectTaskAction::Open
        }
        "import" => {
            let input: TaskImportInput = parse_task_input(args.input, "import")?;
            if input.path.trim().is_empty() {
                return Err(rpc_invalid_params("import.path 不能为空"));
            }
            if input.name.as_deref().is_some_and(|name| name.trim().is_empty()) {
                return Err(rpc_invalid_params("import.name 不能只包含空白"));
            }
            ProjectTaskAction::Import {
                kind: input.kind,
                path: input.path,
                name: input.name,
                compact: input.compact,
            }
        }
        "view_frames" => {
            let input: TaskViewFramesInput = parse_task_input(args.input, "view_frames")?;
            if let Some(frames) = &input.frames
                && (frames.is_empty() || frames.len() > 8 || frames.iter().any(|&frame| frame < 0))
            {
                return Err(rpc_invalid_params("view_frames.frames 需要 1–8 个非负帧号"));
            }
            if input.start_frame.is_some_and(|frame| frame < 0) {
                return Err(rpc_invalid_params("view_frames.start_frame 不能小于 0"));
            }
            if input.end_frame.is_some_and(|frame| frame < 1) {
                return Err(rpc_invalid_params("view_frames.end_frame 必须大于 0"));
            }
            if input.count.is_some_and(|count| !(1..=25).contains(&count)) {
                return Err(rpc_invalid_params("view_frames.count 需在 1–25 之间"));
            }
            if input.cols.is_some_and(|cols| !(1..=5).contains(&cols)) {
                return Err(rpc_invalid_params("view_frames.cols 需在 1–5 之间"));
            }
            ProjectTaskAction::ViewFrames {
                target: input.target,
                id: input.id,
                frames: input.frames,
                start_frame: input.start_frame,
                end_frame: input.end_frame,
                count: input.count,
                cols: input.cols,
                compact: input.compact,
            }
        }
        "transcribe" => {
            let input: TaskTranscribeInput = parse_task_input(args.input, "transcribe")?;
            if input.words_for.len() > 256 || input.words_for.iter().any(|&id| id == 0) {
                return Err(rpc_invalid_params("transcribe.words_for 最多 256 个正整数段号"));
            }
            ProjectTaskAction::Transcribe {
                target: input.target,
                id: input.id,
                language: input.language,
                force: input.force,
                words_for: input.words_for,
                compact: input.compact,
            }
        }
        "apply_edit" => {
            let Some(Value::Object(map)) = args.input else {
                return Err(rpc_invalid_params("apply_edit 需要 input 对象"));
            };
            if map.contains_key("schema") {
                speech::validate_speech_edit_input(&Value::Object(map.clone()))?;
                return Ok(ToolCall::ProjectTask {
                    folder,
                    action: ProjectTaskAction::Edit { input: Value::Object(map) },
                    job: args.job,
                });
            }
            if map.keys().any(|key| !EDIT_INPUT_KEYS.contains(&key.as_str())) {
                return Err(rpc_invalid_params("apply_edit.input 包含未知字段"));
            }
            validate_edit_identity(&map)?;
            // Validate the edit payload schema with the exact B01 serde type so
            // protocol-level type/unknown-field errors stay `-32602` and never
            // diverge from the application layer's accepted payload shape.
            let mut probe = map.clone();
            probe.remove("project_id");
            probe.remove("request_id");
            probe.insert("expected_revision".into(), Value::Null);
            serde_json::from_value::<ApplyEditPayload>(Value::Object(probe)).map_err(|_| {
                rpc_invalid_params("apply_edit.input 参数无效")
            })?;
            ProjectTaskAction::Edit { input: Value::Object(map) }
        }
        "speech_index_build" | "speech_index" | "speech_analyze" | "speech_candidates"
        | "apply_pause_candidate" | "speech_review" | "speech_audition" | "speech_preview_retry" => {
            let action_name = args.action.as_str();
            let Some(input) = args.input else {
                return Err(rpc_invalid_params(format!("{action_name} 需要 input 对象")));
            };
            if !input.is_object() {
                return Err(rpc_invalid_params(format!("{action_name} 的 input 必须是对象")));
            }
            let action = match action_name {
                "speech_index_build" => {
                    speech::parse_speech_index_build_input(&input)?;
                    ProjectTaskAction::SpeechIndexBuild { input }
                }
                "speech_index" => {
                    speech::parse_speech_index_input(&input)?;
                    ProjectTaskAction::SpeechIndex { input }
                }
                "speech_analyze" => {
                    speech::parse_speech_analyze_input(&input)?;
                    ProjectTaskAction::SpeechAnalyze { input }
                }
                "speech_candidates" => {
                    speech::parse_speech_candidates_input(&input)?;
                    ProjectTaskAction::SpeechCandidates { input }
                }
                "apply_pause_candidate" => {
                    speech::parse_apply_pause_candidate_input(&input)?;
                    ProjectTaskAction::ApplyPauseCandidate { input }
                }
                "speech_review" => {
                    speech::parse_speech_review_input(&input)?;
                    ProjectTaskAction::SpeechReview { input }
                }
                "speech_audition" => {
                    speech::parse_speech_audition_input(&input)?;
                    ProjectTaskAction::SpeechAudition { input }
                }
                "speech_preview_retry" => {
                    speech::parse_speech_preview_retry_input(&input)?;
                    ProjectTaskAction::SpeechPreviewRetry { input }
                }
                _ => unreachable!(),
            };
            action
        }
        "preview" => {
            let input: TaskPreviewInput = parse_task_input(args.input, "preview")?;
            ProjectTaskAction::Preview {
                version: parse_task_version(input.version)?,
                project_id: parse_optional_project_id(input.project_id.as_deref())?,
                retry: input.retry,
            }
        }
        "export" => {
            let input: TaskExportInput = parse_task_input(args.input, "export")?;
            let format = TaskExportFormat::parse(&input.format)
                .ok_or_else(|| rpc_invalid_params("export.format 仅支持 \"srt\"、\"fcpxml\"、\"mp4\" 或 \"package\""))?;
            if input.path.as_deref().is_some_and(|path| path.trim().is_empty()) {
                return Err(rpc_invalid_params("export.path 不能为空"));
            }
            ProjectTaskAction::Export {
                format,
                version: parse_task_version(input.version)?,
                project_id: parse_optional_project_id(input.project_id.as_deref())?,
                path: input.path,
                overwrite: input.overwrite,
                operation_id: None,
            }
        }
        "job_status" => {
            if args.job {
                return Err(rpc_invalid_params("job_status 不接受 job 字段"));
            }
            let input: JobArgs = parse_task_input(args.input, "job_status")?;
            let job_id = parse_uuid_arg(&input.job_id, "job_id")?;
            return Ok(ToolCall::JobStatus { job_id });
        }
        "job_cancel" => {
            if args.job {
                return Err(rpc_invalid_params("job_cancel 不接受 job 字段"));
            }
            let input: JobArgs = parse_task_input(args.input, "job_cancel")?;
            let job_id = parse_uuid_arg(&input.job_id, "job_id")?;
            return Ok(ToolCall::JobCancel { job_id });
        }
        _other => {
            return Err(rpc_invalid_params("project_task 不支持该 action"));
        }
    };
    if args.job && !action.supports_job() {
        return Err(rpc_invalid_params(format!(
            "project_task action \"{}\" 不支持 job=true",
            action.as_str()
        )));
    }
    Ok(ToolCall::ProjectTask { folder, action, job: args.job })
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
        return Err(rpc_invalid_params(format!("{field} 需要有效的 UUID")));
    }
    Uuid::parse_str(raw).map_err(|_| rpc_invalid_params(format!("{field} 需要有效的 UUID")))
}

fn require_non_empty_folder(folder: String) -> Result<String, RpcError> {
    if folder.is_empty() {
        return Err(rpc_invalid_params("folder 不能为空"));
    }
    Ok(folder)
}

fn decode_args<T: for<'de> Deserialize<'de>>(arguments: &Value) -> Result<T, RpcError> {
    if !arguments.is_object() {
        return Err(rpc_invalid_params("arguments 必须是对象"));
    }
    serde_json::from_value(arguments.clone()).map_err(|_| rpc_invalid_params("参数无效"))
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
                return Err(rpc_invalid_params("detail 仅支持 \"json\""));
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
                .ok_or_else(|| rpc_invalid_params("format 仅支持 \"fcpxml\" 或 \"srt\""))?;
            let version = args.version.unwrap_or_else(|| "current".to_string());
            if version.is_empty() {
                return Err(rpc_invalid_params("version 不能为空"));
            }
            let project_id = match args.project_id.as_deref() {
                Some(raw) => Some(parse_uuid_arg(raw, "project_id")?),
                None => None,
            };
            Ok(ToolCall::ExportTimeline { folder, format, version, project_id, job: args.job })
        }
        TOOL_PROJECT_TASK => {
            let args: ProjectTaskArgs = decode_args(arguments)?;
            parse_project_task(args)
        }
        TOOL_JOB_STATUS => {
            let args: JobArgs = decode_args(arguments)?;
            Ok(ToolCall::JobStatus { job_id: parse_uuid_arg(&args.job_id, "job_id")? })
        }
        TOOL_JOB_CANCEL => {
            let args: JobArgs = decode_args(arguments)?;
            Ok(ToolCall::JobCancel { job_id: parse_uuid_arg(&args.job_id, "job_id")? })
        }
        _other => Err(rpc_invalid_params("未知工具")),
    }
}

const ERROR_REDACTED_PATH: &str = "<redacted-path>";
const ERROR_REDACTED_VALUE: &str = "<redacted>";

fn error_path_delimiter_char(ch: char) -> bool {
    // Spaces and Chinese commas are valid path characters (workspace/media
    // names in this application commonly contain them); consume the whole
    // path until a hard delimiter.
    matches!(
        ch,
        ';' | ')'
            | ']'
            | '}'
            | '>'
            | '"'
            | '\''
            | '|'
            | '<'
            | '`'
            | '\n'
            | '\r'
            | '；'
            | '。'
            | '：'
            | '、'
            | '！'
            | '？'
            | '（'
            | '【'
            | '】'
            | '《'
            | '》'
            | '“'
            | '”'
            | '‘'
            | '’'
    )
}

fn error_path_can_start(input: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    let Some(previous) = input[..index].chars().next_back() else {
        return true;
    };
    if previous.is_ascii_alphanumeric() || matches!(previous, '_' | '-' | '.' | '/') {
        return false;
    }
    true
}

fn consume_error_path(input: &str, start: usize) -> usize {
    let mut end = start;
    while end < input.len() {
        let ch = input[end..].chars().next().expect("char at path index");
        if error_path_delimiter_char(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    end
}

fn error_env_name_is_sensitive(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("CUTLINE_")
        && (upper.contains("TOKEN")
            || upper.contains("SECRET")
            || upper.contains("PASSWORD")
            || upper.contains("KEY"))
    {
        return true;
    }
    if upper.split('_').any(|segment| {
        matches!(
            segment,
            "TOKEN" | "SECRET" | "PASSWORD" | "PASSWD" | "CREDENTIAL" | "CREDENTIALS"
        )
    }) {
        return true;
    }
    upper.ends_with("_API_KEY")
        || upper.ends_with("_ACCESS_KEY")
        || upper.ends_with("_SECRET_KEY")
        || upper.ends_with("_PRIVATE_KEY")
        || upper.ends_with("_SIGNING_KEY")
        || matches!(
            upper.as_str(),
            "API_KEY" | "ACCESS_KEY" | "SECRET_KEY" | "PRIVATE_KEY" | "OPENAI_API_KEY"
        )
}

fn error_sensitive_env_values() -> Vec<String> {
    let mut values = Vec::new();
    // `std::env::vars()` unwraps both the name and value into `String` and
    // panics on any non-Unicode environment variable. Use `vars_os()` and
    // skip non-UTF-8 names/values entirely; never log or panic on them.
    for (name, value) in std::env::vars_os() {
        let Some(name) = name.to_str() else {
            continue;
        };
        if !error_env_name_is_sensitive(name) {
            continue;
        }
        let Some(value) = value.to_str() else {
            continue;
        };
        let trimmed = value.trim();
        if trimmed.len() >= 4 && trimmed.len() <= 4096 {
            values.push(trimmed.to_string());
        }
    }
    values.sort_by(|left, right| right.len().cmp(&left.len()));
    values.dedup();
    values
}

fn redact_error_env_values(input: &str) -> String {
    let mut out = input.to_string();
    for secret in error_sensitive_env_values() {
        if out.contains(&secret) {
            out = out.replace(&secret, ERROR_REDACTED_VALUE);
        }
    }
    out
}

fn error_is_url_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '/' | '?'
                | '#'
                | '"'
                | '\''
                | ')'
                | ']'
                | '}'
                | '>'
                | ','
                | ';'
                | '|'
                | '<'
                | '`'
                | '，'
                | '。'
                | '；'
                | '：'
                | '、'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn redact_error_urls(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index + 3 <= bytes.len() {
        if &bytes[index..index + 3] != b"://" {
            index += 1;
            continue;
        }
        // Locate the scheme immediately before ://.
        let mut scheme_start = index;
        while scheme_start > 0 {
            let byte = bytes[scheme_start - 1];
            if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.') {
                scheme_start -= 1;
            } else {
                break;
            }
        }
        if scheme_start == index {
            index += 3;
            continue;
        }
        let scheme = &input[scheme_start..index];
        if scheme.eq_ignore_ascii_case("file") {
            let mut end = index + 3;
            while end < input.len() {
                let ch = input[end..].chars().next().expect("char in url");
                if error_is_url_delimiter(ch) {
                    break;
                }
                end += ch.len_utf8();
            }
            out.push_str(&input[cursor..scheme_start]);
            out.push_str(ERROR_REDACTED_PATH);
            cursor = end;
            index = end;
            continue;
        }
        // Authority ends at the first path/query/fragment/separator char.
        let authority_start = index + 3;
        let mut end = authority_start;
        let mut last_at = None;
        while end < input.len() {
            let ch = input[end..].chars().next().expect("char in url authority");
            if error_is_url_delimiter(ch) && ch != ']' {
                break;
            }
            if ch == '@' {
                last_at = Some(end);
            }
            end += ch.len_utf8();
        }
        if last_at.is_some_and(|at| at > authority_start) {
            // Credentialed URL: remove the whole URL (scheme, userinfo, host,
            // path/query/fragment) so no username/password/host fragment remains.
            let mut full_end = index + 3;
            while full_end < input.len() {
                let ch = input[full_end..].chars().next().expect("char in full url");
                if ch.is_whitespace()
                    || matches!(
                        ch,
                        '"' | '\''
                            | '`'
                            | ')'
                            | '}'
                            | '>'
                            | '<'
                            | '|'
                            | ','
                            | ';'
                            | '，'
                            | '。'
                            | '；'
                            | '：'
                            | '、'
                            | '！'
                            | '？'
                            | '（'
                            | '【'
                            | '】'
                            | '《'
                            | '》'
                            | '“'
                            | '”'
                            | '‘'
                            | '’'
                    )
                {
                    break;
                }
                full_end += ch.len_utf8();
            }
            out.push_str(&input[cursor..scheme_start]);
            out.push_str(ERROR_REDACTED_VALUE);
            cursor = full_end;
            index = full_end;
            continue;
        }
        index += 3;
    }
    out.push_str(&input[cursor..]);
    out
}

fn redact_error_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if error_path_can_start(input, index) {
            let byte = bytes[index];
            let mut path_end = None;
            // Windows drive path (C:\... or C:/...), including adjacent Chinese.
            if byte.is_ascii_alphabetic()
                && index + 2 < bytes.len()
                && bytes[index + 1] == b':'
                && matches!(bytes[index + 2], b'\\' | b'/')
            {
                let end = consume_error_path(input, index);
                if end > index + 2 {
                    path_end = Some(end);
                }
            } else if byte == b'/' {
                // Skip the :// slash in URL schemes; relative paths have a
                // path-character before '/', so they never enter this branch.
                let url_scheme_slash = index >= 1 && bytes[index - 1] == b':';
                if !url_scheme_slash && index + 1 < bytes.len() {
                    let next = input[index + 1..]
                        .chars()
                        .next()
                        .expect("char after slash");
                    if !error_path_delimiter_char(next) {
                        let end = consume_error_path(input, index);
                        if end > index + 1 {
                            path_end = Some(end);
                        }
                    }
                }
            } else if byte == b'\\' {
                // UNC (\\server\share) and Windows rooted single backslash
                // (\Users\...) forms.
                if index + 1 < bytes.len() {
                    let next = input[index + 1..]
                        .chars()
                        .next()
                        .expect("char after backslash");
                    if !error_path_delimiter_char(next) {
                        let end = consume_error_path(input, index);
                        if end > index + 1 {
                            path_end = Some(end);
                        }
                    }
                }
            }
            if let Some(end) = path_end {
                out.push_str(&input[cursor..index]);
                out.push_str(ERROR_REDACTED_PATH);
                cursor = end;
                index = end;
                continue;
            }
        }
        let ch = input[index..].chars().next().expect("char in error text");
        index += ch.len_utf8();
    }
    out.push_str(&input[cursor..]);
    out
}

fn is_error_label_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')
}

fn error_sensitive_label(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-')
        .collect();
    if compact.is_empty() {
        return false;
    }
    let exact = [
        "authorization",
        "proxyauthorization",
        "cookie",
        "setcookie",
        "bearer",
        "basic",
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "credential",
        "credentials",
        "apikey",
        "apikeyheader",
        "accesskey",
        "privatekey",
        "secretkey",
        "sessionkey",
        "signingkey",
        "key",
    ];
    if exact.contains(&compact.as_str()) {
        return true;
    }
    for marker in [
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "authorization",
        "cookie",
        "apikey",
        "accesskey",
        "privatekey",
        "secretkey",
        "sessionkey",
        "signingkey",
    ] {
        if compact.contains(marker) {
            return true;
        }
    }
    false
}

fn error_skip_after_label(input: &str, start: usize) -> (usize, bool) {
    let mut pos = start;
    let mut quoted = false;
    while pos < input.len() {
        let ch = input[pos..].chars().next().expect("char after label");
        if ch.is_whitespace() || matches!(ch, ':' | '=') {
            pos += ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            pos += ch.len_utf8();
            if pos < input.len() {
                let next = input[pos..].chars().next().expect("char after backslash");
                if matches!(next, '"' | '\'' | '\\') {
                    if matches!(next, '"' | '\'') {
                        quoted = true;
                    }
                    pos += next.len_utf8();
                }
            }
            continue;
        }
        if matches!(ch, '"' | '\'') {
            quoted = true;
            pos += ch.len_utf8();
            continue;
        }
        break;
    }
    (pos, quoted)
}

fn redact_error_labeled_values(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < input.len() {
        let ch = input[index..].chars().next().expect("char in labeled scan");
        let token_starts = is_error_label_char(ch)
            && (index == 0
                || !input[..index]
                    .chars()
                    .next_back()
                    .is_some_and(is_error_label_char));
        if !token_starts {
            index += ch.len_utf8();
            continue;
        }
        let start = index;
        while index < input.len() {
            let current = input[index..].chars().next().expect("char in label token");
            if !is_error_label_char(current) {
                break;
            }
            index += current.len_utf8();
        }
        let label_end = index;
        let token = &input[start..label_end];
        if !error_sensitive_label(token) {
            continue;
        }
        let (value_start, quoted) = error_skip_after_label(input, label_end);
        if value_start >= input.len() {
            continue;
        }
        let first = input[value_start..].chars().next().expect("value start char");
        if matches!(
            first,
            ':' | '='
                | ','
                | ';'
                | ')'
                | ']'
                | '}'
                | '>'
                | '<'
                | '|'
                | '`'
        ) {
            continue;
        }
        let compact: String = token
            .to_ascii_lowercase()
            .chars()
            .filter(|ch| *ch != '_' && *ch != '-')
            .collect();
        let cookie_label = compact.contains("cookie");
        let mut value_end = value_start;
        if cookie_label {
            // Cookie / Set-Cookie headers can contain multiple `; key=value`
            // pairs. Consume the whole header remainder up to a newline or a
            // Chinese sentence separator so later pairs cannot leak.
            while value_end < input.len() {
                let current = input[value_end..].chars().next().expect("cookie value");
                if matches!(current, '\n' | '\r' | '；' | '。' | '！' | '？') {
                    break;
                }
                value_end += current.len_utf8();
            }
        } else if quoted {
            while value_end < input.len() {
                let current = input[value_end..].chars().next().expect("quoted value");
                if matches!(current, '"' | '\'' | '\\') {
                    break;
                }
                value_end += current.len_utf8();
            }
        } else {
            while value_end < input.len() {
                let current = input[value_end..].chars().next().expect("unquoted value");
                if current.is_whitespace()
                    || matches!(
                        current,
                        ',' | ';'
                            | ')'
                            | ']'
                            | '}'
                            | '>'
                            | '<'
                            | '|'
                            | '`'
                            | '"'
                            | '\''
                            | '&'
                            | '，'
                            | '。'
                            | '；'
                            | '：'
                            | '、'
                    )
                {
                    break;
                }
                value_end += current.len_utf8();
            }
        }
        if value_end == value_start {
            continue;
        }
        let mut consume_end = value_end;
        if !cookie_label && !quoted {
            let value = &input[value_start..value_end];
            if value.eq_ignore_ascii_case("bearer") || value.eq_ignore_ascii_case("basic") {
                let mut next_pos = value_end;
                while next_pos < input.len() {
                    let current = input[next_pos..].chars().next().expect("space after scheme");
                    if current.is_whitespace() {
                        next_pos += current.len_utf8();
                    } else {
                        break;
                    }
                }
                let next_start = next_pos;
                while next_pos < input.len() {
                    let current = input[next_pos..].chars().next().expect("bearer value");
                    if current.is_whitespace()
                        || matches!(
                            current,
                            ',' | ';'
                                | ')'
                                | ']'
                                | '}'
                                | '>'
                                | '<'
                                | '|'
                                | '`'
                                | '"'
                                | '\''
                                | '&'
                        )
                    {
                        break;
                    }
                    next_pos += current.len_utf8();
                }
                if next_pos > next_start {
                    consume_end = next_pos;
                }
            }
        }
        out.push_str(&input[cursor..value_start]);
        out.push_str(ERROR_REDACTED_VALUE);
        cursor = consume_end;
        index = consume_end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn error_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+' | b'=')
}

fn error_looks_like_uuid(token: &str) -> bool {
    if token.len() != 36 {
        return false;
    }
    let bytes = token.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn error_token_looks_sensitive(token: &str, allow_long_random: bool) -> bool {
    if token.len() < 4 || error_looks_like_uuid(token) {
        return false;
    }
    if token.starts_with('<') && token.ends_with('>') {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("xoxb-")
        || lower.starts_with("xoxp-")
        || lower.starts_with("akia")
        || (lower.starts_with("eyj") && token.len() >= 24)
    {
        return true;
    }
    let marker = [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "api-key",
        "apikey",
        "credential",
        "authorization",
        "bearer",
        "cookie",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if marker && (token.len() >= 8 || token.bytes().any(|byte| byte.is_ascii_digit())) {
        return true;
    }
    if allow_long_random && token.len() >= 32 {
        let has_letter = token.bytes().any(|byte| byte.is_ascii_alphabetic());
        let has_digit = token.bytes().any(|byte| byte.is_ascii_digit());
        if has_letter && has_digit {
            return true;
        }
    }
    false
}

fn redact_error_token_heuristics(input: &str, allow_long_random: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if error_token_char(bytes[index]) {
            let start = index;
            while index < bytes.len() && error_token_char(bytes[index]) {
                index += 1;
            }
            let token = &input[start..index];
            if error_token_looks_sensitive(token, allow_long_random) {
                out.push_str(&input[cursor..start]);
                out.push_str(ERROR_REDACTED_VALUE);
                cursor = index;
            }
        } else {
            let ch = input[index..].chars().next().expect("char in token scan");
            index += ch.len_utf8();
        }
    }
    out.push_str(&input[cursor..]);
    out
}

/// Generic recursive text redaction used by every MCP tool error response.
/// It removes absolute Unix/Windows/UNC/rooted-backslash paths (including
/// backtick/Chinese-adjacent forms), URL userinfo credentials (including
/// unencoded '@' in passwords), labeled/header/env-style secrets, configured
/// environment secret values, and long random hex/base64-like tokens while
/// preserving error codes, relative paths, UUIDs and retry fields.
fn redact_error_text_with_options(input: &str, allow_long_random: bool) -> String {
    let env_redacted = redact_error_env_values(input);
    let urls = redact_error_urls(&env_redacted);
    let paths = redact_error_paths(&urls);
    let labeled = redact_error_labeled_values(&paths);
    redact_error_token_heuristics(&labeled, allow_long_random)
}

fn redact_error_text(input: &str) -> String {
    redact_error_text_with_options(input, true)
}

fn error_key_preserves_long_tokens(key: &str) -> bool {
    matches!(
        key,
        "code"
            | "action"
            | "tool"
            | "kind"
            | "format"
            | "preview_state"
            | "reason"
            | "relative_path"
            | "preview_path"
            | "request_id"
            | "revision_id"
            | "revision_number"
            | "job_id"
            | "task_id"
            | "id"
            | "version"
            | "path"
    )
}

fn redact_error_secret_json(value: Value) -> Value {
    match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => {
            Value::String(ERROR_REDACTED_VALUE.to_string())
        }
        Value::Null => Value::Null,
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(redact_error_secret_json)
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                let mut safe_key = redact_error_text(&key);
                if out.contains_key(&safe_key) {
                    let mut suffix = 2usize;
                    loop {
                        let candidate = format!("{safe_key}#{suffix}");
                        if !out.contains_key(&candidate) {
                            safe_key = candidate;
                            break;
                        }
                        suffix += 1;
                    }
                }
                out.insert(safe_key, redact_error_secret_json(item));
            }
            Value::Object(out)
        }
    }
}

fn redact_error_json(value: Value, parent_key: Option<&str>) -> Value {
    if parent_key.is_some_and(error_sensitive_label) {
        return redact_error_secret_json(value);
    }
    match value {
        Value::String(text) => {
            let allow_long = !parent_key.is_some_and(error_key_preserves_long_tokens);
            Value::String(redact_error_text_with_options(&text, allow_long))
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| redact_error_json(item, None))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let mut safe_key = redact_error_text(&key);
                if out.contains_key(&safe_key) {
                    let mut suffix = 2usize;
                    loop {
                        let candidate = format!("{safe_key}#{suffix}");
                        if !out.contains_key(&candidate) {
                            safe_key = candidate;
                            break;
                        }
                        suffix += 1;
                    }
                }
                let safe_value = redact_error_json(value, Some(&key));
                out.insert(safe_key, safe_value);
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Map a wire error code back to a stable `'static` code without leaking
/// arbitrary text supplied by a remote owner endpoint.
pub(crate) fn static_tool_error_code(code: &str) -> &'static str {
    match code {
        ERR_JOB_NOT_FOUND => ERR_JOB_NOT_FOUND,
        ERR_JOB_LIMIT_EXCEEDED => ERR_JOB_LIMIT_EXCEEDED,
        ERR_REVISION_NOT_FOUND => ERR_REVISION_NOT_FOUND,
        ERR_RESULT_TOO_LARGE => ERR_RESULT_TOO_LARGE,
        ERR_CANCELLED => ERR_CANCELLED,
        ERR_INTERNAL => ERR_INTERNAL,
        ERR_ACTION_FAILED => ERR_ACTION_FAILED,
        ERR_UNAUTHORIZED_PATH => ERR_UNAUTHORIZED_PATH,
        ERR_OUTPUT_EXISTS => ERR_OUTPUT_EXISTS,
        ERR_OUTPUT_CONFLICT => ERR_OUTPUT_CONFLICT,
        "invalid_options" => "invalid_options",
        "invalid_manifest" => "invalid_manifest",
        "source_missing" => "source_missing",
        "source_not_regular" => "source_not_regular",
        "source_changed" => "source_changed",
        "source_io" => "source_io",
        "invalid_export" => "invalid_export",
        "invalid_target" => "invalid_target",
        "parent_missing" => "parent_missing",
        "parent_not_directory" => "parent_not_directory",
        "target_busy" => "target_busy",
        "target_unsafe" => "target_unsafe",
        "disk_full" => "disk_full",
        "copy_interrupted" => "copy_interrupted",
        "verification_failed" => "verification_failed",
        "permission_denied" => "permission_denied",
        ERR_PREVIEW_UNAVAILABLE => ERR_PREVIEW_UNAVAILABLE,
        ERR_PREVIEW_FAILED => ERR_PREVIEW_FAILED,
        ERR_WORKSPACE_BUSY => ERR_WORKSPACE_BUSY,
        ERR_INVALID_REQUEST => ERR_INVALID_REQUEST,
        ERR_INVALID_EDIT => ERR_INVALID_EDIT,
        ERR_PARENT_CONFLICT => ERR_PARENT_CONFLICT,
        ERR_REQUEST_CONFLICT => ERR_REQUEST_CONFLICT,
        ERR_CORRUPT_LEDGER => ERR_CORRUPT_LEDGER,
        ERR_EDIT_DEPENDENCY_CHANGED => ERR_EDIT_DEPENDENCY_CHANGED,
        ERR_STORAGE => ERR_STORAGE,
        ERR_OWNER_UNCONFIRMED => ERR_OWNER_UNCONFIRMED,
        locate::ERR_INVALID_ARGUMENTS => locate::ERR_INVALID_ARGUMENTS,
        locate::ERR_UNAUTHORIZED_DIRECTORY => locate::ERR_UNAUTHORIZED_DIRECTORY,
        locate::ERR_PROJECT_NOT_FOUND => locate::ERR_PROJECT_NOT_FOUND,
        locate::ERR_PROJECT_MISMATCH => locate::ERR_PROJECT_MISMATCH,
        locate::ERR_STORE_LOCKED => locate::ERR_STORE_LOCKED,
        locate::ERR_STORE_OPEN => locate::ERR_STORE_OPEN,
        locate::ERR_WORKSPACE_SYNC => locate::ERR_WORKSPACE_SYNC,
        locate::ERR_WORKSPACE_STALE => locate::ERR_WORKSPACE_STALE,
        locate::ERR_WORKSPACE_LEASE => locate::ERR_WORKSPACE_LEASE,
        locate::ERR_ENDPOINT_UNSAFE => locate::ERR_ENDPOINT_UNSAFE,
        locate::ERR_ENDPOINT_BUSY => locate::ERR_ENDPOINT_BUSY,
        locate::ERR_ENDPOINT_PATH_TOO_LONG => locate::ERR_ENDPOINT_PATH_TOO_LONG,
        locate::ERR_SERVER_UNAVAILABLE => locate::ERR_SERVER_UNAVAILABLE,
        locate::ERR_TIMEOUT => locate::ERR_TIMEOUT,
        locate::ERR_DISCONNECTED => locate::ERR_DISCONNECTED,
        locate::ERR_PROTOCOL_ERROR => locate::ERR_PROTOCOL_ERROR,
        locate::ERR_DATA_DIR_UNAVAILABLE => locate::ERR_DATA_DIR_UNAVAILABLE,
        locate::ERR_UNSUPPORTED_PLATFORM => locate::ERR_UNSUPPORTED_PLATFORM,
        locate::ERR_IO => locate::ERR_IO,
        locate::ERR_OWNER => locate::ERR_OWNER,
        "protocol_version_mismatch" => crate::session::transport::owner::ERR_PROTOCOL_VERSION_MISMATCH,
        "data_dir_mismatch" => crate::session::transport::owner::ERR_DATA_DIR_MISMATCH,
        "owner_identity_mismatch" => crate::session::transport::owner::ERR_OWNER_IDENTITY_MISMATCH,
        "owner_busy" => crate::session::transport::owner::ERR_OWNER_BUSY,
        "owner_shutdown" => crate::session::transport::owner::ERR_OWNER_SHUTDOWN,
        "owner_unavailable" => crate::session::transport::owner::ERR_OWNER_UNAVAILABLE,
        "owner_timeout" => crate::session::transport::owner::ERR_OWNER_TIMEOUT,
        "response_too_large" => "response_too_large",
        "line_too_large" => "line_too_large",
        "unknown_method" => "unknown_method",
        "invalid_snapshot" => "invalid_snapshot",
        "invalid_timing" => "invalid_timing",
        "unknown_snapshot" => "unknown_snapshot",
        "snapshot_conflict" => "snapshot_conflict",
        "asset_mapping_missing" => "asset_mapping_missing",
        "asset_mapping_invalid" => "asset_mapping_invalid",
        "stale_revision" => "stale_revision",
        "stale_snapshot" => "stale_snapshot",
        "locked_region" => "locked_region",
        "conflict" => "conflict",
        "corrupt_record" => "corrupt_record",
        "invalid_plan" => "invalid_plan",
        "seam_not_found" => "seam_not_found",
        "parent_revision_missing" => "parent_revision_missing",
        "corrupt_protection" => "corrupt_protection",
        "audition_no_audio" => "audition_no_audio",
        "audition_media_missing" => "audition_media_missing",
        "trial_not_high_risk" => "trial_not_high_risk",
        "trial_scope_rejected" => "trial_scope_rejected",
        "trial_no_margin" => "trial_no_margin",
        "trial_not_restorable" => "trial_not_restorable",
        "trial_budget_exhausted" => "trial_budget_exhausted",
        _ => locate::ERR_OWNER,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
    pub retryable: Option<bool>,
    pub details: Option<Value>,
    pub extra: Option<Map<String, Value>>,
    pub authoritative: bool,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self {
            code,
            message: redact_error_text(&message),
            retryable: None,
            details: None,
            extra: None,
            authoritative: false,
        }
    }

    pub fn cancelled() -> Self {
        Self::new(ERR_CANCELLED, "请求已取消")
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Mark an error as an authoritative outcome of the request (for example
    /// a durable-ledger/recovery error or a terminal explicit business error).
    /// Async job bookkeeping must never rewrite such an error into a later
    /// cancellation.
    pub fn with_authoritative(mut self) -> Self {
        self.authoritative = true;
        self
    }

    pub fn with_extra_field(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra
            .get_or_insert_with(Map::new)
            .insert(key.into(), value);
        self
    }

    pub fn with_extra_map(mut self, extra: Map<String, Value>) -> Self {
        let target = self.extra.get_or_insert_with(Map::new);
        for (key, value) in extra {
            target.insert(key, value);
        }
        self
    }

    /// Whether this business error still carries a durable commit credential
    /// (for example a post-commit preview failure). Async jobs preserve this
    /// structured envelope instead of reducing it to a code/message pair.
    pub fn has_commit_extra(&self) -> bool {
        self.extra
            .as_ref()
            .is_some_and(|extra| extra.contains_key("commit"))
    }

    pub fn envelope(&self) -> Value {
        let mut error = Map::new();
        error.insert("code".into(), json!(self.code));
        error.insert("message".into(), json!(redact_error_text(&self.message)));
        if let Some(retryable) = self.retryable {
            error.insert("retryable".into(), json!(retryable));
        }
        if let Some(details) = &self.details {
            error.insert("details".into(), redact_error_json(details.clone(), None));
        }
        let mut root = Map::new();
        root.insert("ok".into(), json!(false));
        root.insert("error".into(), Value::Object(error));
        if let Some(extra) = &self.extra {
            for (key, value) in extra {
                if key != "ok" && key != "error" {
                    let safe_key = redact_error_text(key);
                    root.insert(safe_key, redact_error_json(value.clone(), Some(key)));
                }
            }
        }
        Value::Object(root)
    }
}

impl From<ApplicationError> for ToolError {
    fn from(error: ApplicationError) -> Self {
        Self::new(error.code, error.message)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ToolError {}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send + 'a>>;
pub type PrepareJobFuture<'a> = Pin<Box<dyn Future<Output = Result<ToolCall, ToolError>> + Send + 'a>>;

/// Pluggable tool executor. Production uses [`ApplicationHandler`]; tests can
/// inject a controlled handler without exposing any backdoor in the CLI binary.
pub trait ToolHandler: Send + Sync {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a>;

    /// Resolve and pin execution-time selectors (for example a queued
    /// `current` export revision) before an async job is queued. The default
    /// leaves injected test handlers unchanged; production handlers pin a
    /// fixed revision UUID so a later cursor move cannot redirect the job.
    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        let _ = cancel;
        Box::pin(async move { Ok(call) })
    }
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

/// Snapshot of the per-project commit journal files. Together with the project
/// revision list this tells the edit cancellation wrapper whether a commit has
/// already started (pending journal written) or completed before dropping a
/// cancelled edit future.
fn commit_journal_snapshot(workspace_dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let journal_dir = workspace_dir.join(session::COMMIT_JOURNAL_DIR);
    let mut snapshot = BTreeMap::new();
    let Ok(entries) = fs::read_dir(&journal_dir) else {
        return snapshot;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Ok(bytes) = fs::read(entry.path()) {
            snapshot.insert(name, bytes);
        }
    }
    snapshot
}

fn edit_commit_started_or_committed(
    before: &Project,
    after: &Project,
    before_journal: &BTreeMap<String, Vec<u8>>,
    after_journal: &BTreeMap<String, Vec<u8>>,
) -> bool {
    if after.current != before.current
        || after.revisions.len() != before.revisions.len()
        || !after
            .revisions
            .iter()
            .all(|revision| before.revisions.iter().any(|old| old.id == revision.id))
    {
        return true;
    }
    after_journal != before_journal
}

fn import_side_effects_committed(before: &Project, after: &Project) -> bool {
    after.assets.iter().any(|asset| !before.assets.iter().any(|old| old.id == asset.id))
        || after.sounds.iter().any(|sound| !before.sounds.iter().any(|old| old.id == sound.id))
        || after
            .artwork
            .iter()
            .any(|item| !before.artwork.iter().any(|old| old.id == item.id))
}

/// Resolve a transcribe target exactly like the legacy source/timeline helper
/// so queued jobs can pin an explicit revision/asset UUID and direct handlers
/// never fall back to a floating current cursor.
fn resolve_transcribe_target(
    project: &Project,
    target: Option<TaskSampleTarget>,
    raw_id: Option<&str>,
) -> Option<(bool, Uuid)> {
    let hint = raw_id.map(str::trim).filter(|value| !value.is_empty());
    let choose_timeline = match target {
        Some(TaskSampleTarget::Timeline) => true,
        Some(TaskSampleTarget::Source) => false,
        None => match hint {
            Some(raw)
                if matches!(raw.to_ascii_lowercase().as_str(), "current" | "latest")
                    || raw.starts_with('v')
                    || raw.starts_with('V')
                    || raw.starts_with('r') =>
            {
                true
            }
            Some(_) => false,
            None => project.current.is_some(),
        },
    };
    if choose_timeline {
        let id = match hint {
            Some(raw) => project.resolve_revision_id(raw).ok()?,
            None => project.current?,
        };
        Some((true, id))
    } else {
        let id = match hint {
            Some(raw) => project.resolve_asset_id(raw).ok()?,
            None => project.assets.first()?.id,
        };
        Some((false, id))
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

fn task_envelope(
    action: &str,
    project: &ProjectSummary,
    data_dir: &Path,
    summary: &str,
    result: Value,
    images: Vec<Value>,
) -> Value {
    let envelope = json!({
        "ok": true,
        "command": "project.task",
        "action": action,
        "project": project,
        "data_dir": data_dir,
        "summary": summary,
        "result": result,
    });
    if images.is_empty() {
        return envelope;
    }
    let mut blocks = vec![json!({ "type": "text", "text": envelope.to_string() })];
    blocks.extend(images);
    json!({ "__cutline_mcp_content": blocks })
}

const EXPORT_ATTEMPT_PREFIX: &str = ".export-attempt-";
const EXPORT_ATTEMPT_VERSION: u32 = 1;
const EXPORT_ATTEMPT_TTL: Duration = Duration::from_secs(3600);
const MAX_EXPORT_ATTEMPT_MARKER_BYTES: u64 = 1024 * 1024;
const MAX_EXPORT_LEDGER_BYTES: u64 = 4 * 1024 * 1024;
const EXPORT_ATTEMPT_MARKER_KEYS: [&str; 11] = [
    "version",
    "operation_id",
    "project_id",
    "relative_path",
    "format",
    "revision_id",
    "revision_number",
    "overwrite",
    "bytes",
    "sha256",
    "state",
];

fn valid_export_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw.bytes().all(|byte| {
            byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
        })
}

fn valid_export_operation_id(operation_id: &str) -> bool {
    !operation_id.is_empty()
        && operation_id.len() <= 128
        && operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn export_attempt_path(project_dir: &Path, operation_id: &str) -> Option<PathBuf> {
    valid_export_operation_id(operation_id).then(|| {
        project_dir.join(format!("{EXPORT_ATTEMPT_PREFIX}{operation_id}.json"))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExportMarkerIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn export_marker_file_identity(metadata: &fs::Metadata) -> Option<ExportMarkerIdentity> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;
    Some(ExportMarkerIdentity {
        #[cfg(unix)]
        dev: metadata.dev(),
        #[cfg(unix)]
        ino: metadata.ino(),
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn write_export_attempt_file(path: &Path, record: &Value) -> Result<(), ToolError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|_| ToolError::new(ERR_ACTION_FAILED, "无法记录导出尝试状态"))?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(ToolError::new(
                ERR_CORRUPT_LEDGER,
                "导出尝试记录路径不是普通文件，拒绝覆盖且不跟随",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出尝试记录路径",
            ));
        }
    }
    let temp = path.with_file_name(format!(
        "{EXPORT_ATTEMPT_PREFIX}tmp-{}",
        Uuid::new_v4()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(0o400000); // O_NOFOLLOW
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(0x0100); // O_NOFOLLOW
    }
    let mut file = match options.open(&temp) {
        Ok(file) => file,
        Err(_) => {
            return Err(ToolError::new(ERR_ACTION_FAILED, "无法写入导出尝试状态"));
        }
    };
    if file.write_all(&bytes).is_err() || file.sync_all().is_err() {
        drop(file);
        let _ = fs::remove_file(&temp);
        return Err(ToolError::new(ERR_ACTION_FAILED, "无法写入导出尝试状态"));
    }
    drop(file);
    if let Err(_) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(ToolError::new(ERR_ACTION_FAILED, "无法提交导出尝试状态"));
    }
    Ok(())
}

fn is_canonical_hyphenated_uuid(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    Uuid::parse_str(raw).is_ok()
}

fn is_own_export_attempt_cleanup_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(EXPORT_ATTEMPT_PREFIX) else {
        return false;
    };
    if let Some(uuid) = rest.strip_prefix("tmp-") {
        return is_canonical_hyphenated_uuid(uuid);
    }
    let Some(stem) = rest.strip_suffix(".json") else {
        return false;
    };
    is_canonical_hyphenated_uuid(stem)
}

fn remove_stale_export_attempt_if_same_identity(
    path: &Path,
    expected_identity: ExportMarkerIdentity,
) -> bool {
    let Ok(current) = fs::symlink_metadata(path) else {
        return false;
    };
    if !current.file_type().is_file()
        || export_marker_file_identity(&current) != Some(expected_identity)
    {
        return false;
    }
    fs::remove_file(path).is_ok()
}

fn cleanup_stale_export_attempts(project_dir: &Path) {
    let Ok(entries) = fs::read_dir(project_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_own_export_attempt_cleanup_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(link_metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !link_metadata.file_type().is_file() {
            continue;
        }
        let Ok(file) = open_preview_no_follow(&path) else {
            continue;
        };
        let Ok(opened_metadata) = file.metadata() else {
            continue;
        };
        if !opened_metadata.file_type().is_file()
            || opened_metadata.len() > MAX_EXPORT_ATTEMPT_MARKER_BYTES
        {
            continue;
        }
        let (Some(link_identity), Some(opened_identity)) = (
            export_marker_file_identity(&link_metadata),
            export_marker_file_identity(&opened_metadata),
        ) else {
            continue;
        };
        if link_identity != opened_identity {
            continue;
        }
        let stale = opened_metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|elapsed| elapsed > EXPORT_ATTEMPT_TTL);
        if !stale {
            continue;
        }
        // Keep the opened inode alive through the path recheck. An unlinked
        // marker's inode number can otherwise be reused by its replacement.
        let _ = remove_stale_export_attempt_if_same_identity(&path, opened_identity);
        drop(file);
    }
}

struct ExportAttemptMarker {
    path: PathBuf,
    record: Value,
    cleanup_on_drop: bool,
    identity: Option<ExportMarkerIdentity>,
}

impl ExportAttemptMarker {
    fn prepare(project_dir: &Path, record: Value) -> Result<Self, ToolError> {
        let operation_id = record["operation_id"].as_str().unwrap_or_default();
        let path = export_attempt_path(project_dir, operation_id)
            .ok_or_else(|| ToolError::new(ERR_ACTION_FAILED, "导出尝试身份无效"))?;
        cleanup_stale_export_attempts(project_dir);
        write_export_attempt_file(&path, &record)?;
        let identity = fs::symlink_metadata(&path)
            .ok()
            .and_then(|metadata| export_marker_file_identity(&metadata));
        Ok(Self {
            path,
            record,
            cleanup_on_drop: true,
            identity,
        })
    }

    /// The published bytes/ledger are durable. From this point on the
    /// preparing marker is recovery evidence and must never be deleted by a
    /// later marker-finalization error.
    fn preserve_evidence(&mut self) {
        self.cleanup_on_drop = false;
    }

    fn mark_published(&mut self) -> Result<(), ToolError> {
        let bytes = self.record["bytes"].as_u64().unwrap_or(0);
        let sha256 = self.record["sha256"].as_str().unwrap_or_default().to_string();
        self.mark_published_with(bytes, sha256)
    }

    fn mark_published_with(&mut self, bytes: u64, sha256: String) -> Result<(), ToolError> {
        let mut updated = self.record.clone();
        if let Some(object) = updated.as_object_mut() {
            object.insert("state".into(), json!("published"));
            object.insert("bytes".into(), json!(bytes));
            object.insert("sha256".into(), json!(sha256));
        }
        write_export_attempt_file(&self.path, &updated)?;
        self.record = updated;
        self.identity = fs::symlink_metadata(&self.path)
            .ok()
            .and_then(|metadata| export_marker_file_identity(&metadata));
        self.cleanup_on_drop = false;
        Ok(())
    }
}

impl Drop for ExportAttemptMarker {
    fn drop(&mut self) {
        if !self.cleanup_on_drop {
            return;
        }
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return;
        };
        if !metadata.file_type().is_file() {
            return;
        }
        if self
            .identity
            .zip(export_marker_file_identity(&metadata))
            .is_some_and(|(expected, actual)| expected != actual)
        {
            return;
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone)]
struct PackageTargetPlan {
    target: PathBuf,
    relative_path: String,
    workspace_root: PathBuf,
    data_root: Option<PathBuf>,
    nearest_existing_parent: PathBuf,
    missing_parents: Vec<OsString>,
}

struct PackageCreatedDirs {
    created: Vec<PathBuf>,
    committed: bool,
}

impl PackageCreatedDirs {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PackageCreatedDirs {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for dir in self.created.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn package_path_within(candidate: &Path, root: &Path) -> bool {
    candidate.starts_with(root)
}

fn verify_package_parent_dir(
    dir: &Path,
    workspace_root: &Path,
    data_root: Option<&Path>,
) -> Result<(), ToolError> {
    let metadata =
        fs::symlink_metadata(dir).map_err(|_| ToolError::new(ERR_ACTION_FAILED, "无法访问导出目录"))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return Err(unauthorized_path("导出路径的父组件不是普通目录"));
    }
    let canonical =
        fs::canonicalize(dir).map_err(|_| ToolError::new(ERR_ACTION_FAILED, "无法核对导出目录"))?;
    if !package_path_within(&canonical, workspace_root) {
        return Err(unauthorized_path("导出路径必须位于已授权工作区内"));
    }
    if data_root.is_some_and(|data| package_path_within(&canonical, data)) {
        return Err(unauthorized_path("不能将成包目录写入 Cutline 数据目录或其子目录"));
    }
    Ok(())
}

impl PackageTargetPlan {
    fn prepare(
        workspace_dir: &Path,
        data_dir: &Path,
        raw_path: Option<&str>,
        default_relative: &str,
    ) -> Result<Self, ToolError> {
        let raw = raw_path.unwrap_or(default_relative);
        if raw.trim().is_empty() {
            return Err(ToolError::new(
                locate::ERR_INVALID_ARGUMENTS,
                "export.path 不能为空",
            ));
        }
        if raw.contains('\0') {
            return Err(unauthorized_path("导出路径包含非法字符"));
        }
        #[cfg(not(windows))]
        if raw.contains('\\') {
            return Err(unauthorized_path(
                "导出路径在 Unix 平台上不能包含反斜杠；反斜杠是普通文件名字符，不能当作分隔符归一化",
            ));
        }
        let relative = Path::new(raw);
        if relative.is_absolute() {
            return Err(unauthorized_path("导出路径必须是工作区内的相对路径"));
        }
        let mut components: Vec<OsString> = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => components.push(name.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(unauthorized_path("路径不能包含父目录或根前缀"));
                }
            }
        }
        if components.is_empty() {
            return Err(ToolError::new(
                locate::ERR_INVALID_ARGUMENTS,
                "导出路径必须指向目录",
            ));
        }
        let workspace_root = fs::canonicalize(workspace_dir)
            .map_err(|_| unauthorized_path("无法访问已授权工作区目录"))?;
        if !workspace_root.is_dir() {
            return Err(unauthorized_path("已授权工作区路径不是目录"));
        }
        let data_root = fs::canonicalize(data_dir).ok();
        if data_root
            .as_ref()
            .is_some_and(|data| package_path_within(&workspace_root, data))
        {
            return Err(unauthorized_path("不能将 Cutline 数据目录或其子目录作为导出工作区"));
        }
        let parent_count = components.len().saturating_sub(1);
        let mut current = workspace_root.clone();
        let mut missing_parents = Vec::new();
        let mut index = 0usize;
        while index < parent_count {
            let next = current.join(&components[index]);
            match fs::symlink_metadata(&next) {
                Ok(metadata) => {
                    let file_type = metadata.file_type();
                    if file_type.is_symlink() {
                        return Err(unauthorized_path("导出路径不能包含符号链接目录"));
                    }
                    if !file_type.is_dir() {
                        return Err(unauthorized_path("导出路径的父组件不是目录"));
                    }
                    let canonical = fs::canonicalize(&next)
                        .map_err(|_| ToolError::new(ERR_ACTION_FAILED, "无法访问导出目录"))?;
                    if !package_path_within(&canonical, &workspace_root) {
                        return Err(unauthorized_path("导出路径必须位于已授权工作区内"));
                    }
                    if data_root
                        .as_ref()
                        .is_some_and(|data| package_path_within(&canonical, data))
                    {
                        return Err(unauthorized_path(
                            "不能将成包目录写入 Cutline 数据目录或其子目录",
                        ));
                    }
                    current = next;
                    index += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing_parents
                        .extend(components[index..parent_count].iter().cloned());
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(ToolError::new(
                        ERR_ACTION_FAILED,
                        "无法访问导出目录：权限不足",
                    ));
                }
                Err(_) => {
                    return Err(ToolError::new(ERR_ACTION_FAILED, "无法访问导出目录"));
                }
            }
        }
        let mut target = workspace_root.clone();
        for component in &components {
            target.push(component);
        }
        let relative_path = components
            .iter()
            .map(|component| component.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        Ok(Self {
            target,
            relative_path,
            workspace_root,
            data_root,
            nearest_existing_parent: current,
            missing_parents,
        })
    }

    fn create_missing_parents(&self) -> Result<PackageCreatedDirs, ToolError> {
        let mut guard = PackageCreatedDirs { created: Vec::new(), committed: false };
        let mut current = self.nearest_existing_parent.clone();
        verify_package_parent_dir(&current, &self.workspace_root, self.data_root.as_deref())?;
        for component in &self.missing_parents {
            let next = current.join(component);
            match fs::symlink_metadata(&next) {
                Ok(metadata) => {
                    let file_type = metadata.file_type();
                    if file_type.is_symlink() || !file_type.is_dir() {
                        return Err(unauthorized_path(
                            "导出路径中出现了符号链接或非目录父组件",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match fs::create_dir(&next) {
                        Ok(()) => guard.created.push(next.clone()),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                            return Err(ToolError::new(
                                ERR_ACTION_FAILED,
                                "无法创建导出目录：权限不足",
                            ));
                        }
                        Err(_) => {
                            return Err(ToolError::new(ERR_ACTION_FAILED, "无法创建导出目录"));
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(ToolError::new(
                        ERR_ACTION_FAILED,
                        "无法访问导出目录：权限不足",
                    ));
                }
                Err(_) => {
                    return Err(ToolError::new(ERR_ACTION_FAILED, "无法访问导出目录"));
                }
            }
            verify_package_parent_dir(&next, &self.workspace_root, self.data_root.as_deref())?;
            current = next;
        }
        Ok(guard)
    }
}

struct FixedPackageDisk {
    version_info: DeliveryPackageVersionInfo,
    compatibility: DeliveryPackageCompatibilityDetail,
    manifest: DeliveryManifest,
    report: DeliveryPublishReport,
    manifest_sha256: String,
    total_bytes: u64,
}

enum ExistingPackageTarget {
    Absent,
    Reuse(FixedPackageDisk),
    Replace,
}

fn read_package_regular_file(root: &Path, relative: &str) -> Result<Vec<u8>, String> {
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("无法读取 {relative}：{error}"))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(format!("{relative} 不是普通文件"));
    }
    fs::read(&path).map_err(|error| format!("无法读取 {relative}：{error}"))
}

fn package_total_bytes(root: &Path) -> Result<u64, String> {
    let mut stack = vec![root.to_path_buf()];
    let mut total = 0u64;
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|error| format!("无法读取目录：{error}"))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("无法读取目录项：{error}"))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("无法读取文件属性：{error}"))?;
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                return Err("交付包内存在符号链接".to_string());
            }
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                total = total
                    .checked_add(metadata.len())
                    .ok_or_else(|| "交付包大小溢出".to_string())?;
            } else {
                return Err("交付包内存在非普通文件".to_string());
            }
        }
    }
    Ok(total)
}

fn read_fixed_package_disk(root: &Path) -> Result<FixedPackageDisk, String> {
    let version_bytes = read_package_regular_file(root, DELIVERY_VERSION_INFO_RELATIVE_PATH)?;
    let version_info: DeliveryPackageVersionInfo = serde_json::from_slice(&version_bytes)
        .map_err(|error| format!("version.json 解析失败：{error}"))?;
    let compatibility_bytes = read_package_regular_file(root, DELIVERY_COMPATIBILITY_DETAIL_JSON)?;
    let compatibility: DeliveryPackageCompatibilityDetail =
        serde_json::from_slice(&compatibility_bytes)
            .map_err(|error| format!("compatibility-report.json 解析失败：{error}"))?;
    let manifest_bytes = read_package_regular_file(root, DELIVERY_MANIFEST_FILENAME)?;
    let manifest: DeliveryManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("manifest.json 解析失败：{error}"))?;
    let report_bytes = read_package_regular_file(root, DELIVERY_PUBLISH_REPORT_JSON)?;
    let report: DeliveryPublishReport = serde_json::from_slice(&report_bytes)
        .map_err(|error| format!("publish-report.json 解析失败：{error}"))?;
    let manifest_sha256 = crate::session::publish::sha256_hex(&manifest_bytes);
    let total_bytes = package_total_bytes(root)?;
    Ok(FixedPackageDisk {
        version_info,
        compatibility,
        manifest,
        report,
        manifest_sha256,
        total_bytes,
    })
}

fn package_conflict(message: impl Into<String>) -> ToolError {
    ToolError::new(ERR_OUTPUT_CONFLICT, message).with_retryable(false)
}

fn inspect_existing_package_target(
    plan: &PackageTargetPlan,
    snapshot: &Project,
    revision_id: Uuid,
    revision_number: usize,
    overwrite: bool,
) -> Result<ExistingPackageTarget, ToolError> {
    let metadata = match fs::symlink_metadata(&plan.target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingPackageTarget::Absent);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_ACTION_FAILED,
                "无法访问成包目标：权限不足",
            ));
        }
        Err(_) => return Err(ToolError::new(ERR_ACTION_FAILED, "无法访问成包目标")),
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(unauthorized_path("成包目标是符号链接，拒绝跟随或覆盖"));
    }
    if !file_type.is_dir() {
        return Err(package_conflict(
            "成包目标已存在且不是普通目录，拒绝覆盖",
        ));
    }
    let canonical_target = fs::canonicalize(&plan.target)
        .map_err(|_| ToolError::new(ERR_ACTION_FAILED, "无法核对成包目标位置"))?;
    if plan
        .data_root
        .as_ref()
        .is_some_and(|data| package_path_within(&canonical_target, data))
    {
        return Err(unauthorized_path("成包目标不能位于 Cutline 数据目录或其子目录"));
    }
    let validation = validate_delivery_package_references(&plan.target);
    let pristine = validation.portable_after_relocation
        && validation.report_consistency_ok
        && validation.issues.is_empty();
    if pristine {
        if let Ok(disk) = read_fixed_package_disk(&plan.target) {
            let same_project = disk.version_info.project_id == snapshot.id
                && disk.manifest.project_id == snapshot.id
                && disk.report.project_id == snapshot.id;
            if !same_project {
                return Err(package_conflict("既有交付包属于其他项目，拒绝覆盖"));
            }
            let same_revision = disk.version_info.revision_id == revision_id
                && disk.version_info.revision_number == revision_number
                && disk.manifest.revision_id == revision_id
                && disk.manifest.revision_number == revision_number
                && disk.report.revision_id == revision_id
                && disk.report.revision_number == revision_number;
            if same_revision && disk.report.published {
                return Ok(ExistingPackageTarget::Reuse(disk));
            }
            if overwrite {
                return Ok(ExistingPackageTarget::Replace);
            }
            return Err(package_conflict(
                "成包目标已存在；请换一个 path 或显式 overwrite=true",
            ));
        }
    }
    if !overwrite {
        return Err(package_conflict(
            "成包目标已存在；请换一个 path 或显式 overwrite=true",
        ));
    }
    Err(package_conflict(
        "既有成包目标不是完整未修改的固定版本交付包（可能已被修改/精修或不是本应用发布），拒绝覆盖",
    ))
}

fn package_warning_list(report: &DeliveryPublishReport, extra: &[String], detail: &DeliveryPackageCompatibilityDetail) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for warning in report.warnings.iter().chain(extra.iter()).chain(detail.gaps.iter()) {
        if !warning.trim().is_empty() {
            set.insert(warning.clone());
        }
    }
    set.into_iter().collect()
}

fn build_package_result_value(
    revision_id: Uuid,
    revision_number: usize,
    target: &Path,
    relative_path: &str,
    manifest: &DeliveryManifest,
    manifest_sha256: &str,
    version_info: &DeliveryPackageVersionInfo,
    compatibility: &DeliveryPackageCompatibilityDetail,
    report: &DeliveryPublishReport,
    extra_warnings: &[String],
    replaced_existing: bool,
    reused_existing: bool,
    total_bytes: u64,
) -> Value {
    let media: Vec<Value> = manifest
        .entries
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "relative_path": entry.relative_path,
                "path": target.join(&entry.relative_path),
                "logical_name": entry.logical_name,
                "original_name": entry.original_name,
                "kind": entry.kind,
                "size_bytes": entry.size_bytes,
                "sha256": entry.sha256,
                "reference_count": entry.reference_count,
                "referrers": entry.referrers,
                "material_ids": entry.material_ids,
            })
        })
        .collect();
    let warnings = package_warning_list(report, extra_warnings, compatibility);
    let fcpxml_path = target.join(DELIVERY_FCPXML_RELATIVE_PATH);
    let srt_path = target.join(DELIVERY_SRT_RELATIVE_PATH);
    let steps = vec![
        format!(
            "在 Final Cut Pro 中通过 File > Import > XML 导入 {}（FCPXML 1.10 仅文件层生成，真机导入/修改/重开未验证）",
            fcpxml_path.display()
        ),
        "包内 media/、sounds/ 媒体副本已随包收集并校验大小与 SHA-256；FCPXML 媒体引用为同机绝对 file:// URI，指向包内副本。".to_string(),
        format!(
            "FCPXML 字幕是可编辑 Basic Title 标题，不是 Final Cut Pro 原生字幕对象；另附独立 UTF-8 SRT：{}",
            srt_path.display()
        ),
        "Premiere Pro 不支持 FCPXML 作为原生工程，本包不是 .prproj；仅 SRT 可手动导入并需另建时间线；剪映/CapCut 未支持。".to_string(),
        "搬目录后先校验包内引用；未 relink 前不可标为便携成功。按 compatibility/reconnect-report.* 与 compatibility/relink-report.* 记录实际旧引用与重连步骤，在具备 D01 relink 能力的主机运行 relink_delivery_package_fcpxml 重写引用并重算报告哈希后再次校验。".to_string(),
        "单文件 MP4 导出只复制固定版本已有可播预览（preview_copy，不重新渲染/不重新编码、不新增版本），本成包是纯工程交付，不含成片 MP4。".to_string(),
    ];
    let note = if reused_existing {
        "固定版本交付包已存在且完整未修改，已复用现有包（未新建、未覆盖）"
    } else if replaced_existing {
        "固定版本交付包已发布（已替换同项目旧版交付包；失败自动回滚保留旧交付）"
    } else {
        "固定版本交付包已发布：FCPXML 1.10 文件层 + UTF-8 SRT + 媒体副本与兼容性/重连报告；未在 Final Cut Pro 真机验证，不是 Premiere 原生工程"
    };
    let compatibility_summary = json!({
        "schema_version": compatibility.schema_version,
        "file_layer_only": compatibility.file_layer_only,
        "real_final_cut_pro_verified": compatibility.real_final_cut_pro_verified,
        "format_version": compatibility.format_version,
        "dtd": compatibility.dtd,
        "markers": compatibility.markers,
        "xml_references": compatibility.xml_references,
        "gaps": compatibility.gaps,
        "unsupported": compatibility.unsupported,
        "notes": compatibility.notes,
        "report_path": DELIVERY_COMPATIBILITY_DETAIL_JSON,
    });
    let version_info_value = serde_json::to_value(version_info).unwrap_or(Value::Null);
    let report_files = report.report_files.clone();
    let files = report.files.clone();
    let targets = report.targets.clone();
    json!({
        "format": "package",
        "version": { "id": revision_id, "number": revision_number },
        "path": target,
        "relative_path": relative_path,
        "bytes": total_bytes,
        "manifest_sha256": manifest_sha256,
        "replaced_existing": replaced_existing,
        "reused_existing": reused_existing,
        "published": !reused_existing,
        "note": note,
        "package": {
            "schema": "cutline.export.package.v1",
            "schema_version": 1u32,
            "package_schema_version": version_info.package_schema_version,
            "manifest_schema_version": version_info.manifest_schema_version,
            "root": target,
            "relative_path": relative_path,
            "paths": {
                "manifest": DELIVERY_MANIFEST_FILENAME,
                "fcpxml": DELIVERY_FCPXML_RELATIVE_PATH,
                "srt": DELIVERY_SRT_RELATIVE_PATH,
                "version_info": DELIVERY_VERSION_INFO_RELATIVE_PATH,
                "compatibility_report": DELIVERY_COMPATIBILITY_DETAIL_JSON,
                "compatibility_report_text": DELIVERY_COMPATIBILITY_DETAIL_TEXT,
                "reconnect_report": DELIVERY_RECONNECT_REPORT_JSON,
                "reconnect_report_text": DELIVERY_RECONNECT_REPORT_TEXT,
                "publish_report": DELIVERY_PUBLISH_REPORT_JSON,
                "publish_report_text": DELIVERY_PUBLISH_REPORT_TEXT,
                "relink_report": "compatibility/relink-report.json",
            },
            "files": files,
            "report_files": report_files,
            "media": media,
            "warnings": warnings,
            "steps": steps,
            "targets": targets,
            "version_info": version_info_value,
            "compatibility": compatibility_summary,
        },
    })
}

fn delivery_publish_failure_code(kind: DeliveryPublishFailureKind) -> &'static str {
    match kind {
        DeliveryPublishFailureKind::InvalidOptions => "invalid_options",
        DeliveryPublishFailureKind::InvalidManifest => "invalid_manifest",
        DeliveryPublishFailureKind::SourceMissing => "source_missing",
        DeliveryPublishFailureKind::SourceNotRegular => "source_not_regular",
        DeliveryPublishFailureKind::SourceChanged => "source_changed",
        DeliveryPublishFailureKind::SourceIo => "source_io",
        DeliveryPublishFailureKind::InvalidExport => "invalid_export",
        DeliveryPublishFailureKind::InvalidTarget => "invalid_target",
        DeliveryPublishFailureKind::ParentMissing => "parent_missing",
        DeliveryPublishFailureKind::ParentNotDirectory => "parent_not_directory",
        DeliveryPublishFailureKind::TargetBusy => "target_busy",
        DeliveryPublishFailureKind::TargetUnsafe => "target_unsafe",
        DeliveryPublishFailureKind::OutputConflict => ERR_OUTPUT_CONFLICT,
        DeliveryPublishFailureKind::DiskFull => "disk_full",
        DeliveryPublishFailureKind::CopyInterrupted => "copy_interrupted",
        DeliveryPublishFailureKind::VerificationFailed => "verification_failed",
        DeliveryPublishFailureKind::PermissionDenied => "permission_denied",
        DeliveryPublishFailureKind::IoError => "io_error",
        DeliveryPublishFailureKind::RevisionNotFound => ERR_REVISION_NOT_FOUND,
    }
}

fn map_delivery_publish_error(error: DeliveryPublishError) -> ToolError {
    let failure = error.failure().clone();
    let code = delivery_publish_failure_code(failure.kind);
    let mut details = Map::new();
    details.insert("kind".into(), json!(failure.code));
    details.insert("retryable".into(), json!(failure.retryable));
    if let Some(relative_path) = &failure.relative_path {
        details.insert("relative_path".into(), json!(relative_path));
    }
    if let Some(entry_id) = &failure.entry_id {
        details.insert("entry_id".into(), json!(entry_id));
    }
    if let Some(leftover) = &failure.staging_leftover {
        details.insert("staging_leftover".into(), json!(leftover));
    }
    if let Some(leftover) = &failure.backup_leftover {
        details.insert("backup_leftover".into(), json!(leftover));
    }
    if !failure.automatic_recovery.is_empty() {
        details.insert(
            "automatic_recovery".into(),
            json!(failure.automatic_recovery),
        );
    }
    if !failure.manual_recovery.is_empty() {
        details.insert("manual_recovery".into(), json!(failure.manual_recovery));
    }
    ToolError::new(code, failure.message)
        .with_retryable(failure.retryable)
        .with_details(Value::Object(details))
}

fn attach_retrieval_request(mut value: Value, request: Value) -> Value {
    if let Some(blocks) = value.get_mut("__cutline_mcp_content").and_then(Value::as_array_mut) {
        if let Some(text_block) = blocks
            .iter_mut()
            .find(|block| block["type"].as_str() == Some("text"))
            .and_then(|block| block["text"].as_str().map(str::to_owned))
        {
            if let Ok(mut envelope) = serde_json::from_str::<Value>(&text_block) {
                if let Some(object) = envelope.as_object_mut() {
                    object.insert("retrieval_request".into(), request);
                    if let Some(block) = blocks
                        .iter_mut()
                        .find(|block| block["type"].as_str() == Some("text"))
                    {
                        block["text"] = Value::String(envelope.to_string());
                    }
                }
            }
        }
        return value;
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("retrieval_request".into(), request);
    }
    value
}

fn view_frames_retrieval_request(
    target: &str,
    id: Option<String>,
    frames: Option<Vec<i64>>,
    start_frame: Option<i64>,
    end_frame: Option<i64>,
    count: Option<usize>,
    cols: Option<usize>,
) -> Value {
    let mut request = Map::new();
    request.insert("target".into(), json!(target));
    if let Some(id) = id {
        request.insert("id".into(), json!(id));
    }
    if let Some(frames) = frames {
        request.insert("frames".into(), json!(frames));
    } else {
        if let Some(start) = start_frame {
            request.insert("start_frame".into(), json!(start));
        }
        if let Some(end) = end_frame {
            request.insert("end_frame".into(), json!(end));
        }
        if let Some(count) = count {
            request.insert("count".into(), json!(count));
        }
        if let Some(cols) = cols {
            request.insert("cols".into(), json!(cols));
        }
    }
    Value::Object(request)
}

fn outcome_parts(outcome: Outcome) -> (String, Value, Vec<Value>) {
    let summary = outcome.summary;
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for item in outcome.content {
        match item {
            ToolContent::Text(text) => texts.push(text),
            ToolContent::Image { data, mime_type } => {
                images.push(json!({ "type": "image", "data": data, "mimeType": mime_type }));
            }
        }
    }
    let text_value = match texts.len() {
        0 => Value::Null,
        1 => {
            let text = texts.remove(0);
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        }
        _ => json!(texts),
    };
    (summary, text_value, images)
}

fn edit_error_code(code: &str) -> &'static str {
    match code {
        "invalid_request" => ERR_INVALID_REQUEST,
        "invalid_edit" => ERR_INVALID_EDIT,
        "project_mismatch" => locate::ERR_PROJECT_MISMATCH,
        "revision_not_found" => ERR_REVISION_NOT_FOUND,
        "parent_conflict" => ERR_PARENT_CONFLICT,
        "request_conflict" => ERR_REQUEST_CONFLICT,
        "workspace_busy" => ERR_WORKSPACE_BUSY,
        "corrupt_ledger" => ERR_CORRUPT_LEDGER,
        "preview_failed" => ERR_PREVIEW_FAILED,
        "edit_dependency_changed" => ERR_EDIT_DEPENDENCY_CHANGED,
        "storage" => ERR_STORAGE,
        _ => ERR_INTERNAL,
    }
}

fn safe_action_failure_message(action: &str) -> &'static str {
    match action {
        "view_frames" => "查看画面失败",
        "transcribe" => "语音转写失败",
        "import" => "导入素材失败",
        _ => "项目操作失败",
    }
}

fn edit_error_safe_message(code: &str) -> &'static str {
    match code {
        "invalid_request" => "提交请求无效",
        "invalid_edit" => "剪辑请求无效",
        "project_mismatch" => "项目与定位到的工作区不匹配",
        "revision_not_found" => "找不到指定版本",
        "parent_conflict" => "父版本冲突，请读取最新版本后重试",
        "request_conflict" => "请求号已用于不同内容或父版本",
        "workspace_busy" => "当前项目正在处理其他写入",
        "corrupt_ledger" => "提交去重记录损坏",
        "preview_failed" => "预览生成失败",
        "edit_dependency_changed" => "编辑依赖已变化",
        "storage" => "存储操作失败",
        _ => "提交失败",
    }
}

fn safe_edit_reason(raw: &str) -> &'static str {
    match raw {
        "invalid_request_id" => "invalid_request_id",
        "invalid_project_uuid" => "invalid_project_uuid",
        "missing_project_id" => "missing_project_id",
        "missing_expected_revision" => "missing_expected_revision",
        "non_fixed_expected_revision" => "non_fixed_expected_revision",
        "revision_not_found" => "revision_not_found",
        "commit_request_invalid" => "commit_request_invalid",
        "parent_conflict" => "parent_conflict",
        "request_id_reused_with_different_content" => "request_id_reused_with_different_content",
        "writer_busy" => "writer_busy",
        "corrupt_commit_state" => "corrupt_commit_state",
        "commit_storage_error" => "commit_storage_error",
        "project_changed_before_commit" => "project_changed_before_commit",
        "parent_changed_before_commit" => "parent_changed_before_commit",
        "plan_dependencies_changed" => "plan_dependencies_changed",
        "locked_region" => "locked_region",
        "already_locked" => "already_locked",
        "not_locked" => "not_locked",
        "locked_clip_instance_missing" => "locked_clip_instance_missing",
        "locked_clip_modified" => "locked_clip_modified",
        "locked_clip_speed_changed" => "locked_clip_speed_changed",
        "locked_range_inserted" => "locked_range_inserted",
        "locked_source_changed" => "locked_source_changed",
        "locked_source_range_removed" => "locked_source_range_removed",
        "locked_timeline_projection_invalid" => "locked_timeline_projection_invalid",
        "manual_caption_removed" => "manual_caption_removed",
        "manual_caption_overwritten" => "manual_caption_overwritten",
        "manual_caption_provenance_changed" => "manual_caption_provenance_changed",
        "manual_caption_projection_unprovable" => "manual_caption_projection_unprovable",
        "manual_caption_moved_or_trimmed" => "manual_caption_moved_or_trimmed",
        "manual_caption_insertion_unprovable" => "manual_caption_insertion_unprovable",
        "manual_caption_anchor_unprovable" => "manual_caption_anchor_unprovable",
        "manual_caption_anchor_changed" => "manual_caption_anchor_changed",
        "corrupt_protection" => "corrupt_protection",
        "protection_inconsistent" => "protection_inconsistent",
        "unrepairable_protection" => "unrepairable_protection",
        "store_locked" => "store_locked",
        "storage" => "storage",
        "invalid_json" => "invalid_json",
        "duplicate_json_key" => "duplicate_json_key",
        "invalid_structure" => "invalid_structure",
        "unsupported_schema_version" => "unsupported_schema_version",
        "unsupported_protection_schema" => "unsupported_protection_schema",
        "unsupported_protection_number" => "unsupported_protection_number",
        "unsupported_protection_depth" => "unsupported_protection_depth",
        "unknown_protection_field" => "unknown_protection_field",
        "unknown_protection_enum" => "unknown_protection_enum",
        "duplicate_key" => "duplicate_key",
        "checksum_mismatch" => "checksum_mismatch",
        "invalid_file_type" => "invalid_file_type",
        "unreadable_file" => "unreadable_file",
        "unsafe_parent_directory" => "unsafe_parent_directory",
        "unsafe_parent_path" => "unsafe_parent_path",
        "main_missing_backup_present" => "main_missing_backup_present",
        "main_backup_mismatch" => "main_backup_mismatch",
        "main_and_backup_corrupt" => "main_and_backup_corrupt",
        "missing_revision_state" => "missing_revision_state",
        "parent_state_missing" => "parent_state_missing",
        "parent_revision_missing" => "parent_revision_missing",
        "revision_parent_missing" => "revision_parent_missing",
        "protection_state_inconsistent" => "protection_state_inconsistent",
        "protection_project_mismatch" => "protection_project_mismatch",
        "missing_revision_has_protection_requests" => "missing_revision_has_protection_requests",
        "missing_ancestor_state_would_drop_saved_protection" => {
            "missing_ancestor_state_would_drop_saved_protection"
        }
        "existing_state_contains_unexplained_protection" => {
            "existing_state_contains_unexplained_protection"
        }
        "stale_backup_missing_revision" => "stale_backup_missing_revision",
        "projection_unprovable" => "projection_unprovable",
        "local_lock_identity_mismatch" => "local_lock_identity_mismatch",
        "local_lock_clip_missing" => "local_lock_clip_missing",
        "local_lock_source_mismatch" => "local_lock_source_mismatch",
        "local_lock_speed_mismatch" => "local_lock_speed_mismatch",
        "local_lock_clip_range_mismatch" => "local_lock_clip_range_mismatch",
        "local_lock_source_outside_clip" => "local_lock_source_outside_clip",
        "local_lock_timeline_mismatch" => "local_lock_timeline_mismatch",
        "local_lock_duplicate_id" => "local_lock_duplicate_id",
        "revision_state_key_mismatch" => "revision_state_key_mismatch",
        "lock_project_mismatch" => "lock_project_mismatch",
        "local_lock_revision_mismatch" => "local_lock_revision_mismatch",
        "manual_edit_project_mismatch" => "manual_edit_project_mismatch",
        "invalid_expected_revision" => "invalid_expected_revision",
        "invalid_clip" => "invalid_clip",
        "unknown_clip" => "unknown_clip",
        "range_outside_clip" => "range_outside_clip",
        "non_integral_lock_range" => "non_integral_lock_range",
        "invalid_timeline_range" => "invalid_timeline_range",
        "empty_protection_range" => "empty_protection_range",
        "unknown_sentence" => "unknown_sentence",
        "unprojectable_sentence" => "unprojectable_sentence",
        "clip_instance_mismatch" => "clip_instance_mismatch",
        "asset_mapping_mismatch" => "asset_mapping_mismatch",
        "sentence_outside_clip" => "sentence_outside_clip",
        "unknown_word" => "unknown_word",
        "word_order_reversed" => "word_order_reversed",
        "unprojectable_word" => "unprojectable_word",
        "empty_word_range" => "empty_word_range",
        "word_outside_clip" => "word_outside_clip",
        "index_document_unavailable" => "index_document_unavailable",
        "index_revision_mismatch" => "index_revision_mismatch",
        "unknown_index_clip" => "unknown_index_clip",
        "project_manifest_corrupt" => "project_manifest_corrupt",
        "project_manifest_invalid" => "project_manifest_invalid",
        "request_conflict" => "request_conflict",
        _ => "invalid_request",
    }
}

fn safe_protection_code(raw: &str) -> Option<&'static str> {
    match raw {
        "invalid_request" => Some("invalid_request"),
        "project_mismatch" => Some("project_mismatch"),
        "revision_not_found" => Some("revision_not_found"),
        "stale_revision" => Some("stale_revision"),
        "request_conflict" => Some("request_conflict"),
        "locked_region" => Some("locked_region"),
        "already_locked" => Some("already_locked"),
        "not_locked" => Some("not_locked"),
        "corrupt_protection" => Some("corrupt_protection"),
        "protection_inconsistent" => Some("protection_inconsistent"),
        "unrepairable_protection" => Some("unrepairable_protection"),
        "store_locked" => Some("store_locked"),
        "storage" => Some("storage"),
        _ => None,
    }
}

fn safe_protection_kind(raw: &str) -> Option<&'static str> {
    match raw {
        "locked_region" => Some("locked_region"),
        "manual_caption" => Some("manual_caption"),
        "record_corrupt" => Some("record_corrupt"),
        "record_inconsistent" => Some("record_inconsistent"),
        "record_unrepairable" => Some("record_unrepairable"),
        "store_busy" => Some("store_busy"),
        "protection_error" => Some("protection_error"),
        _ => None,
    }
}

fn safe_repair_action(raw: &str) -> Option<&'static str> {
    match raw {
        "unlock_or_edit_outside_protection" => Some("unlock_or_edit_outside_protection"),
        "manual_caption_protected" => Some("manual_caption_protected"),
        "post_protections_repair" => Some("post_protections_repair"),
        "manual_repair_required" => Some("manual_repair_required"),
        "retry_later" => Some("retry_later"),
        "none" => Some("none"),
        _ => None,
    }
}

fn safe_frame_range(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let start = object.get("start_frame")?;
    let end = object.get("end_frame")?;
    let start_ok = start.is_i64() || start.is_u64();
    let end_ok = end.is_i64() || end.is_u64();
    (start_ok && end_ok).then(|| json!({"start_frame": start, "end_frame": end}))
}

fn safe_frame_pair(value: &Value) -> Option<Value> {
    let items = value.as_array()?;
    if items.len() != 2 || !items.iter().all(|item| item.is_i64() || item.is_u64()) {
        return None;
    }
    Some(Value::Array(vec![items[0].clone(), items[1].clone()]))
}

fn sanitize_safe_protection_object(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut safe = Map::new();
    if let Some(kind) = object
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| matches!(*kind, "clip" | "range" | "sentence" | "word"))
    {
        safe.insert("kind".into(), json!(kind));
    }
    for key in [
        "clip_id",
        "asset_id",
        "caption_id",
        "edit_id",
        "lock_id",
        "revision_id",
        "transcript_asset",
    ] {
        if let Some(uuid) = object.get(key).and_then(safe_uuid_or_null)
            && !uuid.is_null()
        {
            safe.insert(key.into(), uuid);
        }
    }
    for key in ["source_range", "timeline_range"] {
        if let Some(range) = object.get(key).and_then(safe_frame_range) {
            safe.insert(key.into(), range);
        }
    }
    for key in [
        "locked_timeline_range",
        "inserted_clip_timeline_range",
        "parent_locked_timeline_range",
    ] {
        if let Some(pair) = object.get(key).and_then(safe_frame_pair) {
            safe.insert(key.into(), pair);
        }
    }
    if let Some(point) = object.get("insertion_parent_point")
        && (point.is_i64() || point.is_u64() || point.is_null())
    {
        safe.insert("insertion_parent_point".into(), point.clone());
    }
    for key in ["retryable", "repairable"] {
        if let Some(flag) = object.get(key).and_then(Value::as_bool) {
            safe.insert(key.into(), json!(flag));
        }
    }
    (!safe.is_empty()).then_some(Value::Object(safe))
}

fn safe_uuid_or_null(value: &Value) -> Option<Value> {
    match value {
        Value::Null => Some(Value::Null),
        Value::String(raw) => Uuid::parse_str(raw.trim()).ok().map(|uuid| json!(uuid.to_string())),
        _ => None,
    }
}

fn sanitize_edit_error_details(details: &Value) -> Option<Value> {
    let object = details.as_object()?;
    let mut safe = Map::new();
    if let Some(reason) = object.get("reason").and_then(Value::as_str) {
        safe.insert("reason".into(), json!(safe_edit_reason(reason)));
    }
    for key in [
        "expected_parent",
        "current_parent",
        "expected_project_id",
        "actual_project_id",
        "revision_id",
    ] {
        if let Some(value) = object.get(key).and_then(safe_uuid_or_null) {
            safe.insert(key.into(), value);
        }
    }
    for key in ["revision_number", "replayed", "committed", "retryable"] {
        if let Some(value) = object.get(key) {
            if value.is_u64() || value.is_boolean() {
                safe.insert(key.into(), value.clone());
            }
        }
    }
    if let Some(Value::String(raw)) = object.get("preview_error").and_then(|value| value.get("code")) {
        let code = safe_preview_error_code(raw);
        safe.insert(
            "preview_error".into(),
            json!({
                "code": code,
                "message": safe_preview_message_for_code(&code),
            }),
        );
    } else if let Some(preview_error) = object.get("preview_error").and_then(Value::as_object) {
        let code = preview_error
            .get("code")
            .and_then(Value::as_str)
            .map(safe_preview_error_code)
            .unwrap_or_else(|| "preview_failed".to_string());
        safe.insert(
            "preview_error".into(),
            json!({
                "code": code,
                "message": safe_preview_message_for_code(&code),
            }),
        );
    }
    if let Some(protection_code) = object
        .get("protection_code")
        .and_then(Value::as_str)
        .and_then(safe_protection_code)
    {
        safe.insert("protection_code".into(), json!(protection_code));
        if let Some(kind) = object
            .get("protection_kind")
            .and_then(Value::as_str)
            .and_then(safe_protection_kind)
        {
            safe.insert("protection_kind".into(), json!(kind));
        }
        if let Some(action) = object
            .get("repair_action")
            .and_then(Value::as_str)
            .and_then(safe_repair_action)
        {
            safe.insert("repair_action".into(), json!(action));
        }
        for key in ["repairable", "retryable", "future_format", "unmigratable"] {
            if let Some(flag) = object.get(key).and_then(Value::as_bool) {
                safe.insert(key.into(), json!(flag));
            }
        }
        if let Some(source) = object
            .get("source")
            .and_then(Value::as_str)
            .filter(|source| matches!(*source, "main" | "backup" | "main_and_backup"))
        {
            safe.insert("source".into(), json!(source));
        }
        for key in ["schema_version", "expected_schema_version"] {
            if let Some(version) = object.get(key) {
                let safe_value = version.is_i64()
                    || version.is_u64()
                    || version.is_boolean()
                    || version.is_null()
                    || version
                        .as_str()
                        .is_some_and(|text| text.len() <= 128);
                if safe_value {
                    safe.insert(key.into(), version.clone());
                }
            }
        }
        let mut safe_object = object
            .get("object")
            .and_then(sanitize_safe_protection_object);
        let lock_id = object
            .get("lock_id")
            .and_then(safe_uuid_or_null)
            .filter(|value| !value.is_null())
            .or_else(|| {
                safe_object
                    .as_ref()
                    .and_then(|value| value.get("lock_id"))
                    .and_then(safe_uuid_or_null)
                    .filter(|value| !value.is_null())
            });
        if let Some(lock_id) = lock_id {
            safe.insert("lock_id".into(), lock_id);
        }
        if let Some(safe_object) = safe_object.take() {
            safe.insert("object".into(), safe_object);
        }
    }
    if safe.is_empty() {
        None
    } else {
        Some(Value::Object(safe))
    }
}

fn safe_edit_commit_value(commit: crate::application::edit::EditCommitCredential) -> Value {
    let safe_preview_error = commit.preview_error.as_ref().map(|error| {
        let mut safe = sanitize_preview_error(
            error.clone(),
            commit.revision_id,
            Path::new("preview"),
        );
        safe.code = safe_preview_error_code(&error.code);
        safe.message = safe_preview_message_for_code(&safe.code).to_string();
        safe
    });
    let safe_commit = crate::application::edit::EditCommitCredential {
        preview_error: safe_preview_error,
        ..commit
    };
    serde_json::to_value(&safe_commit).unwrap_or(Value::Null)
}

fn map_edit_error(error: EditApplicationError) -> ToolError {
    let code = edit_error_code(&error.code);
    let mut tool = ToolError::new(code, edit_error_safe_message(&error.code));
    if error.retryable {
        tool = tool.with_retryable(true);
    }
    if let Some(details) = sanitize_edit_error_details(&error.details) {
        tool = tool.with_details(details);
    }
    if let Some(commit) = error.commit {
        let value = safe_edit_commit_value(commit);
        tool = tool.with_extra_field("commit", value);
    }
    tool
}

fn edit_content_value(outcome: &EditApplicationOutcome) -> Value {
    match &outcome.content {
        EditApplicationContent::CompactText(text) => Value::String(text.clone()),
        EditApplicationContent::Json(value) => value.clone(),
    }
}

/// Non-following leaf classification for a fixed revision's preview file.
/// Unlike `fs::metadata`, a symlink (absolute or relative, valid or dangling),
/// directory, FIFO/special file, symlinked revisions root/revision directory or
/// a path that canonicalizes outside the expected project revision directory
/// is `Untrusted` and is never opened/read/copied by MCP code. Permission and
/// other filesystem errors are kept fail-closed with a distinct reason so the
/// structured error is not misreported as a missing file. Hard links are
/// ordinary regular files and remain within the local revision-directory write
/// trust boundary (documented in the B03 report).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

fn preview_file_identity(metadata: &fs::Metadata) -> PreviewFileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        PreviewFileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        PreviewFileIdentity {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}

fn preview_identity_matches(metadata: &fs::Metadata, identity: &PreviewFileIdentity) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        metadata.dev() == identity.dev && metadata.ino() == identity.ino
    }
    #[cfg(not(unix))]
    {
        metadata.len() == identity.len && metadata.modified().ok() == identity.modified
    }
}

#[derive(Debug, Clone)]
enum PreviewFileState {
    Regular {
        path: PathBuf,
        size: u64,
        identity: PreviewFileIdentity,
    },
    Missing,
    Untrusted {
        reason: &'static str,
    },
}

impl PreviewFileState {
    fn is_untrusted(&self) -> bool {
        matches!(self, Self::Untrusted { .. })
    }

    fn untrusted_reason(&self) -> Option<&'static str> {
        match self {
            Self::Untrusted { reason } => Some(*reason),
            _ => None,
        }
    }
}

fn io_preview_state(error: &std::io::Error, allow_missing: bool) -> PreviewFileState {
    if allow_missing && error.kind() == std::io::ErrorKind::NotFound {
        PreviewFileState::Missing
    } else if error.kind() == std::io::ErrorKind::PermissionDenied {
        PreviewFileState::Untrusted {
            reason: "preview_permission_error",
        }
    } else {
        PreviewFileState::Untrusted {
            reason: "preview_io_error",
        }
    }
}

fn preview_file_state(workspace: &Workspace, revision_id: Uuid) -> PreviewFileState {
    let revisions_root = workspace.dir.join("revisions");
    let revision_id_text = revision_id.to_string();
    let revision_dir = revisions_root.join(&revision_id_text);
    let path = revision_dir.join("preview.mp4");
    let root_meta = match fs::symlink_metadata(&revisions_root) {
        Ok(meta) => meta,
        Err(error) => return io_preview_state(&error, true),
    };
    if !root_meta.file_type().is_dir() {
        return PreviewFileState::Untrusted {
            reason: "untrusted_preview_path",
        };
    }
    let dir_meta = match fs::symlink_metadata(&revision_dir) {
        Ok(meta) => meta,
        Err(error) => return io_preview_state(&error, true),
    };
    if !dir_meta.file_type().is_dir() {
        return PreviewFileState::Untrusted {
            reason: "untrusted_preview_path",
        };
    }
    let leaf_meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) => return io_preview_state(&error, true),
    };
    if !leaf_meta.file_type().is_file() {
        return PreviewFileState::Untrusted {
            reason: "untrusted_preview_path",
        };
    }
    let canonical_workspace = match fs::canonicalize(&workspace.dir) {
        Ok(path) => path,
        Err(error) => {
            return PreviewFileState::Untrusted {
                reason: if error.kind() == std::io::ErrorKind::PermissionDenied {
                    "preview_permission_error"
                } else {
                    "preview_io_error"
                },
            };
        }
    };
    let canonical_root = match fs::canonicalize(&revisions_root) {
        Ok(path) => path,
        Err(error) => return io_preview_state(&error, false),
    };
    let canonical_dir = match fs::canonicalize(&revision_dir) {
        Ok(path) => path,
        Err(error) => return io_preview_state(&error, false),
    };
    let canonical_path = match fs::canonicalize(&path) {
        Ok(path) => path,
        Err(error) => return io_preview_state(&error, false),
    };
    let expected_root = canonical_workspace.join("revisions");
    if canonical_root != expected_root
        || canonical_dir.parent() != Some(expected_root.as_path())
        || canonical_dir.file_name().and_then(|name| name.to_str()) != Some(revision_id_text.as_str())
        || canonical_path != canonical_dir.join("preview.mp4")
    {
        return PreviewFileState::Untrusted {
            reason: "untrusted_preview_path",
        };
    }
    PreviewFileState::Regular {
        path,
        size: leaf_meta.len(),
        identity: preview_file_identity(&leaf_meta),
    }
}

async fn trusted_preview_status(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<(PreviewStatus, PreviewFileState), ToolError> {
    let file_state = preview_file_state(workspace, revision_id);
    let exists = matches!(file_state, PreviewFileState::Regular { .. });
    let snapshot = workspace.snapshot().await;
    let status = snapshot
        .preview_status(revision_id, exists)
        .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
    Ok((status, file_state))
}

fn format_compact_transcript(
    label: &str,
    rate: crate::time::Rate,
    total_frames: i64,
    transcript: &crate::transcribe::Transcript,
    words_for: &[usize],
) -> String {
    use std::fmt::Write as _;
    let secs = total_frames as f64 / rate.native_fps();
    let lang = transcript.language.as_deref().unwrap_or("auto");
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Transcript {label} (lang={lang}, engine={}, {total_frames}f / {secs:.2}s, {} segments):",
        transcript.engine,
        transcript.segments.len()
    );
    for segment in &transcript.segments {
        let _ = writeln!(
            out,
            "#{} [f{}..{} | {:.2}-{:.2}s] {}",
            segment.id,
            segment.start_frame,
            segment.end_frame,
            f64::from(segment.start_ms) / 1000.0,
            f64::from(segment.end_ms) / 1000.0,
            segment.text
        );
        if words_for.contains(&segment.id) && !segment.words.is_empty() {
            let wline: Vec<String> = segment
                .words
                .iter()
                .map(|word| {
                    format!(
                        "{}[f{}..{}]",
                        word.word, word.start_frame, word.end_frame
                    )
                })
                .collect();
            let _ = writeln!(out, "  words #{}: {}", segment.id, wline.join(" "));
        }
    }
    out.trim_end().to_owned()
}

fn preview_state_name(state: PreviewState) -> &'static str {
    match state {
        PreviewState::Saved => "saved",
        PreviewState::Pending => "pending",
        PreviewState::Generating => "generating",
        PreviewState::Playable => "playable",
        PreviewState::Failed => "failed",
    }
}

fn untrusted_preview_error(reason: &'static str) -> PreviewError {
    match reason {
        "preview_permission_error" => PreviewError::new(
            "preview_permission_error",
            "无法访问预览文件（权限不足或路径不可访问）",
        ),
        "preview_io_error" => PreviewError::new(
            "preview_io_error",
            "无法访问预览文件（文件系统错误）",
        ),
        _ => PreviewError::new(
            "preview_missing",
            "预览文件缺失或不是固定 revision 目录内的普通文件",
        ),
    }
}

fn relative_preview_locator(revision_id: Uuid) -> String {
    format!("revisions/{revision_id}/preview.mp4")
}

/// Replace absolute preview/project/data paths in error text with stable
/// relative placeholders. Error responses must not reveal host absolute paths.
fn sanitize_preview_text(text: &str, revision_id: Uuid, preview_path: &Path) -> String {
    let mut replacements: Vec<(String, String)> = vec![(
        preview_path.to_string_lossy().into_owned(),
        relative_preview_locator(revision_id),
    )];
    let mut current = preview_path.parent();
    let mut level = 0usize;
    while let Some(path) = current {
        let raw = path.to_string_lossy();
        if !raw.is_empty() && raw != "/" && path.is_absolute() {
            let replacement = match level {
                0 => format!("revisions/{revision_id}"),
                1 => "revisions".to_string(),
                2 => "<project-data>".to_string(),
                3 => "<projects>".to_string(),
                _ => "<data>".to_string(),
            };
            replacements.push((raw.into_owned(), replacement));
        }
        current = path.parent();
        level += 1;
    }
    replacements.sort_by(|left, right| right.0.len().cmp(&left.0.len()));
    let mut output = text.to_string();
    for (from, to) in replacements {
        if !from.is_empty() && from != "/" && from != "." {
            output = output.replace(&from, &to);
        }
    }
    output
}

const KNOWN_PREVIEW_ERROR_CODES: &[&str] = &[
    "render_failed",
    "preview_render_failed",
    "preview_install_failed",
    "preview_output_missing",
    "preview_missing",
    "preview_not_playable",
    "preview_permission_error",
    "preview_io_error",
    "preview_staging_changed",
    "preview_worker_terminated",
    "preview_cancelled",
    "preview_failed",
    "preview_state_failed",
    "preview_generator_panicked",
    "untrusted_preview_path",
];

fn safe_preview_error_code(raw: &str) -> String {
    let code = raw.trim();
    if KNOWN_PREVIEW_ERROR_CODES.contains(&code) {
        code.to_string()
    } else {
        "preview_failed".to_string()
    }
}

fn safe_preview_message_for_code(code: &str) -> &'static str {
    match code {
        "render_failed" | "preview_render_failed" => "预览渲染失败",
        "preview_install_failed" => "预览安装失败",
        "preview_output_missing" => "预览输出缺失",
        "preview_missing" | "untrusted_preview_path" => "预览文件不存在或不可用",
        "preview_not_playable" => "预览状态不可播放",
        "preview_permission_error" => "预览文件权限不足或不可访问",
        "preview_io_error" => "预览文件读取失败",
        "preview_staging_changed" => "预览文件在暂存前发生变化",
        "preview_worker_terminated" => "预览任务已终止",
        "preview_cancelled" => "预览生成已取消",
        "preview_state_failed" => "预览状态记录失败",
        "preview_generator_panicked" => "预览生成器异常终止",
        "preview_failed" => "预览生成失败",
        _ => "预览生成失败",
    }
}

/// Structural output rule: persisted/worker PreviewError text is never echoed.
/// Only an allowlisted code plus a fixed message for that code is emitted.
fn sanitize_preview_error(
    error: PreviewError,
    _revision_id: Uuid,
    _preview_path: &Path,
) -> PreviewError {
    let code = safe_preview_error_code(&error.code);
    let message = safe_preview_message_for_code(&code).to_string();
    PreviewError { code, message }
}

fn sanitize_preview_json(value: Value, revision_id: Uuid, preview_path: &Path) -> Value {
    match value {
        Value::String(text) => {
            Value::String(sanitize_preview_text(&text, revision_id, preview_path))
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| sanitize_preview_json(item, revision_id, preview_path))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    (
                        key,
                        sanitize_preview_json(value, revision_id, preview_path),
                    )
                })
                .collect(),
        ),
        other => other,
    }
}

fn preview_unavailable_tool_error(
    revision_id: Uuid,
    revision_number: Option<usize>,
    preview_path: &Path,
    status: &PreviewStatus,
    file_state: &PreviewFileState,
    context: &str,
) -> ToolError {
    let untrusted_reason = file_state.untrusted_reason();
    let untrusted = untrusted_reason.is_some();
    let stale_regular = matches!(file_state, PreviewFileState::Regular { .. })
        && status.state != PreviewState::Playable;
    let preview_error = sanitize_preview_error(
        if let Some(reason) = untrusted_reason {
            untrusted_preview_error(reason)
        } else if let Some(error) = &status.error {
            error.clone()
        } else if status.state == PreviewState::Failed {
            PreviewError::new("preview_failed", "预览状态为 failed")
        } else if stale_regular {
            PreviewError::new(
                "preview_not_playable",
                format!(
                    "预览状态为 {}，旧预览文件不可作为可播放预览提供",
                    preview_state_name(status.state)
                ),
            )
        } else {
            PreviewError::new("preview_missing", "预览文件不存在")
        },
        revision_id,
        preview_path,
    );
    let effective_state = if untrusted {
        PreviewState::Failed
    } else {
        status.state
    };
    let reason = if let Some(reason) = untrusted_reason {
        reason
    } else if stale_regular {
        "preview_state_not_playable"
    } else if status.state == PreviewState::Failed {
        "preview_state_failed"
    } else {
        "preview_missing"
    };
    let mut details = Map::new();
    details.insert(
        "version".into(),
        json!({ "id": revision_id, "number": revision_number }),
    );
    details.insert("preview_state".into(), json!(effective_state));
    details.insert("preview_error".into(), json!(preview_error));
    details.insert(
        "preview_path".into(),
        json!(relative_preview_locator(revision_id)),
    );
    details.insert("reason".into(), json!(reason));
    if !untrusted {
        details.insert(
            "retry".into(),
            json!({
                "tool": "project_task",
                "action": "preview",
                "input": { "version": revision_id.to_string(), "retry": true }
            }),
        );
    }
    let message = if let Some(reason) = untrusted_reason {
        if reason == "preview_permission_error" || reason == "preview_io_error" {
            format!("{context}：预览文件不可访问（权限不足或文件系统错误）；拒绝读取或输出")
        } else {
            format!(
                "{context}：预览路径不是固定 revision 目录内的普通文件（preview_missing）；拒绝读取或输出符号链接、目录或特殊文件"
            )
        }
    } else if stale_regular {
        format!(
            "{context}：该版本预览状态为 {}，旧预览文件不可作为可播放预览提供；请用 preview input.retry=true 重新生成固定版本预览",
            preview_state_name(status.state)
        )
    } else if status.state == PreviewState::Failed {
        format!("{context}：该版本预览生成失败；可用 preview 动作 input.retry=true 重试同一版本预览")
    } else {
        format!("{context}：该版本还没有可播放预览；请用 preview 动作 input.retry=true 生成/恢复同一版本预览")
    };
    let code = if untrusted || status.state == PreviewState::Failed {
        ERR_PREVIEW_FAILED
    } else {
        ERR_PREVIEW_UNAVAILABLE
    };
    let mut error = ToolError::new(code, message).with_details(Value::Object(details));
    if untrusted {
        error = error.with_retryable(false);
    } else if status.state == PreviewState::Failed {
        error = error.with_retryable(true);
    }
    error
}

fn preview_retry_worker_error(
    _error_text: String,
    cancelled: bool,
    revision_id: Uuid,
    revision_number: Option<usize>,
    preview_path: &Path,
    initial_state: PreviewState,
    latest_status: Option<&PreviewStatus>,
    file_state: &PreviewFileState,
) -> ToolError {
    let untrusted_reason = file_state.untrusted_reason();
    let untrusted = untrusted_reason.is_some();
    let preview_error = sanitize_preview_error(
        if let Some(reason) = untrusted_reason {
            untrusted_preview_error(reason)
        } else if let Some(error) = latest_status.and_then(|status| status.error.clone()) {
            error
        } else {
            PreviewError::new("preview_failed", "预览生成失败")
        },
        revision_id,
        preview_path,
    );
    let effective_state = if untrusted {
        PreviewState::Failed
    } else {
        latest_status.map(|status| status.state).unwrap_or(PreviewState::Failed)
    };
    let code = if cancelled {
        ERR_CANCELLED
    } else {
        ERR_PREVIEW_FAILED
    };
    let message = if cancelled {
        "预览恢复已取消；未确认写入的操作不会谎报成功".to_string()
    } else if let Some(reason) = untrusted_reason {
        if reason == "preview_permission_error" || reason == "preview_io_error" {
            "预览文件不可访问（权限不足或文件系统错误）；拒绝读取、覆盖或重试".to_string()
        } else {
            "预览路径不是固定 revision 目录内的普通文件（preview_missing）；拒绝读取、覆盖或重试符号链接、目录或特殊文件".to_string()
        }
    } else {
        format!(
            "预览恢复失败（状态：{}）；未确认写入的操作不会谎报成功",
            preview_state_name(effective_state)
        )
    };
    let reason = untrusted_reason.unwrap_or(if cancelled { "cancelled" } else { "worker_error" });
    ToolError::new(code, message)
        .with_retryable(false)
        .with_details(json!({
            "committed": true,
            "version": { "id": revision_id, "number": revision_number },
            "preview_state": effective_state,
            "preview_error": preview_error,
            "state_before": initial_state,
            "preview_path": relative_preview_locator(revision_id),
            "reason": reason,
            "preview_retry": true,
        }))
}

struct StagedPreview {
    _dir: tempfile::TempDir,
    path: PathBuf,
    size: u64,
}

impl StagedPreview {
    fn scratch(&self) -> &Path {
        self._dir.path()
    }
}

#[cfg(unix)]
fn open_preview_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW | O_NONBLOCK
        options.custom_flags(0o400000 | 0o4000);
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW | O_NONBLOCK
        options.custom_flags(0x0100 | 0x0004);
    }
    options.open(path)
}

#[cfg(not(unix))]
fn open_preview_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).open(path)
}

struct PreviewStageFailure {
    code: &'static str,
    reason: &'static str,
    message: String,
}

impl PreviewStageFailure {
    fn new(code: &'static str, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
        }
    }
}

#[cfg(target_os = "linux")]
fn is_symlink_loop_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(40)
}

#[cfg(target_os = "macos")]
fn is_symlink_loop_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(62)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_symlink_loop_error(_error: &std::io::Error) -> bool {
    false
}

fn map_stage_io_error(error: std::io::Error, action: &str) -> PreviewStageFailure {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        PreviewStageFailure::new(
            "preview_permission_error",
            "preview_permission_error",
            format!("{action}：权限不足（{error}）"),
        )
    } else if error.kind() == std::io::ErrorKind::NotFound {
        PreviewStageFailure::new(
            "preview_missing",
            "preview_missing",
            format!("{action}：预览文件已不存在（{error}）"),
        )
    } else if is_symlink_loop_error(&error) {
        PreviewStageFailure::new(
            "preview_missing",
            "untrusted_preview_path",
            format!("{action}：预览在信任检查后变成符号链接，拒绝跟随（{error}）"),
        )
    } else {
        PreviewStageFailure::new(
            "preview_io_error",
            "preview_io_error",
            format!("{action}：文件系统错误（{error}）"),
        )
    }
}

fn stage_preview_copy(
    revision_id: Uuid,
    path: &Path,
    expected_size: u64,
    identity: &PreviewFileIdentity,
) -> Result<StagedPreview, PreviewStageFailure> {
    // TOCTOU hardening: open the leaf without following symlinks (plus
    // O_NONBLOCK on Unix), require its opened object identity to match the
    // trusted pre-check metadata, then copy into a private temp directory.
    // Downstream FFmpeg/frame/export/transcription code only receives this
    // staged copy; TempDir cleanup removes it even on errors/unwind.
    let mut source = open_preview_no_follow(path)
        .map_err(|error| map_stage_io_error(error, "安全打开预览失败"))?;
    let metadata = source
        .metadata()
        .map_err(|error| map_stage_io_error(error, "读取预览元数据失败"))?;
    if !metadata.file_type().is_file() {
        return Err(PreviewStageFailure::new(
            "preview_missing",
            "untrusted_preview_path",
            "预览不是普通文件",
        ));
    }
    if !preview_identity_matches(&metadata, identity) {
        return Err(PreviewStageFailure::new(
            "preview_missing",
            "untrusted_preview_path",
            "预览在信任检查后发生变化（对象身份不一致），拒绝读取",
        ));
    }
    let dir = tempfile::Builder::new()
        .prefix(&format!("cutline-preview-stage-{revision_id}-"))
        .tempdir()
        .map_err(|error| map_stage_io_error(error, "无法创建预览私有暂存目录"))?;
    let staged_path = dir.path().join("preview.mp4");
    let mut destination = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_path)
        .map_err(|error| map_stage_io_error(error, "无法创建预览私有暂存文件"))?;
    let copied = std::io::copy(&mut source, &mut destination)
        .map_err(|error| map_stage_io_error(error, "复制预览到私有暂存失败"))?;
    if copied != expected_size {
        return Err(PreviewStageFailure::new(
            "preview_missing",
            "preview_staging_changed",
            format!("预览在复制期间发生变化：期望 {expected_size} 字节，实际 {copied} 字节"),
        ));
    }
    let _ = destination.sync_all();
    Ok(StagedPreview {
        _dir: dir,
        path: staged_path,
        size: copied,
    })
}

async fn stage_playable_preview(
    workspace: &Workspace,
    revision_id: Uuid,
    revision_number: Option<usize>,
    context: &str,
) -> Result<StagedPreview, ToolError> {
    let preview_path = workspace.revision_dir(revision_id).join("preview.mp4");
    let (status, file_state) = trusted_preview_status(workspace, revision_id).await?;
    let access = match (&file_state, status.state) {
        (
            PreviewFileState::Regular {
                path,
                size,
                identity,
            },
            PreviewState::Playable,
        ) => Some((path.clone(), *size, identity.clone())),
        _ => None,
    };
    let Some((path, size, identity)) = access else {
        return Err(preview_unavailable_tool_error(
            revision_id,
            revision_number,
            &preview_path,
            &status,
            &file_state,
            context,
        ));
    };
    match stage_preview_copy(revision_id, &path, size, &identity) {
        Ok(staged) => Ok(staged),
        Err(failure) => {
            let preview_error = sanitize_preview_error(
                PreviewError::new(
                    failure.code,
                    format!("{}（{}）", failure.message, failure.reason),
                ),
                revision_id,
                &preview_path,
            );
            Err(ToolError::new(
                ERR_PREVIEW_FAILED,
                format!("{context}：{}", preview_error.message),
            )
            .with_retryable(false)
            .with_details(json!({
                "version": { "id": revision_id, "number": revision_number },
                "preview_state": "failed",
                "preview_error": preview_error,
                "preview_path": relative_preview_locator(revision_id),
                "reason": failure.reason,
                "retry": {
                    "tool": "project_task",
                    "action": "preview",
                    "input": { "version": revision_id.to_string(), "retry": true }
                }
            })))
        }
    }
}

fn effective_timeline_revision(
    project: &Project,
    target: Option<TaskSampleTarget>,
    raw_id: Option<&str>,
) -> Option<Uuid> {
    let hint = raw_id.map(str::trim).filter(|value| !value.is_empty());
    let choose_timeline = match target {
        Some(TaskSampleTarget::Timeline) => true,
        Some(TaskSampleTarget::Source) => false,
        None => match hint {
            Some(s)
                if matches!(s.to_ascii_lowercase().as_str(), "current" | "latest")
                    || s.starts_with('v')
                    || s.starts_with('V')
                    || s.starts_with('r') =>
            {
                true
            }
            Some(_) => false,
            None => project.current.is_some(),
        },
    };
    if !choose_timeline {
        return None;
    }
    match hint {
        Some(raw) => project.resolve_revision_id(raw).ok(),
        None => project.current,
    }
}

fn proof_image_omission(
    frames: &[i64],
    revision_id: Uuid,
    reason: &str,
    detail: Option<String>,
) -> Value {
    let retrieval = if reason == "preview_not_playable" || reason == "preview_missing" {
        json!({
            "tool": "project_task",
            "action": "preview",
            "input": { "version": revision_id.to_string(), "retry": true },
            "note": if reason == "preview_missing" {
                "该固定版本的预览缺失或不是预期 revision 目录内的普通文件（preview_missing），证明帧图片已省略；请先修复/移除异常预览路径并用显式 retry 恢复固定版本预览，再重放同一 request_id 取回证明帧图片。"
            } else {
                "该固定版本的预览尚未可播放，证明帧图片已省略；先显式重试/恢复预览，再重放同一 request_id 取回证明帧图片。"
            }
        })
    } else {
        let mut input = Map::new();
        input.insert("target".into(), json!("timeline"));
        input.insert("id".into(), json!(revision_id.to_string()));
        input.insert("frames".into(), json!(frames));
        input.insert("compact".into(), json!(true));
        json!({
            "tool": "project_task",
            "action": "view_frames",
            "input": Value::Object(input),
            "note": "证明帧图片未能附上；可从已提交固定版本读取这些帧，或用相同 request_id 重放取回。"
        })
    };
    let mut omitted = json!({
        "images_omitted": true,
        "images_omitted_reason": reason,
        "images_omitted_count": 1,
        "retrieval": retrieval,
    });
    if let Some(detail) = detail {
        omitted["images_omitted_detail"] = json!(detail);
    }
    omitted
}

/// Materialize the proof storyboard JPEG for a committed (fresh or replayed)
/// result from the fixed revision's existing preview file. When the preview is
/// not playable or extraction fails, return explicit omission metadata plus an
/// executable retrieval recipe instead of silently dropping the image.
async fn materialize_proof_image(
    engines: &Engines,
    workspace: &Workspace,
    outcome: &mut EditApplicationOutcome,
) -> Option<Value> {
    outcome.proof_jpeg = None;
    if outcome.proof_frames.is_empty() {
        return None;
    }
    let revision_id = outcome.commit.revision_id;
    if outcome.commit.preview_state == PreviewState::Playable {
        match stage_playable_preview(
            workspace,
            revision_id,
            Some(outcome.revision.number),
            "证明帧图片",
        )
        .await
        {
            Ok(staged) => {
                let tile_px = if matches!(outcome.content, EditApplicationContent::CompactText(_)) {
                    240
                } else {
                    320
                };
                match crate::media::storyboard_sized(
                    engines,
                    &staged.path,
                    staged.scratch(),
                    &outcome.proof_frames,
                    outcome.revision.rate,
                    outcome.proof_frames.len().min(4),
                    tile_px,
                )
                .await
                {
                    Ok(strip) => {
                        outcome.proof_jpeg = Some(strip);
                        return None;
                    }
                    Err(_error) => {
                        return Some(proof_image_omission(
                            &outcome.proof_frames,
                            revision_id,
                            "proof_image_unavailable",
                            Some("证明帧图片提取失败".to_string()),
                        ));
                    }
                }
            }
            Err(error) => {
                let reason = match error
                    .details
                    .as_ref()
                    .and_then(|details| details.get("reason"))
                    .and_then(Value::as_str)
                {
                    Some("preview_state_not_playable") => "preview_not_playable",
                    Some("preview_staging_failed") => "proof_image_unavailable",
                    _ => "preview_missing",
                };
                return Some(proof_image_omission(
                    &outcome.proof_frames,
                    revision_id,
                    reason,
                    Some(error.message.clone()),
                ));
            }
        }
    }
    let file_state = preview_file_state(workspace, revision_id);
    let untrusted = file_state.is_untrusted();
    let reason = if untrusted {
        "preview_missing"
    } else {
        "preview_not_playable"
    };
    let detail = if let Some(reason) = file_state.untrusted_reason() {
        Some(format!(
            "{}（{}；拒绝符号链接、目录、特殊文件或目录外目标）",
            untrusted_preview_error(reason).message,
            reason
        ))
    } else {
        Some(format!(
            "预览状态为 {}，旧预览文件不可作为可播放预览读取",
            preview_state_name(outcome.commit.preview_state)
        ))
    };
    Some(proof_image_omission(
        &outcome.proof_frames,
        revision_id,
        reason,
        detail,
    ))
}

fn edit_success_envelope(
    outcome: &EditApplicationOutcome,
    snapshot: &Project,
    workspace_dir: &Path,
    data_dir: &Path,
    omission: Option<&Value>,
) -> Result<Value, ToolError> {
    let project = ProjectSummary::from_project(snapshot, workspace_dir, None);
    let commit = serde_json::to_value(&outcome.commit)
        .map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化提交凭据"))?;
    let mut envelope = json!({
        "ok": true,
        "command": "project.task",
        "action": "apply_edit",
        "project": project,
        "data_dir": data_dir,
        "summary": outcome.summary,
        "result": edit_content_value(outcome),
        "commit": commit,
    });
    if let Some(jpeg) = &outcome.proof_jpeg {
        let mut blocks = vec![json!({ "type": "text", "text": envelope.to_string() })];
        blocks.push(json!({
            "type": "image",
            "data": STANDARD.encode(jpeg),
            "mimeType": "image/jpeg",
        }));
        return Ok(json!({ "__cutline_mcp_content": blocks }));
    }
    if let (Some(omission), Some(root)) = (omission.and_then(Value::as_object), envelope.as_object_mut()) {
        for (key, value) in omission {
            root.insert(key.clone(), value.clone());
        }
    }
    Ok(envelope)
}

async fn preview_failed_error(
    outcome: &EditApplicationOutcome,
    workspace: &Workspace,
    workspace_dir: &Path,
) -> ToolError {
    let snapshot = workspace.snapshot().await;
    let revision_id = outcome.commit.revision_id;
    let preview_path = workspace.revision_dir(revision_id).join("preview.mp4");
    let safe_outcome_preview_error = outcome
        .commit
        .preview_error
        .clone()
        .map(|error| sanitize_preview_error(error, revision_id, &preview_path));
    let mut safe_commit = outcome.commit.clone();
    safe_commit.preview_error = safe_outcome_preview_error.clone();
    let commit = serde_json::to_value(&safe_commit).unwrap_or(Value::Null);
    let preview_error = safe_outcome_preview_error
        .as_ref()
        .map(|error| json!(error))
        .unwrap_or(Value::Null);
    let project = ProjectSummary::from_project(&snapshot, workspace_dir, None);
    let mut project_value = serde_json::to_value(&project).unwrap_or_else(|_| json!({}));
    if let Some(object) = project_value.as_object_mut() {
        object.remove("workspace_dir");
        object.insert("name".into(), json!("项目"));
    }
    let mut extra = Map::new();
    extra.insert("command".into(), json!("project.task"));
    extra.insert("action".into(), json!("apply_edit"));
    extra.insert("project".into(), project_value);
    extra.insert("summary".into(), json!(outcome.summary));
    extra.insert(
        "result".into(),
        json!({
            "committed": outcome.commit.committed,
            "revision_id": outcome.commit.revision_id,
            "revision_number": outcome.commit.revision_number,
            "preview_state": outcome.commit.preview_state,
        }),
    );
    extra.insert("commit".into(), commit.clone());
    if !outcome.proof_frames.is_empty() {
        let untrusted = matches!(
            preview_file_state(workspace, outcome.commit.revision_id),
            PreviewFileState::Untrusted { .. }
        );
        let reason = if untrusted
            || outcome
                .commit
                .preview_error
                .as_ref()
                .is_some_and(|error| error.code == "preview_missing")
        {
            "preview_missing"
        } else {
            "preview_not_playable"
        };
        let detail = untrusted.then(|| {
            "预览路径不是固定 revision 目录内的普通文件（preview_missing）；拒绝符号链接、目录、特殊文件或目录外目标".to_string()
        });
        let omission = proof_image_omission(
            &outcome.proof_frames,
            outcome.commit.revision_id,
            reason,
            detail,
        );
        if let Some(fields) = omission.as_object() {
            for (key, value) in fields {
                extra.insert(key.clone(), value.clone());
            }
        }
    }
    ToolError::new(
        ERR_PREVIEW_FAILED,
        format!(
            "版本 {} 已提交，但预览生成失败：{}",
            revision_id,
            safe_outcome_preview_error
                .as_ref()
                .map(|error| error.message.as_str())
                .unwrap_or("预览不可用")
        ),
    )
    .with_retryable(true)
    .with_details(json!({
        "committed": outcome.commit.committed,
        "revision_id": outcome.commit.revision_id,
        "revision_number": outcome.commit.revision_number,
        "replayed": outcome.commit.replayed,
        "preview_state": outcome.commit.preview_state,
        "preview_error": preview_error,
    }))
    .with_extra_map(
        extra
            .into_iter()
            .map(|(key, value)| {
                (
                    key,
                    sanitize_preview_json(value, revision_id, &preview_path),
                )
            })
            .collect(),
    )
}

fn unauthorized_path(message: impl Into<String>) -> ToolError {
    ToolError::new(ERR_UNAUTHORIZED_PATH, message)
}

fn reject_escape_components(path: &Path) -> Result<(), ToolError> {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(unauthorized_path("路径不能包含父目录或根前缀"));
    }
    Ok(())
}

fn path_is_within_data_dir(canonical: &Path, data_dir: &Path) -> bool {
    fs::canonicalize(data_dir).is_ok_and(|canon_data| canonical.starts_with(canon_data))
}

fn resolve_import_path(workspace_dir: &Path, data_dir: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    if raw.trim().is_empty() {
        return Err(ToolError::new(locate::ERR_INVALID_ARGUMENTS, "import.path 不能为空"));
    }
    let raw_path = Path::new(raw);
    reject_escape_components(raw_path)?;
    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        workspace_dir.join(raw_path)
    };
    let canonical = fs::canonicalize(&candidate).map_err(|_| {
        unauthorized_path("导入文件不存在或无法访问；只允许工作区内已存在的文件")
    })?;
    if !canonical.starts_with(workspace_dir) {
        return Err(unauthorized_path("导入路径必须位于已授权工作区内"));
    }
    if path_is_within_data_dir(&canonical, data_dir) {
        return Err(unauthorized_path("不能导入 Cutline 数据目录内的文件"));
    }
    let metadata = fs::metadata(&canonical).map_err(|_| unauthorized_path("无法读取导入文件信息"))?;
    if !metadata.is_file() {
        return Err(unauthorized_path("导入路径必须是普通文件"));
    }
    Ok(canonical)
}

/// Open or reuse a bound MCP project without re-importing workspace files on
/// reopen. Initial creation still delegates to `locate::open_project` (which
/// scans/binds the workspace once); an existing binding returns its persisted
/// state unchanged so exports/explicit imports are never re-imported as new
/// source media on subsequent opens. This avoids the shared `workspace_sync`
/// re-scan defect inside the MCP surface; CLI/API/Pi entries remain documented
/// separately for the coordinator.
async fn open_or_reuse_project(
    data_dir: &Path,
    folder: &str,
) -> Result<locate::OpenOutcome, ToolError> {
    let workspace_dir = locate::authorize_workspace_dir(folder, data_dir)
        .map_err(ToolError::from)?;
    if data_dir.exists() && data_dir.join("projects").is_dir() {
        match open_existing_store(data_dir) {
            Ok(store) => {
                if let Some(workspace) = store.find_by_workspace_dir(&workspace_dir).await {
                    let snapshot = workspace.snapshot().await;
                    let project =
                        ProjectSummary::from_project(&snapshot, &workspace_dir, Some(false));
                    return Ok(locate::OpenOutcome {
                        project,
                        data_dir: store.data_dir().to_path_buf(),
                    });
                }
                drop(store);
            }
            Err(error) if error.code == locate::ERR_PROJECT_NOT_FOUND => {}
            Err(error) => return Err(error),
        }
    }
    locate::open_project(folder, data_dir).await.map_err(ToolError::from)
}

/// Record the workspace-relative path on newly imported sound/video/artwork
/// entries so later workspace scans recognize the source file as already
/// represented instead of importing a duplicate asset. The source bytes are
/// never modified; only the newly-created project entry is annotated.
async fn record_imported_workspace_binding(
    workspace: &Workspace,
    before: &Project,
    relative: &str,
) {
    let snapshot = workspace.snapshot().await;
    let new_assets: Vec<Uuid> = snapshot
        .assets
        .iter()
        .filter(|asset| {
            asset.workspace_rel.is_none()
                && !before.assets.iter().any(|old| old.id == asset.id)
        })
        .map(|asset| asset.id)
        .collect();
    let new_sounds: Vec<Uuid> = snapshot
        .sounds
        .iter()
        .filter(|sound| {
            sound.workspace_rel.is_none()
                && !before.sounds.iter().any(|old| old.id == sound.id)
        })
        .map(|sound| sound.id)
        .collect();
    let new_artwork: Vec<Uuid> = snapshot
        .artwork
        .iter()
        .filter(|item| {
            item.workspace_rel.is_none()
                && !before.artwork.iter().any(|old| old.id == item.id)
        })
        .map(|item| item.id)
        .collect();
    if new_assets.is_empty() && new_sounds.is_empty() && new_artwork.is_empty() {
        return;
    }
    let relative = relative.to_string();
    let _ = workspace
        .update(|project| {
            for asset in &mut project.assets {
                if new_assets.contains(&asset.id) && asset.workspace_rel.is_none() {
                    asset.workspace_rel = Some(relative.clone());
                }
            }
            for sound in &mut project.sounds {
                if new_sounds.contains(&sound.id) && sound.workspace_rel.is_none() {
                    sound.workspace_rel = Some(relative.clone());
                }
            }
            for item in &mut project.artwork {
                if new_artwork.contains(&item.id) && item.workspace_rel.is_none() {
                    item.workspace_rel = Some(relative.clone());
                }
            }
            Ok(())
        })
        .await;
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
struct OwnerBackend {
    app: Arc<crate::api::App>,
    owners: Arc<WorkspaceOwners>,
}

/// Store handle used by [`ApplicationHandler`]: either an independently opened
/// store (standalone CLI/MCP) or the owner service's already-open Store (owner
/// worker dispatch). The owner path never calls `Store::open` again.
enum StoreAccess {
    Owned(Store),
    Shared(Arc<crate::api::App>),
}

impl StoreAccess {
    fn store(&self) -> &Store {
        match self {
            Self::Owned(store) => store,
            Self::Shared(app) => &app.store,
        }
    }
}

impl Deref for StoreAccess {
    type Target = Store;

    fn deref(&self) -> &Store {
        self.store()
    }
}

pub struct ApplicationHandler {
    data_dir: PathBuf,
    store_gate: AsyncMutex<()>,
    engines: Engines,
    provider: Result<Provider, String>,
    owner: Option<OwnerBackend>,
    route_to_owner: bool,
}

impl ApplicationHandler {
    pub fn new(data_dir: PathBuf) -> Self {
        let provider = Provider::from_env().map_err(|_| "模型服务配置无效".to_string());
        Self {
            data_dir,
            store_gate: AsyncMutex::new(()),
            engines: Engines::from_env(),
            provider,
            owner: None,
            route_to_owner: true,
        }
    }

    /// Local recovery handler used when replaying a confirmed durable commit:
    /// it must never route back through the owner channel (which could be the
    /// same uncertain/stale endpoint and recurse during recovery).
    pub(crate) fn local_replay(data_dir: PathBuf) -> Self {
        let mut handler = Self::new(data_dir);
        handler.route_to_owner = false;
        handler
    }

    /// Handler used inside the owner service process. It reuses the service's
    /// already-open Store/Engines/Provider and held WorkspaceOwners leases, and
    /// never routes a request back to the owner channel.
    pub(crate) async fn for_owner(
        app: Arc<crate::api::App>,
        owners: Arc<WorkspaceOwners>,
    ) -> Self {
        let provider = app.provider.read().await.clone();
        let data_dir = app.store.data_dir().to_path_buf();
        Self {
            data_dir,
            store_gate: AsyncMutex::new(()),
            engines: Engines::from_env(),
            provider: Ok(provider),
            owner: Some(OwnerBackend { app, owners }),
            route_to_owner: false,
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn provider(&self) -> Result<&Provider, ToolError> {
        self.provider.as_ref().map_err(|_| ToolError::new(ERR_INTERNAL, "模型服务配置无效"))
    }

    fn engines(&self) -> &Engines {
        match &self.owner {
            Some(owner) => &owner.app.engines,
            None => &self.engines,
        }
    }

    fn store_access(&self) -> Result<StoreAccess, ToolError> {
        match &self.owner {
            Some(owner) => Ok(StoreAccess::Shared(owner.app.clone())),
            None => open_existing_store(&self.data_dir).map(StoreAccess::Owned),
        }
    }

    fn check_owner_workspace_lease(
        &self,
        workspace_dir: &Path,
        has_bound_project: bool,
    ) -> Result<(), ToolError> {
        let Some(owner) = &self.owner else { return Ok(()) };
        owner
            .owners
            .check_held_identity(workspace_dir, has_bound_project)
            .map_err(|error| ToolError::from(locate::map_owner_error(&error)))
    }

    async fn open_or_reuse_project(
        &self,
        folder: &str,
        cancel: &CancellationToken,
    ) -> Result<locate::OpenOutcome, ToolError> {
        if let Some(owner) = &self.owner {
            return crate::session::transport::owner::owner_open_or_reuse_project(
                &owner.app,
                &owner.owners,
                self.engines(),
                folder,
                cancel,
            )
            .await
            .map_err(ToolError::from);
        }
        open_or_reuse_project(&self.data_dir, folder).await
    }

    /// Acquire the per-handler store gate but remain cancellable while waiting
    /// behind another request/job.
    async fn lock_store_gate(
        &self,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, ToolError> {
        ensure_not_cancelled(cancel)?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ToolError::cancelled()),
            guard = self.store_gate.lock() => Ok(guard),
        }
    }

    async fn resolve_bound_revision_uuid(
        &self,
        folder: &str,
        project_id: Option<Uuid>,
        version: &str,
        cancel: &CancellationToken,
    ) -> Result<String, ToolError> {
        ensure_not_cancelled(cancel)?;
        let (_workspace, _workspace_dir, snapshot, _store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let revision_id = snapshot
            .resolve_revision_id(version)
            .map_err(|_| ToolError::new(ERR_REVISION_NOT_FOUND, "无法定位指定版本"))?;
        ensure_not_cancelled(cancel)?;
        Ok(revision_id.to_string())
    }

    /// Pin execution-time revision/asset selectors for a queued async job
    /// before it is spawned. A later cursor move cannot redirect the job.
    async fn prepare_job_call(
        &self,
        call: ToolCall,
        cancel: &CancellationToken,
    ) -> Result<ToolCall, ToolError> {
        match call {
            ToolCall::ExportTimeline {
                folder,
                format,
                version,
                project_id,
                job,
            } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let pinned = self
                    .resolve_bound_revision_uuid(&folder, project_id, &version, cancel)
                    .await?;
                Ok(ToolCall::ExportTimeline {
                    folder,
                    format,
                    version: pinned,
                    project_id,
                    job,
                })
            }
            ToolCall::ProjectTask {
                folder,
                action:
                    ProjectTaskAction::Export {
                        format,
                        version,
                        project_id,
                        path,
                        overwrite,
                        operation_id,
                    },
                job,
            } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let pinned = self
                    .resolve_bound_revision_uuid(&folder, project_id, &version, cancel)
                    .await?;
                Ok(ToolCall::ProjectTask {
                    folder,
                    action: ProjectTaskAction::Export {
                        format,
                        version: pinned,
                        project_id,
                        path,
                        overwrite,
                        operation_id,
                    },
                    job,
                })
            }
            ToolCall::ProjectTask {
                folder,
                action:
                    ProjectTaskAction::Transcribe {
                        target,
                        id,
                        language,
                        force,
                        words_for,
                        compact,
                    },
                job,
            } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let (_workspace, _workspace_dir, snapshot, _store) =
                    self.locate_bound_workspace(&folder, None).await?;
                let pinned = resolve_transcribe_target(&snapshot, target, id.as_deref());
                drop(_guard);
                match pinned {
                    Some((timeline, resolved_id)) => Ok(ToolCall::ProjectTask {
                        folder,
                        action: ProjectTaskAction::Transcribe {
                            target: Some(if timeline {
                                TaskSampleTarget::Timeline
                            } else {
                                TaskSampleTarget::Source
                            }),
                            id: Some(resolved_id.to_string()),
                            language,
                            force,
                            words_for,
                            compact,
                        },
                        job,
                    }),
                    None => Err(ToolError::new(ERR_ACTION_FAILED, "语音转写失败")),
                }
            }
            other => Ok(other),
        }
    }

    /// Fixed-version delivery bundle (`export format="package"`): D01 package
    /// publication bound to an explicit revision id, reusing B04 path rules,
    /// B08 owner/export-attempt markers and B05 cancellation semantics.
    async fn handle_package_export(
        &self,
        folder: &str,
        project_id: Option<Uuid>,
        version: &str,
        path: Option<String>,
        overwrite: bool,
        operation_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let _guard = self.lock_store_gate(cancel).await?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        ensure_not_cancelled(cancel)?;
        let revision_id = snapshot
            .resolve_revision_id(version)
            .map_err(|_| ToolError::new(ERR_REVISION_NOT_FOUND, "无法定位指定版本"))?;
        let revision = snapshot
            .revision(revision_id)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
        let revision_number = revision.number;
        let default_relative = format!("cutline-exports/cutline-v{revision_number}-package");
        let plan = PackageTargetPlan::prepare(
            &workspace_dir,
            &data_dir,
            path.as_deref(),
            &default_relative,
        )?;
        let existing = inspect_existing_package_target(
            &plan,
            &snapshot,
            revision_id,
            revision_number,
            overwrite,
        )?;
        let (replace_existing, reused_disk) = match existing {
            ExistingPackageTarget::Reuse(disk) => (false, Some(disk)),
            ExistingPackageTarget::Replace => (true, None),
            ExistingPackageTarget::Absent => (false, None),
        };
        if let Some(disk) = reused_disk {
            ensure_not_cancelled(cancel)?;
            let result_value = build_package_result_value(
                revision_id,
                revision_number,
                &plan.target,
                &plan.relative_path,
                &disk.manifest,
                &disk.manifest_sha256,
                &disk.version_info,
                &disk.compatibility,
                &disk.report,
                &[],
                false,
                true,
                disk.total_bytes,
            );
            let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
            return Ok(task_envelope(
                "export",
                &project,
                &data_dir,
                "固定版本交付包已存在且完整未修改，已复用现有包",
                result_value,
                Vec::new(),
            ));
        }
        ensure_not_cancelled(cancel)?;
        let created_dirs = plan.create_missing_parents()?;
        let attempt_operation = operation_id
            .as_deref()
            .filter(|value| valid_export_operation_id(value));
        let mut attempt_marker = match attempt_operation {
            Some(operation_id) => Some(ExportAttemptMarker::prepare(
                &workspace.dir,
                json!({
                    "version": EXPORT_ATTEMPT_VERSION,
                    "operation_id": operation_id,
                    "project_id": snapshot.id,
                    "relative_path": &plan.relative_path,
                    "format": TaskExportFormat::Package.as_str(),
                    "revision_id": revision_id,
                    "revision_number": revision_number,
                    "overwrite": overwrite,
                    "bytes": 0u64,
                    "sha256": "0".repeat(64),
                    "state": "preparing",
                }),
            )?),
            None => None,
        };
        ensure_not_cancelled(cancel)?;
        let workspace_clone = workspace.clone();
        let snapshot_clone = snapshot.clone();
        let target = plan.target.clone();
        let request_id = attempt_operation.map(str::to_owned);
        let publish_outcome = tokio::task::spawn_blocking(move || {
            let mut options =
                FixedDeliveryPackageOptions::new().with_replace_existing(replace_existing);
            if let Some(request_id) = request_id {
                options = options.with_request_id(request_id);
            }
            publish_fixed_delivery_package(
                &workspace_clone,
                &snapshot_clone,
                revision_id,
                &target,
                options,
            )
        })
        .await
        .map_err(|_| ToolError::new(ERR_INTERNAL, "成包导出线程异常"))?;
        let fixed_result: FixedDeliveryPackageResult = match publish_outcome {
            Ok(result) => result,
            Err(error) => {
                drop(created_dirs);
                drop(attempt_marker);
                return Err(map_delivery_publish_error(error));
            }
        };
        created_dirs.commit();
        let total_bytes = package_total_bytes(&plan.target).map_err(|reason| {
            ToolError::new(ERR_ACTION_FAILED, format!("无法核对交付包文件大小：{reason}"))
        })?;
        if let Some(marker) = attempt_marker.as_mut() {
            marker.preserve_evidence();
            if marker
                .mark_published_with(
                    total_bytes,
                    fixed_result.published.manifest_sha256.clone(),
                )
                .is_err()
            {
                return Err(export_marker_finalize_error(
                    TaskExportFormat::Package,
                    &plan.relative_path,
                    revision_id,
                    revision_number,
                    total_bytes,
                    operation_id.as_deref(),
                ));
            }
        }
        let result_value = build_package_result_value(
            revision_id,
            revision_number,
            &plan.target,
            &plan.relative_path,
            &fixed_result.published.manifest,
            &fixed_result.published.manifest_sha256,
            &fixed_result.version_info,
            &fixed_result.compatibility,
            &fixed_result.published.report,
            &fixed_result.published.warnings,
            fixed_result.published.replaced_existing,
            false,
            total_bytes,
        );
        let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
        Ok(task_envelope(
            "export",
            &project,
            &data_dir,
            "成包导出完成",
            result_value,
            Vec::new(),
        ))
    }

    async fn open_project(&self, folder: &str, cancel: &CancellationToken) -> Result<Value, ToolError> {
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let outcome = self.open_or_reuse_project(folder, cancel).await?;
        ensure_not_cancelled(cancel)?;
        to_json(&ProjectEnvelope {
            ok: true,
            command: "project.open",
            project: &outcome.project,
            data_dir: &outcome.data_dir,
        })
    }

    async fn locate_project(&self, folder: &str, cancel: &CancellationToken) -> Result<Value, ToolError> {
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let outcome = if self.owner.is_some() {
            let workspace_dir = locate::authorize_workspace_dir(folder, &self.data_dir)
                .map_err(ToolError::from)?;
            let store = self.store_access()?;
            let bound = store.find_by_workspace_dir(&workspace_dir).await.is_some();
            self.check_owner_workspace_lease(&workspace_dir, bound)?;
            locate::locate_project_with_store(&store, folder)
                .await
                .map_err(ToolError::from)?
        } else {
            locate::locate_project(folder, &self.data_dir).await.map_err(ToolError::from)?
        };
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
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let options = InspectOptions { compact, detail, expected_project: project_id };
        let outcome = if self.owner.is_some() {
            let workspace_dir = locate::authorize_workspace_dir(folder, &self.data_dir)
                .map_err(ToolError::from)?;
            let store = self.store_access()?;
            let bound = store.find_by_workspace_dir(&workspace_dir).await.is_some();
            self.check_owner_workspace_lease(&workspace_dir, bound)?;
            locate::inspect_project_with_store(&store, folder, &options)
                .await
                .map_err(ToolError::from)?
        } else {
            locate::inspect_project_at(folder, &self.data_dir, &options)
                .await
                .map_err(ToolError::from)?
        };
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
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let workspace_dir = locate::authorize_workspace_dir(folder, &self.data_dir)
            .map_err(ToolError::from)?;
        let store = self.store_access()?;
        let workspace = store
            .find_by_workspace_dir(&workspace_dir)
            .await
            .ok_or_else(|| ToolError::new(locate::ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目"))?;
        self.check_owner_workspace_lease(&workspace_dir, true)?;
        let snapshot = workspace.snapshot().await;
        if let Some(expected) = project_id
            && expected != snapshot.id
        {
            return Err(ToolError::new(locate::ERR_PROJECT_MISMATCH, "项目与定位到的工作区不匹配"));
        }
        let revision_id = snapshot
            .resolve_revision_id(version)
            .map_err(|_| ToolError::new(ERR_REVISION_NOT_FOUND, "无法导出指定版本"))?;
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

    async fn locate_bound_workspace(
        &self,
        folder: &str,
        project_id: Option<Uuid>,
    ) -> Result<(std::sync::Arc<Workspace>, PathBuf, Project, StoreAccess), ToolError> {
        let workspace_dir = locate::authorize_workspace_dir(folder, &self.data_dir)
            .map_err(ToolError::from)?;
        let store = self.store_access()?;
        let workspace = store
            .find_by_workspace_dir(&workspace_dir)
            .await
            .ok_or_else(|| ToolError::new(locate::ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目"))?;
        self.check_owner_workspace_lease(&workspace_dir, true)?;
        let snapshot = workspace.snapshot().await;
        if let Some(expected) = project_id
            && expected != snapshot.id
        {
            return Err(ToolError::new(locate::ERR_PROJECT_MISMATCH, "项目与定位到的工作区不匹配"));
        }
        Ok((workspace, workspace_dir, snapshot, store))
    }

    async fn run_tool_action(
        &self,
        workspace: &std::sync::Arc<Workspace>,
        workspace_dir: &Path,
        data_dir: &Path,
        action: &str,
        tool: &str,
        arguments: Value,
        create_turn: bool,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        ensure_not_cancelled(cancel)?;
        let provider = self.provider()?;
        let outcome = if create_turn {
            let write_guard = workspace
                .acquire()
                .map_err(|_| ToolError::new(ERR_WORKSPACE_BUSY, "当前项目正在处理素材或执行剪辑"))?;
            ensure_not_cancelled(cancel)?;
            let before_import = workspace.snapshot().await;
            let turn = Turn::new(
                format!("外部 Agent · {action}"),
                None,
                Some("mcp".into()),
            );
            workspace
                .begin(turn.clone(), cancel.clone())
                .await
                .map_err(|_| ToolError::new(ERR_ACTION_FAILED, "无法开始项目任务"))?;
            let mut future = Some(Box::pin(agent::use_tool(
                tool,
                arguments,
                provider,
                self.engines(),
                workspace,
                turn.id,
            )));
            // Cancel branch is polled first so a cancelled import never falls
            // through the result branch as a persisted Failed turn.
            let result = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        // Only drop the import future when no asset/sound/artwork
                        // was committed. If the manifest already contains this
                        // import, wait for its real outcome so a cancelled job
                        // can never hide an imported asset.
                        let after_import = workspace.snapshot().await;
                        if import_side_effects_committed(&before_import, &after_import) {
                            break future.take().expect("import future alive").await;
                        }
                        // Confirmed pre-commit cancellation: remove the
                        // provisional turn so the project manifest returns to
                        // its exact pre-import bytes (no side effects) and
                        // clear the active turn cancellation handle.
                        drop(future.take());
                        let _ = workspace
                            .update(|project| {
                                project.turns.retain(|existing| existing.id != turn.id);
                                Ok(())
                            })
                            .await;
                        workspace.finish(turn.id, Status::Stopped, None).await;
                        drop(write_guard);
                        return Err(ToolError::cancelled());
                    }
                    result = future.as_mut().expect("import future alive").as_mut() => break result,
                }
            };
            drop(future.take());
            // The inner future can also observe the task-local cancellation
            // token and return Err before the outer select branch runs. If the
            // cancel flag is set and no import side effect was committed,
            // clean the provisional turn instead of persisting Failed.
            if cancel.is_cancelled() {
                let after_import = workspace.snapshot().await;
                if !import_side_effects_committed(&before_import, &after_import) {
                    let _ = workspace
                        .update(|project| {
                            project.turns.retain(|existing| existing.id != turn.id);
                            Ok(())
                        })
                        .await;
                    workspace.finish(turn.id, Status::Stopped, None).await;
                    drop(write_guard);
                    return Err(ToolError::cancelled());
                }
            }
            match &result {
                Ok(_) => workspace.finish(turn.id, Status::Done, None).await,
                Err(_) => workspace.finish(turn.id, Status::Failed, Some("任务执行失败".into())).await,
            }
            drop(write_guard);
            result.map_err(|_| ToolError::new(ERR_ACTION_FAILED, safe_action_failure_message(action)))?
        } else {
            let turn_id = Uuid::new_v4();
            let mut future = Box::pin(agent::use_tool(
                tool,
                arguments,
                provider,
                self.engines(),
                workspace,
                turn_id,
            ));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ToolError::cancelled()),
                result = future.as_mut() => result
                    .map_err(|_| ToolError::new(ERR_ACTION_FAILED, safe_action_failure_message(action)))?,
            }
        };
        let (summary, result, images) = outcome_parts(outcome);
        let snapshot = workspace.snapshot().await;
        let project = ProjectSummary::from_project(&snapshot, workspace_dir, None);
        Ok(task_envelope(action, &project, data_dir, &summary, result, images))
    }

    async fn apply_edit_task(
        &self,
        workspace: &std::sync::Arc<Workspace>,
        workspace_dir: &Path,
        data_dir: &Path,
        input: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let provider = self.provider()?;
        // B01 owns the single deduplicated commit transaction and never takes
        // the workspace writer lock from the caller. Commit-only first, then
        // bind preview generation to the immutable committed revision UUID
        // through B02's worker entry point (never the low-level coordinator or
        // legacy render/publish path).
        //
        // K3 cancellation boundary (B05): a cancel requested during
        // preparation drops the uncancellable B01 future only after proving no
        // commit journal/revision was created (zero version/ledger). If a
        // pending/committed journal or revision already exists, the protected
        // commit point wins: wait for the authoritative commit outcome and
        // return its credential instead of rewriting it as cancelled. An
        // already-committed request_id is resolved from the ledger without
        // requeueing a new commit.
        let request_id = input
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if cancel.is_cancelled() {
            let already_committed = match request_id.as_deref() {
                Some(request_id) => matches!(
                    edit_application::lookup_edit_commit(workspace, request_id).await,
                    Ok(Some(_))
                ),
                None => false,
            };
            if !already_committed {
                return Err(ToolError::cancelled());
            }
        }
        let before_project = workspace.snapshot().await;
        let before_journal = commit_journal_snapshot(&workspace.dir);
        let mut outcome = {
            let mut fut = Box::pin(edit_application::submit_edit_with_options(
                workspace,
                self.engines(),
                provider,
                &input,
                EditExecutionOptions { render_preview: false },
            ));
            let resolved = loop {
                tokio::select! {
                    biased;
                    result = fut.as_mut() => break Some(result.map_err(map_edit_error)),
                    _ = cancel.cancelled() => {
                        let commit_started = match request_id.as_deref() {
                            Some(request_id) => match edit_application::lookup_edit_commit(workspace, request_id).await {
                                Ok(Some(_)) => true,
                                Ok(None) => {
                                    let after_project = workspace.snapshot().await;
                                    let after_journal = commit_journal_snapshot(&workspace.dir);
                                    edit_commit_started_or_committed(
                                        &before_project,
                                        &after_project,
                                        &before_journal,
                                        &after_journal,
                                    )
                                }
                                Err(error) => break Some(Err(map_edit_error(error))),
                            },
                            None => {
                                let after_project = workspace.snapshot().await;
                                let after_journal = commit_journal_snapshot(&workspace.dir);
                                edit_commit_started_or_committed(
                                    &before_project,
                                    &after_project,
                                    &before_journal,
                                    &after_journal,
                                )
                            }
                        };
                        if commit_started {
                            break Some(fut.await.map_err(map_edit_error));
                        }
                        break None;
                    }
                }
            };
            match resolved {
                Some(result) => result?,
                None => return Err(ToolError::cancelled()),
            }
        };

        if outcome.commit.replayed {
            // A replay after an owner crash may still see a persisted
            // Pending/Generating task whose worker lease is gone. Settle such
            // ownerless abandoned tasks before reporting the authoritative
            // preview state; a live lease (another worker still owns it) is
            // left untouched by the worker's lease check.
            let (initial_status, _) =
                trusted_preview_status(workspace, outcome.commit.revision_id).await?;
            if matches!(
                initial_status.state,
                PreviewState::Pending | PreviewState::Generating
            ) {
                let _ = preview_worker::recover_abandoned_previews(workspace.clone()).await;
            }
            // B01's replay preview state is read from the store's legacy
            // following check; re-derive it with MCP's non-following regular
            // file rule so a symlink/directory/special leaf is never reported
            // Playable or used for proof extraction.
            let (status, _) =
                trusted_preview_status(workspace, outcome.commit.revision_id).await?;
            outcome.commit.preview_state = status.state;
            outcome.commit.preview_error = status.error;
        }

        if !outcome.commit.replayed {
            let revision_id = outcome.commit.revision_id;
            let worker_result = preview_worker::generate_preview_cancellable(
                self.engines(),
                workspace.clone(),
                revision_id,
                cancel.clone(),
            )
            .await;
            match worker_result {
                Ok(report) => {
                    outcome.commit.preview_state = report.state;
                    outcome.commit.preview_error = report.error.clone();
                }
                Err(error) => {
                    // The revision is durable; record/read the actual preview
                    // state. A cancelled post-commit preview must not pretend
                    // the edit itself was rolled back.
                    let preview_error = PreviewError::new(
                        "preview_failed",
                        format!("预览生成未能完成：{error:#}"),
                    );
                    if !cancel.is_cancelled() {
                        let _ = workspace
                            .update(|project| {
                                project.mark_preview_failed(revision_id, preview_error.clone())
                            })
                            .await;
                    }
                    match trusted_preview_status(workspace, revision_id).await {
                        Ok((status, _)) => {
                            outcome.commit.preview_state = status.state;
                            outcome.commit.preview_error = status.error;
                        }
                        Err(_) => {
                            outcome.commit.preview_state = PreviewState::Failed;
                            outcome.commit.preview_error = Some(preview_error);
                        }
                    }
                }
            }
        }

        // Final authoritative non-following preview check before returning or
        // materializing proof images: a leaf replaced by a symlink/directory/
        // special file is reported preview_failed/preview_missing and never read.
        let (latest_status, _) =
            trusted_preview_status(workspace, outcome.commit.revision_id).await?;
        outcome.commit.preview_state = latest_status.state;
        outcome.commit.preview_error = latest_status.error;
        if outcome.commit.preview_state == PreviewState::Failed {
            return Err(preview_failed_error(&outcome, workspace, workspace_dir).await);
        }
        let snapshot = workspace.snapshot().await;
        // Materialize proof images for fresh commits and replays alike from the
        // fixed revision's existing preview file (read-only; no new render/task/
        // version). Missing previews yield explicit omission + retrieval info.
        let omission = materialize_proof_image(self.engines(), workspace, &mut outcome).await;
        edit_success_envelope(
            &outcome,
            &snapshot,
            workspace_dir,
            data_dir,
            omission.as_ref(),
        )
    }

    async fn view_frames_timeline(
        &self,
        workspace: &Workspace,
        workspace_dir: &Path,
        data_dir: &Path,
        snapshot: &Project,
        timeline_id: Uuid,
        frames: Option<Vec<i64>>,
        start_frame: Option<i64>,
        end_frame: Option<i64>,
        count: Option<usize>,
        cols: Option<usize>,
        compact: bool,
    ) -> Result<Value, ToolError> {
        let revision = snapshot
            .revision(timeline_id)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?
            .clone();
        let staged = stage_playable_preview(
            workspace,
            timeline_id,
            Some(revision.number),
            "查看时间线画面",
        )
        .await?;
        let label = format!("v{}", revision.number);
        let limit = revision.frames;
        let rate = revision.rate;
        let mut images = Vec::new();
        let (summary, result_value) = if let Some(mut frames) = frames {
            frames.sort_unstable();
            frames.dedup();
            if !(1..=8).contains(&frames.len())
                || frames.iter().any(|frame| *frame < 0 || *frame >= limit)
            {
                return Err(ToolError::new(
                    ERR_ACTION_FAILED,
                    format!("取帧需要 1–8 个有效帧号（0..{limit}）"),
                ));
            }
            let jpegs = crate::media::extract(
                self.engines(),
                &staged.path,
                staged.scratch(),
                &frames,
                rate,
            )
            .await
            .map_err(|_error| ToolError::new(ERR_ACTION_FAILED, "没有从指定版本中读到样帧"))?;
            for jpeg in jpegs {
                images.push(json!({
                    "type": "image",
                    "data": STANDARD.encode(jpeg),
                    "mimeType": "image/jpeg",
                }));
            }
            let summary = format!("查看了 {label} 的 {} 帧", frames.len());
            let result = if compact {
                Value::String(format!(
                    "{label} frames {:?} @ {:.2}fps",
                    frames,
                    rate.native_fps()
                ))
            } else {
                json!({
                    "ok": true,
                    "id": timeline_id,
                    "frame_rate": rate,
                    "frames_in_image_order": frames,
                })
            };
            (summary, result)
        } else {
            let start = start_frame.unwrap_or(0).clamp(0, limit.saturating_sub(1));
            let end = end_frame.unwrap_or(limit).clamp(start + 1, limit);
            let span = end - start;
            let count = count.unwrap_or(12).clamp(1, 25).min(span as usize);
            let cols = cols.unwrap_or(4).clamp(1, 5);
            let mut frames: Vec<i64> = if count == 1 {
                vec![start]
            } else {
                (0..count)
                    .map(|index| start + (index as i64 * (span - 1)) / (count as i64 - 1))
                    .collect()
            };
            frames.sort_unstable();
            frames.dedup();
            let tile_px = if compact { 256 } else { 320 };
            let sheet = crate::media::storyboard_sized(
                self.engines(),
                &staged.path,
                staged.scratch(),
                &frames,
                rate,
                cols,
                tile_px,
            )
            .await
            .map_err(|_error| ToolError::new(ERR_ACTION_FAILED, "无法生成故事板缩略图"))?;
            images.push(json!({
                "type": "image",
                "data": STANDARD.encode(sheet),
                "mimeType": "image/jpeg",
            }));
            let summary = format!("故事板 {label} · {} 格 · 帧 {}–{}", frames.len(), start, end);
            let result = if compact {
                Value::String(format!(
                    "{label} storyboard f{start}..{end} ({} tiles @ {:.2}fps)",
                    frames.len(),
                    rate.native_fps()
                ))
            } else {
                json!({
                    "ok": true,
                    "id": timeline_id,
                    "frame_rate": rate,
                    "start_frame": start,
                    "end_frame": end,
                    "frames": frames,
                })
            };
            (summary, result)
        };
        let project = ProjectSummary::from_project(snapshot, workspace_dir, None);
        Ok(task_envelope(
            "view_frames",
            &project,
            data_dir,
            &summary,
            result_value,
            images,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_media_cancellable(
        &self,
        provider: &Provider,
        media_path: &Path,
        cache_path: &Path,
        scratch: &Path,
        rate: crate::time::Rate,
        total_frames: i64,
        language: Option<&str>,
        force: bool,
        binding: crate::transcribe::SourceBindingInput,
        cancel: &CancellationToken,
    ) -> Result<crate::transcribe::Transcript, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::cancelled());
        }
        let config = crate::transcribe::LocalBackendConfig::from_env();
        let policy = crate::transcribe::TranscribePolicy::local_only();
        let request = crate::transcribe::TranscribeRequest {
            effective_source: media_path,
            cache_path,
            scratch,
            rate,
            total_frames,
            language,
            force,
            binding: &binding,
            policy: &policy,
            config: &config,
            cancel,
        };
        let outcome = crate::transcribe::transcribe_request(self.engines(), provider, request)
            .await
            .map_err(|error| {
                if error.code == crate::transcribe::TranscribeErrorCode::Cancelled {
                    ToolError::cancelled()
                } else {
                    ToolError::new(ERR_ACTION_FAILED, "语音转写失败")
                }
            })?;
        Ok(outcome.transcript)
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_timeline(
        &self,
        workspace: &Workspace,
        workspace_dir: &Path,
        data_dir: &Path,
        snapshot: &Project,
        timeline_id: Uuid,
        language: Option<String>,
        force: bool,
        words_for: &[usize],
        compact: bool,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let revision = snapshot
            .revision(timeline_id)
            .map_err(|_| ToolError::new(ERR_ACTION_FAILED, "语音转写失败"))?
            .clone();
        let staged = stage_playable_preview(
            workspace,
            timeline_id,
            Some(revision.number),
            "转写时间线音频",
        )
        .await?;
        if cancel.is_cancelled() {
            return Err(ToolError::cancelled());
        }
        let provider = self.provider()?;
        let cache_path = workspace.revision_transcript_path(revision.id);
        let transcript = self
            .transcribe_media_cancellable(
                provider,
                &staged.path,
                &cache_path,
                staged.scratch(),
                revision.rate,
                revision.frames,
                language.as_deref(),
                force,
                crate::transcribe::SourceBindingInput::new(
                    format!("revision:{}", revision.id),
                    BTreeMap::new(),
                ),
                cancel,
            )
            .await?;
        let label = format!("v{}", revision.number);
        let summary = format!(
            "转写 {label} · {} 段台词 ({})",
            transcript.segments.len(),
            transcript.engine
        );
        let result = if compact {
            Value::String(format_compact_transcript(
                &label,
                revision.rate,
                revision.frames,
                &transcript,
                words_for,
            ))
        } else {
            json!({
                "ok": true,
                "id": timeline_id,
                "frame_rate": revision.rate,
                "transcript": transcript,
            })
        };
        let project = ProjectSummary::from_project(snapshot, workspace_dir, None);
        Ok(task_envelope(
            "transcribe",
            &project,
            data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_source(
        &self,
        workspace: &Workspace,
        workspace_dir: &Path,
        data_dir: &Path,
        snapshot: &Project,
        asset_id: Uuid,
        language: Option<String>,
        force: bool,
        words_for: &[usize],
        compact: bool,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let asset = snapshot
            .asset(asset_id)
            .map_err(|_| {
                ToolError::new(ERR_ACTION_FAILED, "语音转写失败")
                    .with_details(json!({"reason": "source_not_found"}))
            })?
            .clone();
        if !asset.has_audio {
            return Err(ToolError::new(ERR_ACTION_FAILED, "语音转写失败")
                .with_details(json!({"reason": "source_audio_missing"})));
        }
        let rate = snapshot
            .rate
            .ok_or_else(|| ToolError::new(ERR_ACTION_FAILED, "语音转写失败"))?;
        let provider = self.provider()?;
        let cache_path = workspace.asset_transcript_path(asset_id);
        let source_path = workspace.source_path(&asset);
        let transcript = self
            .transcribe_media_cancellable(
                provider,
                &source_path,
                &cache_path,
                &workspace.dir,
                rate,
                asset.frames,
                language.as_deref(),
                force,
                crate::transcribe::SourceBindingInput::for_asset(asset_id),
                cancel,
            )
            .await?;
        let label = snapshot.asset_alias(asset_id);
        let summary = format!(
            "转写 {label} · {} 段台词 ({})",
            transcript.segments.len(),
            transcript.engine
        );
        let result = if compact {
            Value::String(format_compact_transcript(
                &label,
                rate,
                asset.frames,
                &transcript,
                words_for,
            ))
        } else {
            json!({
                "ok": true,
                "id": asset_id,
                "frame_rate": rate,
                "transcript": transcript,
            })
        };
        let project = ProjectSummary::from_project(snapshot, workspace_dir, None);
        Ok(task_envelope(
            "transcribe",
            &project,
            data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }

    async fn project_task(
        &self,
        folder: &str,
        action: ProjectTaskAction,
        job: bool,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        if job {
            return Err(ToolError::new(ERR_INTERNAL, "异步项目任务必须由 MCP 任务层调度"));
        }
        match action {
            ProjectTaskAction::Open => {
                let _guard = self.lock_store_gate(cancel).await?;
                let outcome = self.open_or_reuse_project(folder, cancel).await?;
                let result = json!({
                    "created": outcome.project.created.unwrap_or(false),
                    "version_count": outcome.project.version_count,
                    "current_revision": outcome.project.current_revision,
                });
                Ok(task_envelope(
                    "open",
                    &outcome.project,
                    &outcome.data_dir,
                    if outcome.project.created == Some(true) { "已创建并绑定项目" } else { "已打开或同步项目" },
                    result,
                    Vec::new(),
                ))
            }
            ProjectTaskAction::Import { kind, path, name, compact } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let (workspace, workspace_dir, before_snapshot, store) =
                    self.locate_bound_workspace(folder, None).await?;
                let data_dir = store.data_dir().to_path_buf();
                let resolved = resolve_import_path(&workspace_dir, &data_dir, &path)?;
                let workspace_relative = resolved
                    .strip_prefix(&workspace_dir)
                    .ok()
                    .map(|relative| relative.to_string_lossy().replace('\\', "/"));
                let mut arguments = json!({
                    "kind": kind.as_str(),
                    "path": resolved.to_string_lossy(),
                    "compact": compact,
                });
                if let Some(name) = name {
                    arguments["name"] = json!(name);
                }
                let result = self
                    .run_tool_action(
                        &workspace,
                        &workspace_dir,
                        &data_dir,
                        "import",
                        "import_media",
                        arguments,
                        true,
                        cancel,
                    )
                    .await?;
                if let Some(relative) = workspace_relative {
                    record_imported_workspace_binding(&workspace, &before_snapshot, &relative)
                        .await;
                }
                drop(store);
                Ok(result)
            }
            ProjectTaskAction::ViewFrames {
                target,
                id,
                frames,
                start_frame,
                end_frame,
                count,
                cols,
                compact,
            } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let (workspace, workspace_dir, snapshot, store) =
                    self.locate_bound_workspace(folder, None).await?;
                let retrieval_frames = frames.clone();
                let retrieval_id = id.clone();
                let retrieval_target = target;
                if let Some(timeline_id) =
                    effective_timeline_revision(&snapshot, target, id.as_deref())
                {
                    let data_dir = store.data_dir().to_path_buf();
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(ToolError::cancelled()),
                        result = self.view_frames_timeline(
                            &workspace,
                            &workspace_dir,
                            &data_dir,
                            &snapshot,
                            timeline_id,
                            frames,
                            start_frame,
                            end_frame,
                            count,
                            cols,
                            compact,
                        ) => result,
                    }?;
                    let request = view_frames_retrieval_request(
                        "timeline",
                        Some(timeline_id.to_string()),
                        retrieval_frames,
                        start_frame,
                        end_frame,
                        count,
                        cols,
                    );
                    drop(store);
                    return Ok(attach_retrieval_request(result, request));
                }
                let data_dir = store.data_dir().to_path_buf();
                let resolved_source_id = match retrieval_id.as_deref() {
                    Some(raw) => snapshot.resolve_asset_id(raw).ok().map(|id| id.to_string()),
                    None => snapshot.assets.first().map(|asset| asset.id.to_string()),
                };
                let mut object = serde_json::Map::new();
                if let Some(target) = retrieval_target {
                    object.insert("target".into(), json!(target.as_str()));
                }
                if let Some(id) = id {
                    object.insert("id".into(), json!(id));
                }
                if let Some(frames) = frames {
                    object.insert("frames".into(), json!(frames));
                }
                if let Some(start_frame) = start_frame {
                    object.insert("start_frame".into(), json!(start_frame));
                }
                if let Some(end_frame) = end_frame {
                    object.insert("end_frame".into(), json!(end_frame));
                }
                if let Some(count) = count {
                    object.insert("count".into(), json!(count));
                }
                if let Some(cols) = cols {
                    object.insert("cols".into(), json!(cols));
                }
                object.insert("compact".into(), json!(compact));
                let result = self
                    .run_tool_action(
                        &workspace,
                        &workspace_dir,
                        &data_dir,
                        "view_frames",
                        "view_frames",
                        Value::Object(object),
                        false,
                        cancel,
                    )
                    .await?;
                let request = view_frames_retrieval_request(
                    "source",
                    resolved_source_id.or(retrieval_id),
                    retrieval_frames,
                    start_frame,
                    end_frame,
                    count,
                    cols,
                );
                drop(store);
                Ok(attach_retrieval_request(result, request))
            }
            ProjectTaskAction::Transcribe {
                target,
                id,
                language,
                force,
                words_for,
                compact,
            } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let (workspace, workspace_dir, snapshot, store) =
                    self.locate_bound_workspace(folder, None).await?;
                let data_dir = store.data_dir().to_path_buf();
                let Some((timeline, resolved_id)) =
                    resolve_transcribe_target(&snapshot, target, id.as_deref())
                else {
                    return Err(ToolError::new(ERR_ACTION_FAILED, "语音转写失败")
                        .with_details(json!({"reason": "no_transcribable_source_or_timeline"})));
                };
                let result = if timeline {
                    self.transcribe_timeline(
                        &workspace,
                        &workspace_dir,
                        &data_dir,
                        &snapshot,
                        resolved_id,
                        language,
                        force,
                        &words_for,
                        compact,
                        cancel,
                    )
                    .await?
                } else {
                    self.transcribe_source(
                        &workspace,
                        &workspace_dir,
                        &data_dir,
                        &snapshot,
                        resolved_id,
                        language,
                        force,
                        &words_for,
                        compact,
                        cancel,
                    )
                    .await?
                };
                drop(store);
                Ok(result)
            }
            ProjectTaskAction::Edit { input } => {
                // An already-committed request_id retried after a cancel request
                // must still return its durable commit credential, so only a
                // request with a business request_id may pass the gate after
                // cancellation; apply_edit_task resolves the ledger/replay or
                // returns cancelled for an uncommitted request.
                let has_request_id = input
                    .get("request_id")
                    .and_then(Value::as_str)
                    .is_some();
                let _guard = if cancel.is_cancelled() {
                    if !has_request_id {
                        return Err(ToolError::cancelled());
                    }
                    self.store_gate.lock().await
                } else {
                    self.lock_store_gate(cancel).await?
                };
                let (workspace, workspace_dir, _snapshot, store) =
                    self.locate_bound_workspace(folder, None).await?;
                let data_dir = store.data_dir().to_path_buf();
                let is_speech_schema = input.get("schema").and_then(Value::as_str)
                    == Some(crate::speech::SPEECH_EDIT_SCHEMA_V1);
                let result = if is_speech_schema {
                    self.apply_speech_edit_task(&workspace, &workspace_dir, &data_dir, input, cancel)
                        .await?
                } else {
                    self.apply_edit_task(&workspace, &workspace_dir, &data_dir, input, cancel)
                        .await?
                };
                drop(store);
                Ok(result)
            }
            ProjectTaskAction::SpeechIndexBuild { input } => {
                self.handle_speech_index_build(folder, &input, cancel).await
            }
            ProjectTaskAction::SpeechIndex { input } => {
                self.handle_speech_index(folder, &input, cancel).await
            }
            ProjectTaskAction::SpeechAnalyze { input } => {
                self.handle_speech_analyze(folder, &input, cancel).await
            }
            ProjectTaskAction::SpeechCandidates { input } => {
                self.handle_speech_candidates(folder, &input, cancel).await
            }
            ProjectTaskAction::ApplyPauseCandidate { input } => {
                self.handle_apply_pause_candidate(folder, &input, cancel).await
            }
            ProjectTaskAction::SpeechReview { input } => {
                self.handle_speech_review(folder, &input, cancel).await
            }
            ProjectTaskAction::SpeechAudition { input } => {
                self.handle_speech_audition(folder, &input, cancel).await
            }
            ProjectTaskAction::SpeechPreviewRetry { input } => {
                self.handle_speech_preview_retry(folder, &input, cancel).await
            }
            ProjectTaskAction::Preview { version, project_id, retry } => {
                let _guard = self.lock_store_gate(cancel).await?;
                let (workspace, workspace_dir, snapshot, store) =
                    self.locate_bound_workspace(folder, project_id).await?;
                let data_dir = store.data_dir().to_path_buf();
                let revision_id = snapshot
                    .resolve_revision_id(&version)
                    .map_err(|_| ToolError::new(ERR_REVISION_NOT_FOUND, "无法定位指定版本"))?;
                let preview_path = workspace.revision_dir(revision_id).join("preview.mp4");
                if retry {
                    // Explicit preview recovery mode, always through B02 worker
                    // entry points on this fixed committed revision UUID:
                    // - Untrusted/non-regular paths (symlink/dir/special/outside)
                    //   are rejected without calling the worker or writing state.
                    // - Playable + trusted regular file: read-only Observed no-op.
                    // - Failed (including missing preview file / failed task /
                    //   no task): worker retry creates a new generation.
                    // - Saved (post-commit/pre-preview crash and legacy records),
                    //   Pending or Generating: worker generate submits, recovers
                    //   ownerless active tasks under positive lease evidence, or
                    //   returns Active for a live owner without stealing work.
                    let initial_snapshot = workspace.snapshot().await;
                    let initial_revision_number = initial_snapshot
                        .revision(revision_id)
                        .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?
                        .number;
                    let initial_file_state = preview_file_state(&workspace, revision_id);
                    let preview_exists = matches!(initial_file_state, PreviewFileState::Regular { .. });
                    let initial_status = initial_snapshot
                        .preview_status(revision_id, preview_exists)
                        .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
                    if matches!(initial_file_state, PreviewFileState::Untrusted { .. }) {
                        let error = preview_retry_worker_error(
                            "untrusted preview path".into(),
                            false,
                            revision_id,
                            Some(initial_revision_number),
                            &preview_path,
                            initial_status.state,
                            Some(&initial_status),
                            &initial_file_state,
                        );
                        return Err(error);
                    }
                    let worker_result = match initial_status.state {
                        PreviewState::Playable if preview_exists => {
                            preview_worker::inspect_preview(&workspace, revision_id).await
                        }
                        PreviewState::Failed => {
                            preview_worker::retry_preview_cancellable(
                                self.engines(),
                                workspace.clone(),
                                revision_id,
                                cancel.clone(),
                            )
                            .await
                        }
                        _ => {
                            preview_worker::generate_preview_cancellable(
                                self.engines(),
                                workspace.clone(),
                                revision_id,
                                cancel.clone(),
                            )
                            .await
                        }
                    };
                    let cancelled = cancel.is_cancelled();
                    let report = match worker_result {
                        Ok(report) => report,
                        Err(error) => {
                            // Another process/state transition may have completed
                            // the preview after our initial Failed read (for
                            // example Failed -> Playable before the worker runs).
                            // Re-read the authoritative trusted state; if it is
                            // now playable/active report that no-change/active
                            // state instead of a misleading preview_failed.
                            let (latest_status, latest_file) =
                                trusted_preview_status(&workspace, revision_id).await?;
                            let latest_playable = latest_status.state == PreviewState::Playable
                                && matches!(latest_file, PreviewFileState::Regular { .. });
                            let latest_active = matches!(
                                latest_status.state,
                                PreviewState::Pending | PreviewState::Generating
                            );
                            if latest_playable || latest_active {
                                match preview_worker::inspect_preview(&workspace, revision_id).await {
                                    Ok(mut report)
                                        if report.state == PreviewState::Playable
                                            || matches!(
                                                report.state,
                                                PreviewState::Pending | PreviewState::Generating
                                            ) =>
                                    {
                                        if matches!(
                                            report.state,
                                            PreviewState::Pending | PreviewState::Generating
                                        ) {
                                            report.outcome = preview_worker::PreviewRunOutcome::Active;
                                        }
                                        report
                                    }
                                    _ => {
                                        return Err(preview_retry_worker_error(
                                            format!("{error:#}"),
                                            cancelled,
                                            revision_id,
                                            Some(initial_revision_number),
                                            &preview_path,
                                            initial_status.state,
                                            Some(&latest_status),
                                            &latest_file,
                                        ));
                                    }
                                }
                            } else {
                                return Err(preview_retry_worker_error(
                                    format!("{error:#}"),
                                    cancelled,
                                    revision_id,
                                    Some(initial_revision_number),
                                    &preview_path,
                                    initial_status.state,
                                    Some(&latest_status),
                                    &latest_file,
                                ));
                            }
                        }
                    };
                    let snapshot = workspace.snapshot().await;
                    let revision = snapshot
                        .revision(revision_id)
                        .cloned()
                        .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
                    let (status, file_state) =
                        trusted_preview_status(&workspace, revision_id).await?;
                    if matches!(file_state, PreviewFileState::Untrusted { .. }) {
                        return Err(preview_retry_worker_error(
                            "untrusted preview path".into(),
                            false,
                            revision_id,
                            Some(revision.number),
                            &preview_path,
                            initial_status.state,
                            Some(&status),
                            &file_state,
                        ));
                    }
                    let mut safe_report = report.clone();
                    safe_report.error = report
                        .error
                        .clone()
                        .map(|error| sanitize_preview_error(error, revision_id, &preview_path));
                    let report_value = sanitize_preview_json(
                        serde_json::to_value(&safe_report).unwrap_or(Value::Null),
                        revision_id,
                        &preview_path,
                    );
                    if report.state == PreviewState::Failed {
                        let cancelled = cancel.is_cancelled();
                        let code = if cancelled { ERR_CANCELLED } else { ERR_PREVIEW_FAILED };
                        let safe_report_error = report
                            .error
                            .clone()
                            .map(|error| sanitize_preview_error(error, revision_id, &preview_path));
                        let mut safe_report = report.clone();
                        safe_report.error = safe_report_error.clone();
                        let safe_report_value = sanitize_preview_json(
                            serde_json::to_value(&safe_report).unwrap_or(Value::Null),
                            revision_id,
                            &preview_path,
                        );
                        return Err(ToolError::new(
                            code,
                            format!(
                                "版本 {} 预览恢复失败：{}",
                                revision_id,
                                safe_report_error
                                    .as_ref()
                                    .map(|error| error.message.as_str())
                                    .unwrap_or("预览不可用")
                            ),
                        )
                        .with_retryable(!cancelled)
                        .with_details(json!({
                            "committed": true,
                            "version": { "id": revision.id, "number": revision.number },
                            "preview_state": "failed",
                            "preview_error": safe_report_error,
                            "task_id": report.task_id,
                            "generation": report.generation,
                            "outcome": report.outcome,
                            "state_before": initial_status.state,
                            "preview_retry": true,
                        }))
                        .with_extra_field("preview_report", safe_report_value));
                    }
                    let changed = matches!(
                        report.outcome,
                        preview_worker::PreviewRunOutcome::Generated
                            | preview_worker::PreviewRunOutcome::Retried
                    );
                    let mut safe_status = status.clone();
                    safe_status.error = status
                        .error
                        .clone()
                        .map(|error| sanitize_preview_error(error, revision_id, &preview_path));
                    let mut result = json!({
                        "version": { "id": revision.id, "number": revision.number },
                        "frames": revision.frames,
                        "rate": revision.rate,
                        "preview_status": safe_status,
                        "preview_report": report_value,
                        "preview_changed": changed,
                        "state_before": initial_status.state,
                    });
                    if report.is_playable()
                        && let PreviewFileState::Regular { path, size, .. } = &file_state
                    {
                        result["video_path"] = json!(path);
                        result["size_bytes"] = json!(size);
                    }
                    let summary = match report.outcome {
                        preview_worker::PreviewRunOutcome::Observed
                        | preview_worker::PreviewRunOutcome::Cached => "预览已可播放，无需重试",
                        preview_worker::PreviewRunOutcome::Active => "已有预览任务进行中",
                        preview_worker::PreviewRunOutcome::Generated
                        | preview_worker::PreviewRunOutcome::Retried => "预览已重新生成",
                        _ => "预览状态已更新",
                    };
                    let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
                    return Ok(task_envelope(
                        "preview",
                        &project,
                        &data_dir,
                        summary,
                        result,
                        Vec::new(),
                    ));
                }
                // Normal preview query is strictly read-only and uses the same
                // non-following regular-file trust check as B02: it never reads
                // symlink targets, recovers tasks, starts workers or rewrites
                // project.json. Explicit input.retry=true is the recovery entry.
                let revision = snapshot
                    .revision(revision_id)
                    .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
                let (status, file_state) = trusted_preview_status(&workspace, revision_id).await?;
                let playable_regular = status.state == PreviewState::Playable
                    && matches!(file_state, PreviewFileState::Regular { .. });
                if !playable_regular {
                    return Err(preview_unavailable_tool_error(
                        revision_id,
                        Some(revision.number),
                        &preview_path,
                        &status,
                        &file_state,
                        "预览查询",
                    ));
                }
                let PreviewFileState::Regular { path, size, .. } = file_state else {
                    return Err(preview_unavailable_tool_error(
                        revision_id,
                        Some(revision.number),
                        &preview_path,
                        &status,
                        &file_state,
                        "预览查询",
                    ));
                };
                let result = json!({
                    "version": { "id": revision.id, "number": revision.number },
                    "video_path": path,
                    "size_bytes": size,
                    "frames": revision.frames,
                    "rate": revision.rate,
                    "preview_status": status,
                });
                let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
                Ok(task_envelope(
                    "preview",
                    &project,
                    &data_dir,
                    "预览已就绪",
                    result,
                    Vec::new(),
                ))
            }
            ProjectTaskAction::Export {
                format,
                version,
                project_id,
                path,
                overwrite,
                operation_id,
            } => {
                if matches!(format, TaskExportFormat::Package) {
                    return self
                        .handle_package_export(
                            folder,
                            project_id,
                            &version,
                            path,
                            overwrite,
                            operation_id,
                            cancel,
                        )
                        .await;
                }
                let _guard = self.lock_store_gate(cancel).await?;
                let (workspace, workspace_dir, snapshot, store) =
                    self.locate_bound_workspace(folder, project_id).await?;
                let data_dir = store.data_dir().to_path_buf();
                ensure_not_cancelled(cancel)?;
                let revision_id = snapshot
                    .resolve_revision_id(&version)
                    .map_err(|_| ToolError::new(ERR_REVISION_NOT_FOUND, "无法定位指定版本"))?;
                let revision = snapshot
                    .revision(revision_id)
                    .map_err(|_| ToolError::new(ERR_INTERNAL, "无法读取剪辑版本"))?;
                let default_relative = format!(
                    "cutline-exports/cutline-v{}.{}",
                    revision.number,
                    format.as_str()
                );
                // Phase 1 (no side effects): validate path components, existing
                // parents, target protection/conflict policy and overwrite
                // eligibility before rendering, preview staging or mkdir.
                let plan = paths::ExportPlan::prepare(
                    &workspace,
                    &snapshot,
                    &workspace_dir,
                    &data_dir,
                    path.as_deref(),
                    &default_relative,
                    format.as_str(),
                    overwrite,
                )?;
                enum PreparedExport {
                    Bytes(Vec<u8>, &'static str),
                    Mp4Copy,
                }
                // Phase 2 (read-only rendering / trusted preview staging):
                // pure SRT/FCPXML never touch the preview worker or stage
                // preview bytes. MP4 copies only the fixed revision's
                // Playable, trusted regular preview file (no re-encode, no
                // new revision) and only after path/target validation passed.
                let mut staged_mp4 = None;
                let prepared = match format {
                    TaskExportFormat::Srt => {
                        let content = render::export_srt(revision);
                        PreparedExport::Bytes(content.into_bytes(), "SRT 字幕文件已写入工作区")
                    }
                    TaskExportFormat::Fcpxml => {
                        let content = render::export_fcpxml(&workspace, &snapshot, revision);
                        PreparedExport::Bytes(
                            content.into_bytes(),
                            "FCPXML 1.10 文件已写入工作区；尚未在 Final Cut Pro 中真机导入验证",
                        )
                    }
                    TaskExportFormat::Mp4 => {
                        let staged = stage_playable_preview(
                            &workspace,
                            revision_id,
                            Some(revision.number),
                            "导出 MP4 成片",
                        )
                        .await?;
                        staged_mp4 = Some(staged);
                        PreparedExport::Mp4Copy
                    }
                    TaskExportFormat::Package => {
                        return Err(ToolError::new(ERR_INTERNAL, "成包导出路径未分流"));
                    }
                };
                // Cancellation boundary before any ledger record preparation,
                // directory creation or publication. Once the synchronous
                // atomic publish below starts there is no await/cancel check
                // until the actual artifact is confirmed; B05 must preserve
                // this pre-publish vs published boundary and never report
                // cancelled after a published file.
                ensure_not_cancelled(cancel)?;
                let mp4_source = if matches!(format, TaskExportFormat::Mp4) {
                    json!({
                        "kind": "preview_copy",
                        "revision_id": revision_id,
                        "revision_number": revision.number,
                        "preview_state": "playable",
                        "reencoded": false,
                        "new_version": false,
                        "revision_count_unchanged": snapshot.revisions.len(),
                    })
                } else {
                    Value::Null
                };
                let ledger_source = if matches!(format, TaskExportFormat::Mp4) {
                    mp4_source.clone()
                } else {
                    json!({
                        "kind": "revision_export",
                        "format": format.as_str(),
                        "revision_id": revision_id,
                        "revision_number": revision.number,
                    })
                };
                let (expected_bytes, expected_sha256) = match &prepared {
                    PreparedExport::Bytes(bytes, _) => (
                        bytes.len() as u64,
                        crate::session::publish::sha256_hex(bytes),
                    ),
                    PreparedExport::Mp4Copy => {
                        let staged = staged_mp4
                            .as_ref()
                            .ok_or_else(|| ToolError::new(ERR_INTERNAL, "缺少暂存预览文件"))?;
                        (staged.size, paths::sha256_file(&staged.path)?)
                    }
                };
                // Prepare the independent export-ledger record (stored under
                // the project data directory, never project.json/workspace)
                // before publishing. Any ledger read/temp-write failure aborts
                // before touching the target; the temp file is dropped/cleaned
                // if publishing fails, and only a successful publish commits
                // the record atomically.
                let pending_ledger = plan.prepare_ledger_record(
                    format.as_str(),
                    ledger_source,
                    expected_bytes,
                    expected_sha256.clone(),
                )?;
                let attempt_operation = operation_id
                    .as_deref()
                    .filter(|value| valid_export_operation_id(value));
                let mut attempt_marker = match attempt_operation {
                    Some(operation_id) => Some(ExportAttemptMarker::prepare(
                        &workspace.dir,
                        json!({
                            "version": EXPORT_ATTEMPT_VERSION,
                            "operation_id": operation_id,
                            "project_id": snapshot.id,
                            "relative_path": &plan.relative_path,
                            "format": format.as_str(),
                            "revision_id": revision_id,
                            "revision_number": revision.number,
                            "overwrite": overwrite,
                            "bytes": expected_bytes,
                            "sha256": expected_sha256,
                            "state": "preparing",
                        }),
                    )?),
                    None => None,
                };
                // Phase 3 (writes): create only missing parent components under
                // the re-verified workspace root, then stage in the same parent
                // and atomically publish. Any failure drops the CreatedDirs
                // guard, removing only directories created by this call.
                let created_dirs = plan.create_missing_dirs()?;
                let (published, note, result_source) = match prepared {
                    PreparedExport::Bytes(bytes, note) => {
                        let published = plan.publish_bytes(&bytes)?;
                        if let Some(marker) = attempt_marker.as_mut() {
                            marker.preserve_evidence();
                        }
                        if published.bytes != expected_bytes
                            || !published.sha256.eq_ignore_ascii_case(&expected_sha256)
                        {
                            return Err(ToolError::new(
                                ERR_ACTION_FAILED,
                                "导出文件完整性校验失败",
                            ));
                        }
                        (published, note, Value::Null)
                    }
                    PreparedExport::Mp4Copy => {
                        let staged = staged_mp4
                            .as_ref()
                            .ok_or_else(|| ToolError::new(ERR_INTERNAL, "缺少暂存预览文件"))?;
                        let published = plan.publish_file(
                            &staged.path,
                            staged.size,
                            &expected_sha256,
                        )?;
                        if let Some(marker) = attempt_marker.as_mut() {
                            marker.preserve_evidence();
                        }
                        (
                            published,
                            "MP4 成片已从固定版本可播放预览复制到工作区（未重新编码、未新增版本）",
                            mp4_source.clone(),
                        )
                    }
                };
                let bytes_written = published.bytes;
                plan.verify_final_location(bytes_written)?;
                created_dirs.commit();
                pending_ledger.commit()?;
                if let Some(marker) = attempt_marker.as_mut() {
                    // The artifact and export ledger are durable. Preserve the
                    // preparing marker on any finalization failure and surface
                    // a structured recoverable outcome instead of deleting the
                    // evidence or pretending the export never happened.
                    if marker.mark_published().is_err() {
                        return Err(export_marker_finalize_error(
                            format,
                            &plan.relative_path,
                            revision_id,
                            revision.number,
                            bytes_written,
                            operation_id.as_deref(),
                        ));
                    }
                }
                let mut result = json!({
                    "format": format.as_str(),
                    "version": { "id": revision.id, "number": revision.number },
                    "path": plan.target,
                    "relative_path": plan.relative_path,
                    "bytes": bytes_written,
                    "note": note,
                });
                if !result_source.is_null() {
                    result["source"] = result_source;
                }
                let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
                Ok(task_envelope(
                    "export",
                    &project,
                    &data_dir,
                    "导出完成",
                    result,
                    Vec::new(),
                ))
            }
            ProjectTaskAction::JobStatus { .. } | ProjectTaskAction::JobCancel { .. } => {
                Err(ToolError::new(ERR_INTERNAL, "任务查询由 MCP 任务层处理"))
            }
        }
    }

    async fn route_owner_call(
        &self,
        call: ToolCall,
        cancel: CancellationToken,
    ) -> Option<Result<Value, ToolError>> {
        let data_dir = self.data_dir.clone();
        let cancel_for_block = cancel.clone();
        let call_for_block = call.clone();
        let joined = tokio::task::spawn_blocking(
            move || -> Result<RouteAttempt<Result<Value, ToolError>>, ToolError> {
                let Some(DiscoveredOwner { mut client, ping }) =
                    discover_owner_for_route(&data_dir, &cancel_for_block)
                        .map_err(map_owner_route_error)?
                else {
                    return Ok(RouteAttempt::NotRouted);
                };
                if cancel_for_block.is_cancelled() {
                    return Ok(RouteAttempt::Done(Err(ToolError::cancelled())));
                }
                let request_id = Uuid::new_v4().to_string();
                // Bind export crash/lost-response recovery to this exact owner
                // attempt. Public callers never supply operation_id.
                let call_for_block = attach_owner_export_operation_id(call_for_block, &request_id);
                if let Err(error) = client.set_timeout(OWNER_ROUTE_OPERATION_TIMEOUT) {
                    return Ok(RouteAttempt::Done(Err(map_owner_route_error(error))));
                }
                let monitor = spawn_owner_cancel_monitor(
                    data_dir.clone(),
                    request_id.clone(),
                    cancel_for_block.clone(),
                );
                if let Err(error) = client.begin_request(&request_id) {
                    monitor.finish();
                    if cancel_for_block.is_cancelled() {
                        let _ = error;
                        return Ok(RouteAttempt::Done(Err(ToolError::cancelled())));
                    }
                    if let OwnerError::Remote(rpc) = &error
                        && rpc.code == "unknown_method"
                    {
                        return Ok(RouteAttempt::Done(Err(ToolError::new(
                            locate::ERR_PROTOCOL_ERROR,
                            "本机服务不支持请求取消登记协议",
                        ))));
                    }
                    return Ok(RouteAttempt::Done(Err(map_owner_route_error(error))));
                }
                if cancel_for_block.is_cancelled() {
                    // No tool.call has been sent; confirm/drop the begin entry
                    // and return cancelled truthfully without backend work.
                    let cleanup = OwnerClient::connect_with_timeout(
                        &data_dir,
                        Duration::from_millis(500),
                    )
                    .and_then(|mut cleanup| {
                        cleanup.set_timeout(Duration::from_millis(1000))?;
                        cleanup.cancel_request(&request_id)
                    });
                    monitor.finish();
                    let _ = cleanup;
                    return Ok(RouteAttempt::Done(Err(ToolError::cancelled())));
                }
                let result = client.tool_call_with_queue_wait(
                    &request_id,
                    &call_for_block,
                    Some(OWNER_ROUTE_QUEUE_WAIT_MS),
                );
                monitor.finish();
                let cancel_requested = cancel_for_block.is_cancelled();
                let recoverable_transaction = is_recoverable_owner_transaction(&call_for_block);
                let outcome = match result {
                    Ok(OwnerToolResult::Value(value)) => RouteAttempt::Done(Ok(value)),
                    Ok(OwnerToolResult::Error(error)) => {
                        if cancel_requested && error.code != ERR_CANCELLED {
                            RouteAttempt::Done(Err(error.with_authoritative()))
                        } else {
                            RouteAttempt::Done(Err(error))
                        }
                    }
                    Err(error) => {
                        if owner_error_explicit_cancel(&error) {
                            RouteAttempt::Done(Err(ToolError::cancelled()))
                        } else if owner_error_uncertain_after_cancel(&error)
                            && (cancel_requested || recoverable_transaction)
                        {
                            RouteAttempt::Uncertain(UncertainOwnerCall {
                                call: call_for_block.clone(),
                                owner_instance_id: ping.instance_id.clone(),
                                cancel_requested,
                            })
                        } else {
                            let mapped = map_owner_route_error(error);
                            RouteAttempt::Done(Err(if cancel_requested {
                                mapped.with_authoritative()
                            } else {
                                mapped
                            }))
                        }
                    }
                };
                Ok(outcome)
            },
        )
        .await;
        let attempt = match joined {
            Ok(Ok(attempt)) => attempt,
            Ok(Err(error)) => return Some(Err(error)),
            Err(_) => return Some(Err(ToolError::new(ERR_INTERNAL, "本机服务请求线程异常"))),
        };
        match attempt {
            RouteAttempt::NotRouted => None,
            RouteAttempt::Done(result) => Some(result),
            RouteAttempt::Uncertain(uncertain) => {
                Some(self.recover_uncertain_owner_call(uncertain, cancel).await)
            }
        }
    }

    async fn route_owner_prepare(
        &self,
        call: ToolCall,
        cancel: CancellationToken,
    ) -> Option<Result<ToolCall, ToolError>> {
        let data_dir = self.data_dir.clone();
        let cancel_for_block = cancel.clone();
        let call_for_block = call.clone();
        let joined = tokio::task::spawn_blocking(
            move || -> Result<RouteAttempt<Result<ToolCall, ToolError>>, ToolError> {
                let Some(DiscoveredOwner { mut client, ping: _ }) =
                    discover_owner_for_route(&data_dir, &cancel_for_block)
                        .map_err(map_owner_route_error)?
                else {
                    return Ok(RouteAttempt::NotRouted);
                };
                if cancel_for_block.is_cancelled() {
                    return Ok(RouteAttempt::Done(Err(ToolError::cancelled())));
                }
                let request_id = Uuid::new_v4().to_string();
                if let Err(error) = client.set_timeout(OWNER_ROUTE_OPERATION_TIMEOUT) {
                    return Ok(RouteAttempt::Done(Err(map_owner_route_error(error))));
                }
                let monitor = spawn_owner_cancel_monitor(
                    data_dir.clone(),
                    request_id.clone(),
                    cancel_for_block.clone(),
                );
                if let Err(error) = client.begin_request(&request_id) {
                    monitor.finish();
                    if cancel_for_block.is_cancelled() {
                        return Ok(RouteAttempt::Done(Err(ToolError::cancelled())));
                    }
                    if let OwnerError::Remote(rpc) = &error
                        && rpc.code == "unknown_method"
                    {
                        return Ok(RouteAttempt::Done(Err(ToolError::new(
                            locate::ERR_PROTOCOL_ERROR,
                            "本机服务不支持请求取消登记协议",
                        ))));
                    }
                    return Ok(RouteAttempt::Done(Err(map_owner_route_error(error))));
                }
                if cancel_for_block.is_cancelled() {
                    let cleanup = OwnerClient::connect_with_timeout(
                        &data_dir,
                        Duration::from_millis(500),
                    )
                    .and_then(|mut cleanup| {
                        cleanup.set_timeout(Duration::from_millis(1000))?;
                        cleanup.cancel_request(&request_id)
                    });
                    monitor.finish();
                    let _ = cleanup;
                    return Ok(RouteAttempt::Done(Err(ToolError::cancelled())));
                }
                let result = client.tool_prepare_with_queue_wait(
                    &request_id,
                    &call_for_block,
                    Some(OWNER_ROUTE_QUEUE_WAIT_MS),
                );
                monitor.finish();
                let outcome = match result {
                    Ok(OwnerPrepareResult::Prepared(prepared)) => Ok(prepared),
                    Ok(OwnerPrepareResult::Error(error)) => Err(error),
                    Err(error) => Err(if owner_error_explicit_cancel(&error) {
                        ToolError::cancelled()
                    } else {
                        map_owner_route_error(error)
                    }),
                };
                Ok(RouteAttempt::Done(outcome))
            },
        )
        .await;
        let attempt = match joined {
            Ok(Ok(attempt)) => attempt,
            Ok(Err(error)) => return Some(Err(error)),
            Err(_) => return Some(Err(ToolError::new(ERR_INTERNAL, "本机服务请求线程异常"))),
        };
        match attempt {
            RouteAttempt::NotRouted => None,
            RouteAttempt::Done(result) => Some(result),
            RouteAttempt::Uncertain(_) => {
                Some(Err(ToolError::new(ERR_INTERNAL, "本机服务请求状态异常")))
            }
        }
    }

    async fn recover_uncertain_owner_call(
        &self,
        uncertain: UncertainOwnerCall,
        cancel: CancellationToken,
    ) -> Result<Value, ToolError> {
        let call = uncertain.call;
        let deadline = Instant::now() + OWNER_UNCERTAIN_CONFIRM_TIMEOUT;
        let mut poll_interval = Duration::from_millis(25);
        loop {
            if let ToolCall::ProjectTask {
                folder,
                action: ProjectTaskAction::Edit { input } | ProjectTaskAction::ApplyPauseCandidate { input },
                ..
            } = &call
                && let Some(request_id) = input.get("request_id").and_then(Value::as_str)
            {
                let project_id = input
                    .get("project_id")
                    .and_then(Value::as_str)
                    .and_then(|raw| Uuid::parse_str(raw).ok());
                match self
                    .local_edit_commit_state(folder, project_id, request_id)
                    .await
                {
                    Err(error) => return Err(error.with_authoritative()),
                    Ok(EditCommitState::Committed(credential)) => {
                        return self
                            .replay_committed_call(call.clone(), Some(credential))
                            .await;
                    }
                    Ok(EditCommitState::NotCommitted) => {
                        return Err(uncommitted_owner_outcome(
                            uncertain.cancel_requested || cancel.is_cancelled(),
                            &call,
                        ));
                    }
                    Ok(EditCommitState::Locked) => {
                        match self
                            .query_owner_edit_state(
                                folder,
                                project_id,
                                request_id,
                                &uncertain.owner_instance_id,
                            )
                            .await
                        {
                            Ok(OwnerEditState::Committed(credential)) => {
                                return self
                                    .replay_committed_call(call.clone(), Some(credential))
                                    .await;
                            }
                            Ok(OwnerEditState::RestartedNotCommitted) => {
                                return Err(uncommitted_owner_outcome(
                                    uncertain.cancel_requested || cancel.is_cancelled(),
                                    &call,
                                ));
                            }
                            Ok(OwnerEditState::SameOwnerUnknown) => {}
                            Err(error)
                                if owner_error_uncertain_after_cancel(&error)
                                    || owner_error_lookup_unavailable(&error) => {}
                            Err(error) => {
                                return Err(map_owner_route_error(error).with_authoritative());
                            }
                        }
                    }
                }
            } else if let ToolCall::ProjectTask {
                folder,
                action:
                    ProjectTaskAction::Export {
                        format,
                        project_id,
                        path,
                        overwrite,
                        operation_id,
                        ..
                    },
                ..
            } = &call
            {
                match self
                    .local_export_state(
                        folder,
                        *format,
                        *project_id,
                        path.as_deref(),
                        *overwrite,
                        operation_id.as_deref(),
                    )
                    .await
                {
                    Err(error) => return Err(error.with_authoritative()),
                    Ok(ExportRecovery::Published(value)) => return Ok(value),
                    Ok(ExportRecovery::NotPublished) => {
                        return Err(uncommitted_owner_outcome(
                            uncertain.cancel_requested || cancel.is_cancelled(),
                            &call,
                        ));
                    }
                    Ok(ExportRecovery::Locked | ExportRecovery::Ambiguous) => {}
                }
            } else {
                match self.local_store_available().await {
                    Err(error) => return Err(error.with_authoritative()),
                    Ok(true) => {
                        return Err(owner_unconfirmed_error(
                            call_request_id(&call),
                            call_operation_id(&call),
                        ));
                    }
                    Ok(false) => {}
                }
            }
            if Instant::now() >= deadline {
                return Err(owner_unconfirmed_error(
                    call_request_id(&call),
                    call_operation_id(&call),
                ));
            }
            tokio::time::sleep(poll_interval).await;
            poll_interval = (poll_interval * 2).min(Duration::from_millis(200));
        }
    }

    async fn local_store_available(&self) -> Result<bool, ToolError> {
        let data_dir = self.data_dir.clone();
        tokio::task::spawn_blocking(move || match Store::open_quiet(&data_dir) {
            Ok(store) => {
                drop(store);
                Ok(true)
            }
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.to_string().contains(STORE_LOCKED_CONTEXT)) =>
            {
                Ok(false)
            }
            Err(_) => Err(ToolError::new(
                locate::ERR_STORE_OPEN,
                "无法打开 Cutline 数据目录",
            )),
        })
        .await
        .map_err(|_| ToolError::new(ERR_INTERNAL, "本机恢复检查线程异常"))?
    }

    async fn local_edit_commit_state(
        &self,
        folder: &str,
        project_id: Option<Uuid>,
        request_id: &str,
    ) -> Result<EditCommitState, ToolError> {
        let data_dir = self.data_dir.clone();
        let folder = folder.to_string();
        let request_id = request_id.to_string();
        tokio::task::spawn_blocking(move || {
            let store = match Store::open_quiet(&data_dir) {
                Ok(store) => store,
                Err(error)
                    if error
                        .chain()
                        .any(|cause| cause.to_string().contains(STORE_LOCKED_CONTEXT)) =>
                {
                    return Ok(EditCommitState::Locked);
                }
                Err(_) => {
                    return Err(ToolError::new(
                        locate::ERR_STORE_OPEN,
                        "无法打开 Cutline 数据目录",
                    ));
                }
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| ToolError::new(ERR_INTERNAL, "无法创建本机恢复检查运行时"))?;
            runtime.block_on(async move {
                let workspace_dir = locate::authorize_workspace_dir(&folder, store.data_dir())
                    .map_err(ToolError::from)?;
                let Some(workspace) = store.find_by_workspace_dir(&workspace_dir).await else {
                    return Ok(EditCommitState::NotCommitted);
                };
                let snapshot = workspace.snapshot().await;
                if let Some(expected) = project_id
                    && expected != snapshot.id
                {
                    return Err(ToolError::new(
                        locate::ERR_PROJECT_MISMATCH,
                        "项目与定位到的工作区不匹配",
                    ));
                }
                let credential = match edit_application::lookup_edit_commit(&workspace, &request_id).await {
                    Ok(Some(credential)) => credential,
                    Ok(None) => return Ok(EditCommitState::NotCommitted),
                    Err(error) => return Err(map_edit_error(error)),
                };
                let _ = preview_worker::recover_abandoned_previews(workspace.clone()).await;
                let credential = match edit_application::lookup_edit_commit(&workspace, &request_id).await {
                    Ok(Some(updated)) => updated,
                    Ok(None) => credential,
                    Err(error) => return Err(map_edit_error(error)),
                };
                Ok(EditCommitState::Committed(credential))
            })
        })
        .await
        .map_err(|_| ToolError::new(ERR_INTERNAL, "本机恢复检查线程异常"))?
    }

    async fn query_owner_edit_state(
        &self,
        folder: &str,
        project_id: Option<Uuid>,
        request_id: &str,
        original_instance_id: &str,
    ) -> Result<OwnerEditState, OwnerError> {
        let data_dir = self.data_dir.clone();
        let folder = folder.to_string();
        let request_id = request_id.to_string();
        let original_instance_id = original_instance_id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut client = OwnerClient::connect_with_timeout(
                &data_dir,
                Duration::from_millis(250),
            )?;
            client.set_timeout(Duration::from_millis(800))?;
            let ping = client.ping()?;
            client.set_timeout(Duration::from_secs(2))?;
            let credential = client.lookup_edit_commit(&folder, project_id, &request_id)?;
            Ok(if let Some(credential) = credential {
                OwnerEditState::Committed(credential)
            } else if ping.instance_id != original_instance_id {
                OwnerEditState::RestartedNotCommitted
            } else {
                OwnerEditState::SameOwnerUnknown
            })
        })
        .await
        .map_err(|_| OwnerError::Protocol {
            code: "internal",
            message: "本机恢复检查线程异常".into(),
        })?
    }

    async fn local_export_state(
        &self,
        folder: &str,
        format: TaskExportFormat,
        project_id: Option<Uuid>,
        raw_path: Option<&str>,
        overwrite: bool,
        operation_id: Option<&str>,
    ) -> Result<ExportRecovery, ToolError> {
        let data_dir = self.data_dir.clone();
        let folder = folder.to_string();
        let raw_path = raw_path.map(str::to_owned);
        let operation_id = operation_id.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let store = match Store::open_quiet(&data_dir) {
                Ok(store) => store,
                Err(error)
                    if error
                        .chain()
                        .any(|cause| cause.to_string().contains(STORE_LOCKED_CONTEXT)) =>
                {
                    return match operation_id.as_deref() {
                        Some(operation_id) => scan_export_attempt_locked(
                            &data_dir,
                            &folder,
                            format,
                            project_id,
                            raw_path.as_deref(),
                            overwrite,
                            operation_id,
                        ),
                        None => Ok(ExportRecovery::Locked),
                    };
                }
                Err(_) => {
                    return Err(ToolError::new(
                        locate::ERR_STORE_OPEN,
                        "无法打开 Cutline 数据目录",
                    ));
                }
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| ToolError::new(ERR_INTERNAL, "无法创建本机恢复检查运行时"))?;
            runtime.block_on(async move {
                let workspace_dir = locate::authorize_workspace_dir(&folder, store.data_dir())
                    .map_err(ToolError::from)?;
                let Some(workspace) = store.find_by_workspace_dir(&workspace_dir).await else {
                    return Ok(ExportRecovery::NotPublished);
                };
                let snapshot = workspace.snapshot().await;
                if let Some(expected) = project_id
                    && expected != snapshot.id
                {
                    return Err(ToolError::new(
                        locate::ERR_PROJECT_MISMATCH,
                        "项目与定位到的工作区不匹配",
                    ));
                }
                let Some(operation_id) = operation_id.as_deref() else {
                    return Ok(ExportRecovery::Ambiguous);
                };
                verify_export_attempt(
                    &workspace.dir,
                    &workspace_dir,
                    &snapshot,
                    format,
                    raw_path.as_deref(),
                    overwrite,
                    operation_id,
                    store.data_dir(),
                )
            })
        })
        .await
        .map_err(|_| ToolError::new(ERR_INTERNAL, "本机恢复检查线程异常"))?
    }

    async fn replay_committed_call(
        &self,
        call: ToolCall,
        credential: Option<EditCommitCredential>,
    ) -> Result<Value, ToolError> {
        let handler = ApplicationHandler::local_replay(self.data_dir.clone());
        match ToolHandler::call(&handler, call, CancellationToken::new()).await {
            Ok(value) => Ok(value),
            Err(error) => {
                let mut error = error.with_authoritative();
                if !error.has_commit_extra()
                    && let Some(credential) = credential
                    && let Ok(value) = serde_json::to_value(safe_edit_commit_value(credential))
                {
                    error = error.with_extra_field("commit", value);
                }
                Err(error)
            }
        }
    }
}

const OWNER_ROUTE_REDISCOVERY_TIMEOUT: Duration = Duration::from_millis(600);
const OWNER_ROUTE_POLL: Duration = Duration::from_millis(20);
const OWNER_ROUTE_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const OWNER_ROUTE_OPERATION_TIMEOUT: Duration = Duration::from_secs(300);
const OWNER_ROUTE_QUEUE_WAIT_MS: u64 = 1000;
const OWNER_UNCERTAIN_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

enum RouteAttempt<T> {
    NotRouted,
    Done(T),
    Uncertain(UncertainOwnerCall),
}

struct UncertainOwnerCall {
    call: ToolCall,
    owner_instance_id: String,
    cancel_requested: bool,
}

struct DiscoveredOwner {
    client: OwnerClient,
    ping: crate::session::transport::owner::OwnerPing,
}

enum EditCommitState {
    Committed(EditCommitCredential),
    NotCommitted,
    Locked,
}

enum OwnerEditState {
    Committed(EditCommitCredential),
    RestartedNotCommitted,
    SameOwnerUnknown,
}

#[derive(Debug)]
enum ExportRecovery {
    Published(Value),
    NotPublished,
    Locked,
    Ambiguous,
}

fn attach_owner_export_operation_id(call: ToolCall, operation_id: &str) -> ToolCall {
    match call {
        ToolCall::ProjectTask {
            folder,
            action:
                ProjectTaskAction::Export {
                    format,
                    version,
                    project_id,
                    path,
                    overwrite,
                    operation_id: None,
                },
            job,
        } => ToolCall::ProjectTask {
            folder,
            action: ProjectTaskAction::Export {
                format,
                version,
                project_id,
                path,
                overwrite,
                operation_id: Some(operation_id.to_string()),
            },
            job,
        },
        other => other,
    }
}

fn is_recoverable_owner_transaction(call: &ToolCall) -> bool {
    matches!(
        call,
        ToolCall::ProjectTask {
            action:
                ProjectTaskAction::Edit { .. }
                | ProjectTaskAction::Export { .. }
                | ProjectTaskAction::ApplyPauseCandidate { .. },
            ..
        }
    )
}

fn call_request_id(call: &ToolCall) -> Option<String> {
    match call {
        ToolCall::ProjectTask {
            action: ProjectTaskAction::Edit { input },
            ..
        } => input
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        ToolCall::ProjectTask {
            action: ProjectTaskAction::ApplyPauseCandidate { input },
            ..
        } => input
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

fn call_operation_id(call: &ToolCall) -> Option<String> {
    match call {
        ToolCall::ProjectTask {
            action: ProjectTaskAction::Export { operation_id, .. },
            ..
        } => operation_id.clone(),
        _ => None,
    }
}

fn uncommitted_owner_outcome(cancel_requested: bool, call: &ToolCall) -> ToolError {
    if cancel_requested {
        return ToolError::cancelled();
    }
    let mut details = Map::new();
    details.insert("state".into(), json!("not_committed"));
    if let Some(request_id) = call_request_id(call) {
        details.insert("request_id".into(), json!(request_id));
    }
    if let Some(operation_id) = call_operation_id(call) {
        details.insert("operation_id".into(), json!(operation_id));
    }
    details.insert("retry_same_input".into(), json!(true));
    ToolError::new(
        locate::ERR_DISCONNECTED,
        "本机服务连接中断；已确认该请求未提交/未发布，可按相同输入重试",
    )
    .with_retryable(true)
    .with_details(Value::Object(details))
    .with_authoritative()
}

fn owner_unconfirmed_error(
    request_id: Option<String>,
    operation_id: Option<String>,
) -> ToolError {
    let mut details = Map::new();
    details.insert("state".into(), json!("pending_verification"));
    if let Some(request_id) = request_id {
        details.insert("request_id".into(), json!(request_id));
    }
    let export_operation = operation_id.is_some();
    if let Some(operation_id) = operation_id {
        details.insert("operation_id".into(), json!(operation_id));
    }
    details.insert(
        "next_step".into(),
        json!(if export_operation {
            "query_project_or_retry_export"
        } else {
            "retry_same_request_id_or_query_project"
        }),
    );
    ToolError::new(
        ERR_OWNER_UNCONFIRMED,
        "无法确认本机服务请求的落盘结果；请按同一 request_id 重放或查询项目状态",
    )
    .with_retryable(true)
    .with_details(Value::Object(details))
    .with_authoritative()
}

fn export_marker_finalize_error(
    format: TaskExportFormat,
    relative_path: &str,
    revision_id: Uuid,
    revision_number: usize,
    bytes: u64,
    operation_id: Option<&str>,
) -> ToolError {
    let mut details = Map::new();
    details.insert("state".into(), json!("published_marker_unconfirmed"));
    details.insert("published".into(), json!(true));
    details.insert("format".into(), json!(format.as_str()));
    details.insert("relative_path".into(), json!(relative_path));
    details.insert("revision_id".into(), json!(revision_id));
    details.insert("revision_number".into(), json!(revision_number));
    details.insert("bytes".into(), json!(bytes));
    if let Some(operation_id) = operation_id {
        details.insert("operation_id".into(), json!(operation_id));
    }
    details.insert(
        "next_step".into(),
        json!("query_project_or_retry_export"),
    );
    ToolError::new(
        ERR_STORAGE,
        "导出文件与发布记录已写入，但尝试记录更新失败；请查询目标或重试",
    )
    .with_retryable(true)
    .with_details(Value::Object(details))
    .with_authoritative()
}

fn normalized_export_relative_path(
    format: TaskExportFormat,
    revision_number: usize,
    raw_path: Option<&str>,
) -> Option<String> {
    match raw_path {
        Some(raw) => {
            let path = std::path::Path::new(raw);
            if raw.trim().is_empty() || path.is_absolute() {
                return None;
            }
            let mut parts = Vec::new();
            for component in path.components() {
                match component {
                    std::path::Component::Normal(name) => {
                        parts.push(name.to_string_lossy().into_owned())
                    }
                    std::path::Component::CurDir => {}
                    _ => return None,
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("/"))
            }
        }
        None => match format {
            TaskExportFormat::Package => Some(format!(
                "cutline-exports/cutline-v{}-package",
                revision_number
            )),
            _ => Some(format!(
                "cutline-exports/cutline-v{}.{}",
                revision_number,
                format.as_str()
            )),
        },
    }
}

fn valid_export_marker_relative_path(raw: &str) -> bool {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.contains('\\')
        || Path::new(raw).is_absolute()
    {
        return false;
    }
    let mut normal = 0usize;
    for component in Path::new(raw).components() {
        match component {
            std::path::Component::Normal(_) => normal += 1,
            _ => return false,
        }
    }
    normal > 0
}

fn read_export_attempt_marker(path: &Path) -> Result<Option<Vec<u8>>, ToolError> {
    let link_metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                match fs::symlink_metadata(parent) {
                    Ok(metadata)
                        if metadata.file_type().is_dir()
                            && !metadata.file_type().is_symlink() => {}
                    Ok(_) => {
                        return Err(ToolError::new(
                            ERR_CORRUPT_LEDGER,
                            "导出尝试记录父路径不是普通目录，无法确认发布结果",
                        )
                        .with_authoritative());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        return Err(ToolError::new(
                            ERR_STORAGE,
                            "无法访问导出尝试记录父目录，未确认发布结果",
                        )
                        .with_authoritative());
                    }
                }
            }
            return Ok(None);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出尝试记录元数据：权限不足",
            )
            .with_retryable(false)
            .with_authoritative());
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法读取导出尝试记录元数据，未确认发布结果",
            )
            .with_authoritative());
        }
    };
    if !link_metadata.file_type().is_file() {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出尝试记录不是普通文件（符号链接、目录或特殊文件），拒绝跟随并无法确认发布结果",
        )
        .with_authoritative());
    }
    if link_metadata.len() > MAX_EXPORT_ATTEMPT_MARKER_BYTES {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出尝试记录过大，无法确认本次发布结果",
        )
        .with_authoritative());
    }
    let file = match open_preview_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法读取导出尝试记录：权限不足",
            )
            .with_retryable(false)
            .with_authoritative());
        }
        Err(error) if is_symlink_loop_error(&error) => {
            return Err(ToolError::new(
                ERR_CORRUPT_LEDGER,
                "导出尝试记录在读取时被替换为符号链接，拒绝跟随并无法确认发布结果",
            )
            .with_authoritative());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "导出尝试记录在读取时消失，无法确认本次发布结果",
            )
            .with_authoritative());
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法打开导出尝试记录，未确认发布结果",
            )
            .with_authoritative());
        }
    };
    let open_metadata = file.metadata().map_err(|_| {
        ToolError::new(
            ERR_STORAGE,
            "无法检查已打开的导出尝试记录，未确认发布结果",
        )
        .with_authoritative()
    })?;
    if !open_metadata.file_type().is_file()
        || open_metadata.len() > MAX_EXPORT_ATTEMPT_MARKER_BYTES
    {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出尝试记录不是有效普通文件，无法确认本次发布结果",
        )
        .with_authoritative());
    }
    if let (Some(expected), Some(actual)) = (
        export_marker_file_identity(&link_metadata),
        export_marker_file_identity(&open_metadata),
    ) && expected != actual
    {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出尝试记录在读取期间被替换，无法确认本次发布结果",
        )
        .with_authoritative());
    }
    let mut bytes = Vec::with_capacity((open_metadata.len() as usize).min(64 * 1024));
    file.take(MAX_EXPORT_ATTEMPT_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            ToolError::new(
                ERR_STORAGE,
                "无法读取导出尝试记录，未确认发布结果",
            )
            .with_authoritative()
        })?;
    if bytes.len() as u64 > MAX_EXPORT_ATTEMPT_MARKER_BYTES {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出尝试记录过大，无法确认本次发布结果",
        )
        .with_authoritative());
    }
    Ok(Some(bytes))
}

fn export_json_exact_keys(object: &Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
}

struct StrictJsonValue(Value);

impl<'de> Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictJsonVisitor;

        impl<'de> serde::de::Visitor<'de> for StrictJsonVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Number(value.into())))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Number(value.into())))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(
                    serde_json::Number::from_f64(value)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                ))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(value)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                StrictJsonValue::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element::<StrictJsonValue>()? {
                    values.push(value.0);
                }
                Ok(StrictJsonValue(Value::Array(values)))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut object = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if object.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate JSON object key"));
                    }
                    let value = map.next_value::<StrictJsonValue>()?;
                    object.insert(key, value.0);
                }
                Ok(StrictJsonValue(Value::Object(object)))
            }
        }

        deserializer.deserialize_any(StrictJsonVisitor)
    }
}

fn parse_strict_json_value(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<StrictJsonValue>(bytes)
        .ok()
        .map(|value| value.0)
}

fn read_export_ledger_for_recovery(project_dir: &Path) -> Result<Option<Vec<u8>>, ToolError> {
    let path = project_dir.join("export_ledger.json");
    let link_metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出记录元数据：权限不足，未确认发布结果",
            )
            .with_retryable(false)
            .with_authoritative());
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法读取导出记录元数据，未确认发布结果",
            )
            .with_authoritative());
        }
    };
    if !link_metadata.file_type().is_file() {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出记录不是普通文件（符号链接、目录、FIFO 或特殊文件），拒绝跟随并无法确认发布结果",
        )
        .with_authoritative());
    }
    if link_metadata.len() > MAX_EXPORT_LEDGER_BYTES {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出记录过大，拒绝读取并无法确认发布结果",
        )
        .with_authoritative());
    }
    let file = match open_preview_no_follow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法读取导出记录：权限不足，未确认发布结果",
            )
            .with_retryable(false)
            .with_authoritative());
        }
        Err(error) if is_symlink_loop_error(&error) => {
            return Err(ToolError::new(
                ERR_CORRUPT_LEDGER,
                "导出记录在读取时被替换为符号链接，拒绝跟随并无法确认发布结果",
            )
            .with_authoritative());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "导出记录在读取时消失，未确认发布结果",
            )
            .with_authoritative());
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法打开导出记录，未确认发布结果",
            )
            .with_authoritative());
        }
    };
    let open_metadata = file.metadata().map_err(|_| {
        ToolError::new(ERR_STORAGE, "无法检查已打开的导出记录，未确认发布结果")
            .with_authoritative()
    })?;
    if !open_metadata.file_type().is_file()
        || open_metadata.len() > MAX_EXPORT_LEDGER_BYTES
    {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出记录不是有效普通文件，无法确认发布结果",
        )
        .with_authoritative());
    }
    if let (Some(expected), Some(actual)) = (
        export_marker_file_identity(&link_metadata),
        export_marker_file_identity(&open_metadata),
    ) && expected != actual
    {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出记录在读取期间被替换，无法确认发布结果",
        )
        .with_authoritative());
    }
    let mut bytes = Vec::with_capacity((open_metadata.len() as usize).min(64 * 1024));
    file.take(MAX_EXPORT_LEDGER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            ToolError::new(ERR_STORAGE, "无法读取导出记录，未确认发布结果")
                .with_authoritative()
        })?;
    if bytes.len() as u64 > MAX_EXPORT_LEDGER_BYTES {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出记录过大，无法确认发布结果",
        )
        .with_authoritative());
    }
    Ok(Some(bytes))
}

fn validate_export_ledger_for_recovery<'a>(
    ledger: &'a Value,
    project_id: &str,
    snapshot: &Project,
) -> Result<&'a Vec<Value>, ToolError> {
    let corrupt = |message: &'static str| ToolError::new(ERR_CORRUPT_LEDGER, message);
    let Some(ledger_object) = ledger.as_object() else {
        return Err(corrupt("导出记录不是对象，无法确认本次发布结果"));
    };
    if !export_json_exact_keys(ledger_object, &["version", "project_id", "entries"]) {
        return Err(corrupt("导出记录顶层字段无效，无法确认本次发布结果"));
    }
    let valid_project_id = ledger_object
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|raw| *raw == project_id && Uuid::parse_str(raw).is_ok());
    if ledger_object.get("version").and_then(Value::as_u64) != Some(2)
        || valid_project_id.is_none()
    {
        return Err(corrupt("导出记录项目或版本绑定无效，无法确认本次发布结果"));
    }
    let Some(entries) = ledger_object.get("entries").and_then(Value::as_array) else {
        return Err(corrupt("导出记录条目无效，无法确认本次发布结果"));
    };
    let mut seen_paths = std::collections::BTreeSet::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            return Err(corrupt("导出记录条目不是对象，无法确认本次发布结果"));
        };
        if !export_json_exact_keys(
            object,
            &["relative_path", "format", "source", "bytes", "sha256"],
        ) {
            return Err(corrupt("导出记录条目字段无效，无法确认本次发布结果"));
        }
        let Some(relative) = object.get("relative_path").and_then(Value::as_str) else {
            return Err(corrupt("导出记录路径无效，无法确认本次发布结果"));
        };
        if !valid_export_marker_relative_path(relative)
            || !seen_paths.insert(relative.to_string())
        {
            return Err(corrupt("导出记录路径重复或无效，无法确认本次发布结果"));
        }
        let Some(format) = object.get("format").and_then(Value::as_str) else {
            return Err(corrupt("导出记录格式无效，无法确认本次发布结果"));
        };
        if !matches!(format, "srt" | "fcpxml" | "mp4") {
            return Err(corrupt("导出记录格式无效，无法确认本次发布结果"));
        }
        let Some(source) = object.get("source").and_then(Value::as_object) else {
            return Err(corrupt("导出记录来源无效，无法确认本次发布结果"));
        };
        let Some(kind) = source.get("kind").and_then(Value::as_str) else {
            return Err(corrupt("导出记录来源类型无效，无法确认本次发布结果"));
        };
        let Some(revision_id_raw) = source.get("revision_id").and_then(Value::as_str) else {
            return Err(corrupt("导出记录来源版本无效，无法确认本次发布结果"));
        };
        if !is_canonical_hyphenated_uuid(revision_id_raw) {
            return Err(corrupt("导出记录来源版本无效，无法确认本次发布结果"));
        }
        let Ok(revision_id) = Uuid::parse_str(revision_id_raw) else {
            return Err(corrupt("导出记录来源版本无效，无法确认本次发布结果"));
        };
        let Some(revision_number) = source.get("revision_number").and_then(Value::as_u64)
        else {
            return Err(corrupt("导出记录来源版本号无效，无法确认本次发布结果"));
        };
        let Some(revision) = snapshot.revision(revision_id).ok() else {
            return Err(corrupt("导出记录来源版本不存在，无法确认本次发布结果"));
        };
        if revision.number as u64 != revision_number {
            return Err(corrupt("导出记录来源版本号不匹配，无法确认本次发布结果"));
        }
        match kind {
            "revision_export" => {
                if !matches!(format, "srt" | "fcpxml")
                    || !export_json_exact_keys(
                        source,
                        &["kind", "format", "revision_id", "revision_number"],
                    )
                    || source.get("format").and_then(Value::as_str) != Some(format)
                {
                    return Err(corrupt("导出记录来源与格式不匹配，无法确认本次发布结果"));
                }
            }
            "preview_copy" => {
                let count_valid = source
                    .get("revision_count_unchanged")
                    .and_then(Value::as_u64)
                    .is_some_and(|count| {
                        count >= revision_number
                            && count <= snapshot.revisions.len() as u64
                    });
                let valid = format == "mp4"
                    && export_json_exact_keys(
                        source,
                        &[
                            "kind",
                            "revision_id",
                            "revision_number",
                            "preview_state",
                            "reencoded",
                            "new_version",
                            "revision_count_unchanged",
                        ],
                    )
                    && source.get("preview_state").and_then(Value::as_str) == Some("playable")
                    && source.get("reencoded").and_then(Value::as_bool) == Some(false)
                    && source.get("new_version").and_then(Value::as_bool) == Some(false)
                    && count_valid;
                if !valid {
                    return Err(corrupt("导出记录来源预览绑定无效，无法确认本次发布结果"));
                }
            }
            _ => return Err(corrupt("导出记录来源类型无效，无法确认本次发布结果")),
        }
        if object.get("bytes").and_then(Value::as_u64).is_none() {
            return Err(corrupt("导出记录字节数无效，无法确认本次发布结果"));
        }
        let Some(sha) = object.get("sha256").and_then(Value::as_str) else {
            return Err(corrupt("导出记录摘要无效，无法确认本次发布结果"));
        };
        if !valid_export_sha256_hex(sha) {
            return Err(corrupt("导出记录摘要无效，无法确认本次发布结果"));
        }
    }
    Ok(entries)
}

fn verify_published_package_attempt(
    workspace_dir: &Path,
    snapshot: &Project,
    revision_id: Uuid,
    revision_number: usize,
    relative: &str,
    expected_bytes: u64,
    expected_sha: &str,
    data_dir: &Path,
) -> Result<ExportRecovery, ToolError> {
    let corrupt = |message: &'static str| ToolError::new(ERR_CORRUPT_LEDGER, message);
    let target = workspace_dir.join(relative);
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(corrupt("导出目标缺失，无法确认本次发布结果"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出目标：权限不足，未确认发布结果",
            ));
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出目标，未确认发布结果",
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(corrupt("导出目标不是普通目录，无法确认本次发布结果"));
    }
    let workspace_root = fs::canonicalize(workspace_dir).map_err(|_| {
        ToolError::new(ERR_STORAGE, "无法核对导出目标位置，未确认发布结果")
    })?;
    let canonical_target = fs::canonicalize(&target).map_err(|_| {
        ToolError::new(ERR_STORAGE, "无法核对导出目标位置，未确认发布结果")
    })?;
    if canonical_target != workspace_root.join(relative) {
        return Err(corrupt(
            "导出目标规范化路径与尝试记录不一致，无法确认本次发布结果",
        ));
    }
    let validation = validate_delivery_package_references(&target);
    if !validation.portable_after_relocation
        || !validation.report_consistency_ok
        || !validation.issues.is_empty()
    {
        return Err(corrupt("交付包校验未通过，无法确认本次发布结果"));
    }
    let disk = read_fixed_package_disk(&target)
        .map_err(|_| corrupt("交付包文件不可读取或已损坏，无法确认本次发布结果"))?;
    if disk.version_info.project_id != snapshot.id
        || disk.manifest.project_id != snapshot.id
        || disk.report.project_id != snapshot.id
    {
        return Err(corrupt("交付包项目绑定与尝试记录不一致，无法确认本次发布结果"));
    }
    if disk.version_info.revision_id != revision_id
        || disk.manifest.revision_id != revision_id
        || disk.report.revision_id != revision_id
        || disk.version_info.revision_number != revision_number
        || disk.manifest.revision_number != revision_number
        || disk.report.revision_number != revision_number
    {
        return Err(corrupt("交付包版本绑定与尝试记录不一致，无法确认本次发布结果"));
    }
    if !disk.report.published {
        return Err(corrupt("交付包发布报告未标记已发布，无法确认本次发布结果"));
    }
    if !disk.manifest_sha256.eq_ignore_ascii_case(expected_sha) {
        return Err(corrupt("交付包清单摘要与尝试记录不一致，无法确认本次发布结果"));
    }
    if disk.total_bytes != expected_bytes {
        return Err(corrupt("交付包大小与尝试记录不一致，无法确认本次发布结果"));
    }
    let result = build_package_result_value(
        revision_id,
        revision_number,
        &target,
        relative,
        &disk.manifest,
        &disk.manifest_sha256,
        &disk.version_info,
        &disk.compatibility,
        &disk.report,
        &[],
        false,
        false,
        disk.total_bytes,
    );
    let project = ProjectSummary::from_project(snapshot, workspace_dir, None);
    Ok(ExportRecovery::Published(task_envelope(
        "export",
        &project,
        data_dir,
        "导出完成",
        result,
        Vec::new(),
    )))
}

fn verify_export_attempt(
    project_dir: &Path,
    workspace_dir: &Path,
    snapshot: &Project,
    format: TaskExportFormat,
    raw_path: Option<&str>,
    overwrite: bool,
    operation_id: &str,
    data_dir: &Path,
) -> Result<ExportRecovery, ToolError> {
    verify_export_attempt_inner(
        project_dir,
        workspace_dir,
        snapshot,
        format,
        raw_path,
        overwrite,
        operation_id,
        data_dir,
    )
    .map_err(|error| {
        if error.authoritative {
            error
        } else {
            error.with_authoritative()
        }
    })
}

fn verify_export_attempt_inner(
    project_dir: &Path,
    workspace_dir: &Path,
    snapshot: &Project,
    format: TaskExportFormat,
    raw_path: Option<&str>,
    overwrite: bool,
    operation_id: &str,
    data_dir: &Path,
) -> Result<ExportRecovery, ToolError> {
    let corrupt = |message: &'static str| ToolError::new(ERR_CORRUPT_LEDGER, message);
    let Some(marker_path) = export_attempt_path(project_dir, operation_id) else {
        return Err(corrupt("导出尝试操作身份无效，无法确认本次发布结果"));
    };
    let Some(marker_bytes) = read_export_attempt_marker(&marker_path)? else {
        return Ok(ExportRecovery::NotPublished);
    };
    let marker = parse_strict_json_value(&marker_bytes)
        .ok_or_else(|| corrupt("导出尝试记录损坏或包含重复字段，无法确认本次发布结果"))?;
    let Some(marker_object) = marker.as_object() else {
        return Err(corrupt("导出尝试记录不是对象，无法确认本次发布结果"));
    };
    if !export_json_exact_keys(marker_object, &EXPORT_ATTEMPT_MARKER_KEYS) {
        return Err(corrupt(
            "导出尝试记录字段集合无效（缺失或包含未知字段），无法确认本次发布结果",
        ));
    }
    let project_id = snapshot.id.to_string();
    if marker_object.get("version").and_then(Value::as_u64)
        != Some(EXPORT_ATTEMPT_VERSION as u64)
        || marker_object
            .get("operation_id")
            .and_then(Value::as_str)
            != Some(operation_id)
        || marker_object
            .get("project_id")
            .and_then(Value::as_str)
            != Some(project_id.as_str())
        || marker_object
            .get("format")
            .and_then(Value::as_str)
            != Some(format.as_str())
    {
        return Err(corrupt("导出尝试记录身份绑定无效，无法确认本次发布结果"));
    }
    let state = match marker_object.get("state").and_then(Value::as_str) {
        Some(state @ ("published" | "preparing")) => state,
        _ => {
            return Err(corrupt(
                "导出尝试记录状态无效，无法确认本次发布结果",
            ));
        }
    };
    let Some(revision_id_raw) = marker_object.get("revision_id").and_then(Value::as_str) else {
        return Err(corrupt("导出尝试记录缺少版本标识，无法确认本次发布结果"));
    };
    if !is_canonical_hyphenated_uuid(revision_id_raw) {
        return Err(corrupt("导出尝试记录版本标识无效，无法确认本次发布结果"));
    }
    let Ok(revision_id) = Uuid::parse_str(revision_id_raw) else {
        return Err(corrupt("导出尝试记录版本标识无效，无法确认本次发布结果"));
    };
    let Some(revision_number) = marker_object
        .get("revision_number")
        .and_then(Value::as_u64)
    else {
        return Err(corrupt("导出尝试记录缺少版本号，无法确认本次发布结果"));
    };
    let Some(revision) = snapshot.revision(revision_id).ok() else {
        return Err(corrupt("导出尝试记录指向不存在的版本，无法确认本次发布结果"));
    };
    if revision.number as u64 != revision_number {
        return Err(corrupt("导出尝试记录版本号不匹配，无法确认本次发布结果"));
    }
    let Some(relative) = marker_object.get("relative_path").and_then(Value::as_str) else {
        return Err(corrupt("导出尝试记录缺少目标路径，无法确认本次发布结果"));
    };
    if !valid_export_marker_relative_path(relative) {
        return Err(corrupt("导出尝试记录目标路径无效，无法确认本次发布结果"));
    }
    let Some(expected_relative) =
        normalized_export_relative_path(format, revision.number, raw_path)
    else {
        return Err(corrupt(
            "导出尝试记录目标路径与请求不匹配，无法确认本次发布结果",
        ));
    };
    if expected_relative != relative {
        return Err(corrupt(
            "导出尝试记录目标路径与请求不匹配，无法确认本次发布结果",
        ));
    }
    let Some(marker_overwrite) = marker_object.get("overwrite").and_then(Value::as_bool) else {
        return Err(corrupt("导出尝试记录缺少覆盖标记，无法确认本次发布结果"));
    };
    if marker_overwrite != overwrite {
        return Err(corrupt(
            "导出尝试记录覆盖标记与请求不一致，无法确认本次发布结果",
        ));
    }
    let Some(expected_bytes) = marker_object.get("bytes").and_then(Value::as_u64) else {
        return Err(corrupt("导出尝试记录缺少字节数，无法确认本次发布结果"));
    };
    let Some(expected_sha) = marker_object.get("sha256").and_then(Value::as_str) else {
        return Err(corrupt("导出尝试记录缺少摘要，无法确认本次发布结果"));
    };
    if !valid_export_sha256_hex(expected_sha) {
        return Err(corrupt("导出尝试记录摘要无效，无法确认本次发布结果"));
    }
    let revision_id = revision.id.to_string();
    if format == TaskExportFormat::Package {
        if state == "preparing" {
            return Ok(ExportRecovery::Ambiguous);
        }
        return verify_published_package_attempt(
            workspace_dir,
            snapshot,
            revision.id,
            usize::try_from(revision_number)
                .map_err(|_| corrupt("导出尝试记录版本号无效，无法确认本次发布结果"))?,
            relative,
            expected_bytes,
            expected_sha,
            data_dir,
        );
    }

    let ledger_value = match read_export_ledger_for_recovery(project_dir)? {
        Some(ledger_bytes) => Some(
            parse_strict_json_value(&ledger_bytes).ok_or_else(|| {
                corrupt("导出记录损坏、含重复字段或格式无效；无法确认本次发布结果")
            })?,
        ),
        None if state == "preparing" => return Ok(ExportRecovery::Ambiguous),
        None => {
            return Err(corrupt(
                "导出记录缺失；无法确认本次发布结果",
            ));
        }
    };
    let Some(ledger_value) = ledger_value else {
        return Ok(ExportRecovery::Ambiguous);
    };
    let ledger_entries =
        validate_export_ledger_for_recovery(&ledger_value, &project_id, snapshot)?;
    if state == "preparing" {
        return Ok(ExportRecovery::Ambiguous);
    }

    let mut matching_entries = ledger_entries
        .iter()
        .filter(|entry| entry["relative_path"].as_str() == Some(relative));
    let Some(entry) = matching_entries.next() else {
        return Err(corrupt(
            "导出记录缺少本次发布的路径条目，无法确认本次发布结果",
        ));
    };
    if matching_entries.next().is_some() {
        return Err(corrupt(
            "导出记录存在重复的本次发布路径条目，无法确认本次发布结果",
        ));
    }
    if entry["format"].as_str() != Some(format.as_str())
        || entry["source"]["revision_id"].as_str() != Some(revision_id.as_str())
        || entry["source"]["revision_number"].as_u64() != Some(revision_number)
        || (format != TaskExportFormat::Mp4
            && entry["source"]["format"].as_str() != Some(format.as_str()))
        || entry["bytes"].as_u64() != Some(expected_bytes)
        || entry["sha256"].as_str() != Some(expected_sha)
    {
        return Err(corrupt(
            "导出记录条目与已发布尝试记录不一致，无法确认本次发布结果",
        ));
    }
    let target = workspace_dir.join(relative);
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(corrupt("导出目标缺失，无法确认本次发布结果"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出目标：权限不足，未确认发布结果",
            ));
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法访问导出目标，未确认发布结果",
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(corrupt("导出目标不是普通文件，无法确认本次发布结果"));
    }
    if metadata.len() != expected_bytes {
        return Err(corrupt(
            "导出目标大小与尝试记录不一致，无法确认本次发布结果",
        ));
    }
    let workspace_root = fs::canonicalize(workspace_dir).map_err(|_| {
        ToolError::new(ERR_STORAGE, "无法核对导出目标位置，未确认发布结果")
    })?;
    let canonical_target = fs::canonicalize(&target).map_err(|_| {
        ToolError::new(ERR_STORAGE, "无法核对导出目标位置，未确认发布结果")
    })?;
    if canonical_target != workspace_root.join(relative) {
        return Err(corrupt(
            "导出目标规范化路径与尝试记录不一致，无法确认本次发布结果",
        ));
    }
    match paths::sha256_file(&target) {
        Ok(actual) if actual.eq_ignore_ascii_case(expected_sha) => {}
        Ok(_) => {
            return Err(corrupt(
                "导出目标摘要与尝试记录不一致，无法确认本次发布结果",
            ));
        }
        Err(_) => {
            return Err(ToolError::new(
                ERR_STORAGE,
                "无法读取导出目标摘要，未确认发布结果",
            ));
        }
    }
    let note = match format {
        TaskExportFormat::Srt => "SRT 字幕文件已写入工作区",
        TaskExportFormat::Fcpxml => {
            "FCPXML 1.10 文件已写入工作区；尚未在 Final Cut Pro 中真机导入验证"
        }
        TaskExportFormat::Mp4 => {
            "MP4 成片已从固定版本可播放预览复制到工作区（未重新编码、未新增版本）"
        }
        TaskExportFormat::Package => "固定版本交付包已发布",
    };
    let mut result = json!({
        "format": format.as_str(),
        "version": { "id": revision.id, "number": revision.number },
        "path": target,
        "relative_path": relative,
        "bytes": expected_bytes,
        "note": note,
    });
    if matches!(format, TaskExportFormat::Mp4) {
        result["source"] = entry["source"].clone();
    }
    let project = ProjectSummary::from_project(snapshot, workspace_dir, None);
    Ok(ExportRecovery::Published(task_envelope(
        "export",
        &project,
        data_dir,
        "导出完成",
        result,
        Vec::new(),
    )))
}

fn scan_export_attempt_locked(
    data_dir: &Path,
    folder: &str,
    format: TaskExportFormat,
    project_id: Option<Uuid>,
    raw_path: Option<&str>,
    overwrite: bool,
    operation_id: &str,
) -> Result<ExportRecovery, ToolError> {
    if !valid_export_operation_id(operation_id) {
        return Err(ToolError::new(
            ERR_CORRUPT_LEDGER,
            "导出尝试操作身份无效，无法确认本次发布结果",
        ));
    }
    let Ok(folder_canonical) = fs::canonicalize(folder) else {
        return Ok(ExportRecovery::Locked);
    };
    let Ok(projects) = fs::read_dir(data_dir.join("projects")) else {
        return Ok(ExportRecovery::Locked);
    };
    for entry in projects.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let project_dir = entry.path();
        let Ok(project_bytes) = fs::read(project_dir.join("project.json")) else {
            continue;
        };
        let Ok(snapshot) = serde_json::from_slice::<Project>(&project_bytes) else {
            continue;
        };
        if let Some(expected) = project_id
            && expected != snapshot.id
        {
            continue;
        }
        let Some(workspace_dir) = snapshot.workspace_dir.as_deref() else {
            continue;
        };
        let Ok(workspace_dir) = fs::canonicalize(workspace_dir) else {
            continue;
        };
        if workspace_dir != folder_canonical {
            continue;
        }
        return match verify_export_attempt(
            &project_dir,
            &workspace_dir,
            &snapshot,
            format,
            raw_path,
            overwrite,
            operation_id,
            data_dir,
        ) {
            // While the owner still holds Store, a genuinely absent marker can
            // mean the routed export has not reached its marker-writing phase
            // yet. Keep waiting; owner-death/local-open path turns true absence
            // into NotPublished. Every present-but-invalid marker surfaces as a
            // fast authoritative error from verify_export_attempt above.
            Ok(ExportRecovery::NotPublished) => Ok(ExportRecovery::Locked),
            other => other,
        };
    }
    Ok(ExportRecovery::Locked)
}

struct CancelMonitor {
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CancelMonitor {
    fn finish(mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CancelMonitor {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn wait_monitor_interval(done: &AtomicBool, interval: Duration) {
    let deadline = Instant::now() + interval;
    while !done.load(Ordering::SeqCst) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

fn spawn_owner_cancel_monitor(
    data_dir: PathBuf,
    request_id: String,
    cancel: CancellationToken,
) -> CancelMonitor {
    let done = Arc::new(AtomicBool::new(false));
    let done_for_thread = done.clone();
    let handle = thread::Builder::new()
        .name("cutline-mcp-owner-cancel".into())
        .spawn(move || {
            let mut confirmed = false;
            while !done_for_thread.load(Ordering::SeqCst) {
                if cancel.is_cancelled() && !confirmed {
                    let result = OwnerClient::connect_with_timeout(
                        &data_dir,
                        Duration::from_millis(500),
                    )
                    .and_then(|mut client| {
                        client.set_timeout(Duration::from_millis(1000))?;
                        client.cancel_request(&request_id)
                    });
                    if matches!(result, Ok(true)) {
                        confirmed = true;
                    }
                    wait_monitor_interval(&done_for_thread, Duration::from_millis(10));
                } else {
                    wait_monitor_interval(&done_for_thread, Duration::from_millis(5));
                }
            }
        })
        .ok();
    CancelMonitor { done, handle }
}

fn owner_error_explicit_cancel(error: &OwnerError) -> bool {
    matches!(
        error,
        OwnerError::Protocol { code, .. } if *code == ERR_CANCELLED
    ) || matches!(
        error,
        OwnerError::Remote(rpc) if rpc.code == ERR_CANCELLED
    )
}

fn owner_error_lookup_unavailable(error: &OwnerError) -> bool {
    matches!(
        error,
        OwnerError::Remote(rpc)
            if matches!(rpc.code.as_str(), "unknown_method" | "owner_busy")
    ) || matches!(
        error,
        OwnerError::Protocol { code, .. }
            if matches!(*code, "unknown_method" | "owner_busy")
    )
}

fn owner_error_uncertain_after_cancel(error: &OwnerError) -> bool {
    match error {
        OwnerError::Transport(_) => true,
        OwnerError::Remote(rpc) => matches!(
            rpc.code.as_str(),
            "owner_shutdown" | "owner_timeout" | "owner_unavailable"
        ),
        _ => false,
    }
}

fn owner_route_error_retryable(error: &OwnerError) -> bool {
    match error {
        OwnerError::Transport(TransportError::ServerUnavailable { .. })
        | OwnerError::Transport(TransportError::EndpointBusy { .. })
        | OwnerError::Transport(TransportError::Timeout { .. })
        | OwnerError::Transport(TransportError::Disconnected { .. }) => true,
        OwnerError::Transport(TransportError::Io { source, .. }) => matches!(
            source.kind(),
            std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionRefused
        ),
        OwnerError::Remote(rpc) => matches!(
            rpc.code.as_str(),
            "owner_unavailable" | "owner_shutdown" | "owner_busy"
        ),
        _ => false,
    }
}

fn discover_owner_for_route(
    data_dir: &Path,
    cancel: &CancellationToken,
) -> Result<Option<DiscoveredOwner>, OwnerError> {
    let deadline = Instant::now() + OWNER_ROUTE_REDISCOVERY_TIMEOUT;
    let mut saw_retryable = false;
    loop {
        if cancel.is_cancelled() {
            return Err(OwnerError::Protocol {
                code: ERR_CANCELLED,
                message: "请求已取消".into(),
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() && saw_retryable {
            return Ok(None);
        }
        let connect_timeout = if remaining.is_zero() {
            Duration::from_millis(1)
        } else {
            remaining.min(OWNER_ROUTE_CONNECT_TIMEOUT)
        };
        let error = match OwnerClient::connect_with_timeout(data_dir, connect_timeout) {
            Ok(mut client) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    OwnerError::Transport(TransportError::Timeout {
                        operation: "read",
                        timeout_ms: 0,
                    })
                } else {
                    match client
                        .set_timeout(remaining.max(Duration::from_millis(1)))
                        .and_then(|_| client.ping())
                    {
                        Ok(ping) => return Ok(Some(DiscoveredOwner { client, ping })),
                        Err(error) => error,
                    }
                }
            }
            Err(error) => error,
        };
        if !owner_route_error_retryable(&error) {
            return Err(error);
        }
        saw_retryable = true;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= OWNER_ROUTE_POLL {
            return Ok(None);
        }
        let target = Instant::now() + remaining.min(OWNER_ROUTE_POLL);
        while Instant::now() < target {
            if cancel.is_cancelled() {
                return Err(OwnerError::Protocol {
                    code: ERR_CANCELLED,
                    message: "请求已取消".into(),
                });
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn map_owner_route_error(error: OwnerError) -> ToolError {
    match error {
        OwnerError::Remote(rpc) => {
            if rpc.code == ERR_CANCELLED {
                return ToolError::cancelled();
            }
            if rpc.code == "response_too_large" {
                return ToolError::new(
                    ERR_RESULT_TOO_LARGE,
                    "本机服务响应超过通道上限，请使用 compact=true 重试",
                )
                .with_retryable(true);
            }
            if rpc.code == "line_too_large" {
                return ToolError::new(
                    locate::ERR_INVALID_ARGUMENTS,
                    "本机服务请求超过通道上限，请拆分输入后重试",
                );
            }
            let code = static_tool_error_code(&rpc.code);
            let mut mapped = ToolError::new(code, rpc.message);
            if matches!(
                rpc.code.as_str(),
                "owner_unavailable" | "owner_shutdown" | "owner_busy" | "owner_timeout"
            ) {
                mapped = mapped.with_retryable(true);
            }
            mapped
        }
        OwnerError::Protocol { code, message } => {
            if code == ERR_CANCELLED {
                return ToolError::cancelled();
            }
            ToolError::new(static_tool_error_code(code), message)
        }
        other => {
            let retryable = owner_route_error_retryable(&other);
            let mapped = locate::map_owner_error(&other);
            let error = ToolError::new(mapped.code, mapped.message);
            if retryable { error.with_retryable(true) } else { error }
        }
    }
}

impl ToolHandler for ApplicationHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            let call_for_route = call.clone();
            let cancel_for_children = cancel.clone();
            let cancel_for_direct = cancel.clone();
            let result = crate::process::with_cancellation(cancel_for_children, async move {
                let cancel = cancel_for_direct;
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
                    ToolCall::ProjectTask { folder, action, job } => {
                        self.project_task(&folder, action, job, &cancel).await
                    }
                    ToolCall::JobStatus { .. } | ToolCall::JobCancel { .. } => {
                        Err(ToolError::new(ERR_INTERNAL, "任务查询由 MCP 任务层处理"))
                    }
                }
            })
            .await;
            let route_eligible = !matches!(
                call_for_route,
                ToolCall::ProjectLocate { .. }
                    | ToolCall::InspectProject { .. }
                    | ToolCall::JobStatus { .. }
                    | ToolCall::JobCancel { .. }
            );
            if route_eligible
                && self.route_to_owner
                && self.owner.is_none()
                && result.as_ref().err().is_some_and(|error| error.code == locate::ERR_STORE_LOCKED)
                && let Some(routed) = self.route_owner_call(call_for_route, cancel).await
            {
                return routed;
            }
            result
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        Box::pin(async move {
            let call_for_route = call.clone();
            let result = self.prepare_job_call(call, &cancel).await;
            if self.route_to_owner
                && self.owner.is_none()
                && result.as_ref().err().is_some_and(|error| error.code == locate::ERR_STORE_LOCKED)
                && let Some(routed) = self.route_owner_prepare(call_for_route, cancel).await
            {
                return routed;
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age_export_marker(path: &Path) {
        let stale = std::time::SystemTime::now() - EXPORT_ATTEMPT_TTL * 2;
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(stale)
            .unwrap();
    }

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
                TOOL_PROJECT_TASK,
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

    #[test]
    fn export_attempt_marker_drop_cleans_preparing_before_publish() {
        let temp = tempfile::tempdir().expect("tempdir");
        let operation_id = "op-pre-publish";
        let record = json!({
            "version": EXPORT_ATTEMPT_VERSION,
            "operation_id": operation_id,
            "project_id": Uuid::new_v4(),
            "relative_path": "deliv/a.srt",
            "format": "srt",
            "revision_id": Uuid::new_v4(),
            "revision_number": 1,
            "overwrite": false,
            "bytes": 5,
            "sha256": "a".repeat(64),
            "state": "preparing"
        });
        let marker = ExportAttemptMarker::prepare(temp.path(), record).expect("prepare marker");
        let path = export_attempt_path(temp.path(), operation_id).expect("marker path");
        assert!(path.is_file());
        drop(marker);
        assert!(!path.exists(), "pre-publish failure marker must be cleaned");
    }

    #[cfg(unix)]
    #[test]
    fn export_attempt_marker_retains_preparing_evidence_after_finalize_failure() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("tempdir");
        let operation_id = "op-finalize-fail";
        let record = json!({
            "version": EXPORT_ATTEMPT_VERSION,
            "operation_id": operation_id,
            "project_id": Uuid::new_v4(),
            "relative_path": "deliv/a.srt",
            "format": "srt",
            "revision_id": Uuid::new_v4(),
            "revision_number": 1,
            "overwrite": false,
            "bytes": 5,
            "sha256": "a".repeat(64),
            "state": "preparing"
        });
        let mut marker = ExportAttemptMarker::prepare(temp.path(), record).expect("prepare marker");
        marker.preserve_evidence();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555))
            .expect("readonly project dir");
        let outcome = marker.mark_published();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))
            .expect("restore project dir");
        assert!(outcome.is_err(), "readonly dir must fail mark_published");
        drop(marker);
        let path = export_attempt_path(temp.path(), operation_id).expect("marker path");
        let bytes = fs::read(&path).expect("preparing marker evidence must survive");
        let disk: Value = serde_json::from_slice(&bytes).expect("marker json");
        assert_eq!(disk["state"], json!("preparing"));
        assert_eq!(disk["bytes"], json!(5));
    }

    #[test]
    fn owner_unconfirmed_error_keeps_safe_structured_retry_fields() {
        let edit = owner_unconfirmed_error(Some("req-edit-1".into()), None);
        let envelope = edit.envelope();
        assert_eq!(envelope["error"]["code"], json!(ERR_OWNER_UNCONFIRMED));
        assert_eq!(envelope["error"]["retryable"], json!(true));
        assert_eq!(
            envelope["error"]["details"]["state"],
            json!("pending_verification")
        );
        assert_eq!(
            envelope["error"]["details"]["request_id"],
            json!("req-edit-1")
        );
        assert_eq!(
            envelope["error"]["details"]["next_step"],
            json!("retry_same_request_id_or_query_project")
        );
        let export = owner_unconfirmed_error(None, Some("op-export-1".into()));
        let envelope = export.envelope();
        assert_eq!(
            envelope["error"]["details"]["operation_id"],
            json!("op-export-1")
        );
        assert_eq!(
            envelope["error"]["details"]["next_step"],
            json!("query_project_or_retry_export")
        );
        assert!(!envelope.to_string().contains("/tmp/"));
    }

    #[test]
    fn export_marker_finalize_error_is_authoritative_and_safe() {
        let revision_id = Uuid::new_v4();
        let error = export_marker_finalize_error(
            TaskExportFormat::Srt,
            "deliv/report.srt",
            revision_id,
            2,
            90,
            Some("op-finalize-1"),
        );
        let envelope = error.envelope();
        assert!(error.authoritative);
        assert_eq!(envelope["error"]["code"], json!(ERR_STORAGE));
        assert_eq!(envelope["error"]["retryable"], json!(true));
        assert_eq!(envelope["error"]["details"]["state"], json!("published_marker_unconfirmed"));
        assert_eq!(envelope["error"]["details"]["published"], json!(true));
        assert_eq!(envelope["error"]["details"]["relative_path"], json!("deliv/report.srt"));
        assert_eq!(envelope["error"]["details"]["revision_id"], json!(revision_id));
        assert_eq!(envelope["error"]["details"]["revision_number"], json!(2));
        assert_eq!(envelope["error"]["details"]["bytes"], json!(90));
        assert_eq!(envelope["error"]["details"]["operation_id"], json!("op-finalize-1"));
        assert_eq!(envelope["error"]["details"]["next_step"], json!("query_project_or_retry_export"));
        assert!(!envelope.to_string().contains("/tmp/"));
    }

    #[test]
    fn export_attempt_verification_rejects_tampered_or_incomplete_markers() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let project_dir = temp.path().join("project");
        fs::create_dir_all(workspace.join("deliv")).unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(workspace.join("deliv/a.srt"), b"hello").unwrap();
        let project_id = Uuid::new_v4();
        let revision_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let snapshot: Project = serde_json::from_value(json!({
            "id": project_id,
            "name": "marker-test",
            "created_at": 0,
            "rate": {"num": 25, "den": 1},
            "assets": [],
            "revisions": [{
                "id": revision_id,
                "number": 1,
                "parent": null,
                "actor": "user",
                "turn_id": turn_id,
                "clips": [],
                "rate": {"num": 25, "den": 1},
                "width": 160,
                "height": 90,
                "frames": 50,
                "focus_frame": 0
            }],
            "current": revision_id,
            "turns": [],
            "workspace_dir": workspace.to_string_lossy()
        }))
        .expect("minimal project json");
        let sha = crate::session::publish::sha256_hex(b"hello");
        fs::write(
            project_dir.join("export_ledger.json"),
            serde_json::to_vec(&json!({
                "version": 2,
                "project_id": project_id,
                "entries": [{
                    "relative_path": "deliv/a.srt",
                    "format": "srt",
                    "source": {
                        "kind": "revision_export",
                        "format": "srt",
                        "revision_id": revision_id,
                        "revision_number": 1
                    },
                    "bytes": 5,
                    "sha256": sha
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let operation_id = "op-verify-1";
        let marker_path = export_attempt_path(&project_dir, operation_id).unwrap();
        let base_record = json!({
            "version": EXPORT_ATTEMPT_VERSION,
            "operation_id": operation_id,
            "project_id": project_id,
            "relative_path": "deliv/a.srt",
            "format": "srt",
            "revision_id": revision_id,
            "revision_number": 1,
            "overwrite": false,
            "bytes": 5,
            "sha256": sha,
            "state": "published"
        });
        fs::write(&marker_path, serde_json::to_vec(&base_record).unwrap()).unwrap();
        match verify_export_attempt(
            &project_dir,
            &workspace,
            &snapshot,
            TaskExportFormat::Srt,
            Some("deliv/a.srt"),
            false,
            operation_id,
            temp.path(),
        )
        .expect("valid marker")
        {
            ExportRecovery::Published(value) => {
                assert_eq!(value["result"]["version"]["id"], json!(revision_id));
                assert_eq!(value["result"]["bytes"], json!(5));
            }
            other => panic!("expected published, got {other:?}"),
        }

        let mut missing_revision = base_record.clone();
        missing_revision.as_object_mut().unwrap().remove("revision_number");
        fs::write(&marker_path, serde_json::to_vec(&missing_revision).unwrap()).unwrap();
        let error = verify_export_attempt(
            &project_dir, &workspace, &snapshot, TaskExportFormat::Srt,
            Some("deliv/a.srt"), false, operation_id, temp.path(),
        )
        .expect_err("missing revision field must fail closed");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);

        let mut old_marker = base_record.clone();
        old_marker["version"] = json!(0);
        fs::write(&marker_path, serde_json::to_vec(&old_marker).unwrap()).unwrap();
        let error = verify_export_attempt(
            &project_dir, &workspace, &snapshot, TaskExportFormat::Srt,
            Some("deliv/a.srt"), false, operation_id, temp.path(),
        )
        .expect_err("old marker schema must fail closed");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);

        let mut conflict = base_record.clone();
        conflict["relative_path"] = json!("deliv/b.srt");
        fs::write(&marker_path, serde_json::to_vec(&conflict).unwrap()).unwrap();
        let error = verify_export_attempt(
            &project_dir, &workspace, &snapshot, TaskExportFormat::Srt,
            Some("deliv/a.srt"), false, operation_id, temp.path(),
        )
        .expect_err("conflicting marker path must fail closed");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);

        let mut traversal = base_record.clone();
        traversal["relative_path"] = json!("../escape.srt");
        fs::write(&marker_path, serde_json::to_vec(&traversal).unwrap()).unwrap();
        let error = verify_export_attempt(
            &project_dir, &workspace, &snapshot, TaskExportFormat::Srt,
            Some("../escape.srt"), false, operation_id, temp.path(),
        )
        .expect_err("traversal marker path must fail closed");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);

        let mut preparing = base_record.clone();
        preparing["state"] = json!("preparing");
        fs::write(&marker_path, serde_json::to_vec(&preparing).unwrap()).unwrap();
        match verify_export_attempt(
            &project_dir, &workspace, &snapshot, TaskExportFormat::Srt,
            Some("deliv/a.srt"), false, operation_id, temp.path(),
        )
        .expect("preparing marker")
        {
            ExportRecovery::Ambiguous => {}
            other => panic!("preparing marker must be ambiguous, got {other:?}"),
        }

        fs::remove_file(&marker_path).unwrap();
        match verify_export_attempt(
            &project_dir, &workspace, &snapshot, TaskExportFormat::Srt,
            Some("deliv/a.srt"), false, operation_id, temp.path(),
        )
        .expect("absent marker")
        {
            ExportRecovery::NotPublished => {}
            other => panic!("absent marker must be not published, got {other:?}"),
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            use std::process::Command;

            let marker_bytes = serde_json::to_vec(&base_record).unwrap();
            let assert_authoritative_marker_error = |label: &str| {
                let error = verify_export_attempt(
                    &project_dir,
                    &workspace,
                    &snapshot,
                    TaskExportFormat::Srt,
                    Some("deliv/a.srt"),
                    false,
                    operation_id,
                    temp.path(),
                )
                .expect_err(label);
                assert!(error.authoritative, "{label}: {error:?}");
                assert!(
                    matches!(error.code, ERR_CORRUPT_LEDGER | ERR_STORAGE),
                    "{label}: {error:?}"
                );
            };

            // Dangling symlink must not be mistaken for truly missing.
            let dangling_target = temp.path().join("does-not-exist.json");
            symlink(&dangling_target, &marker_path).unwrap();
            assert_authoritative_marker_error("dangling marker symlink");
            assert!(fs::symlink_metadata(&marker_path).unwrap().file_type().is_symlink());
            fs::remove_file(&marker_path).unwrap();

            // Symlink to a valid marker JSON is rejected without reading or
            // altering the victim target.
            let victim = temp.path().join("victim-marker.json");
            fs::write(&victim, &marker_bytes).unwrap();
            symlink(&victim, &marker_path).unwrap();
            assert_authoritative_marker_error("valid marker symlink");
            assert_eq!(fs::read(&victim).unwrap(), marker_bytes);
            assert!(fs::symlink_metadata(&marker_path).unwrap().file_type().is_symlink());
            fs::remove_file(&marker_path).unwrap();
            assert_eq!(fs::read(&victim).unwrap(), marker_bytes);

            // Directory and FIFO/non-regular entries fail closed.
            fs::create_dir(&marker_path).unwrap();
            assert_authoritative_marker_error("directory marker");
            fs::remove_dir(&marker_path).unwrap();
            if Command::new("mkfifo").arg(&marker_path).status().is_ok_and(|status| status.success()) {
                assert_authoritative_marker_error("fifo marker");
                fs::remove_file(&marker_path).unwrap();
            }

            // Unreadable regular marker, empty/truncated/bad schema.
            fs::write(&marker_path, &marker_bytes).unwrap();
            fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_authoritative_marker_error("unreadable marker");
            fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(&marker_path, b"").unwrap();
            assert_authoritative_marker_error("empty marker");
            fs::write(&marker_path, b"{").unwrap();
            assert_authoritative_marker_error("truncated marker");
            fs::write(&marker_path, b"{\"version\":1}").unwrap();
            assert_authoritative_marker_error("incomplete schema marker");
            fs::remove_file(&marker_path).unwrap();

            // Cleanup only unlinks its own UUID-named ordinary files, skips
            // symlinks/directories/foreign names, and never removes victims.
            let test_victim = temp.path().join("touch-victim.txt");
            fs::write(&test_victim, b"victim").unwrap();
            let stale_marker_path = project_dir
                .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
            let stale_tmp_path = project_dir
                .join(format!(".export-attempt-tmp-{}", Uuid::new_v4()));
            let unrelated_user = project_dir.join(".export-attempt-user.json");
            fs::write(&stale_marker_path, b"old-marker").unwrap();
            fs::write(&stale_tmp_path, b"old-temp").unwrap();
            fs::write(&unrelated_user, b"user-file").unwrap();
            for path in [&test_victim, &stale_marker_path, &stale_tmp_path, &unrelated_user] {
                age_export_marker(path);
            }
            let cleanup_symlink = project_dir
                .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
            symlink(&test_victim, &cleanup_symlink).unwrap();
            cleanup_stale_export_attempts(&project_dir);
            assert_eq!(fs::read(&test_victim).unwrap(), b"victim");
            assert!(fs::symlink_metadata(&cleanup_symlink).unwrap().file_type().is_symlink());
            assert!(!stale_marker_path.exists(), "stale own marker removed");
            assert!(!stale_tmp_path.exists(), "stale own temp removed");
            assert!(unrelated_user.exists(), "foreign prefix-named file preserved");
            fs::remove_file(&cleanup_symlink).unwrap();
            fs::remove_file(&unrelated_user).unwrap();

            // Identity recheck rejects a path swapped to a different victim
            // after stale metadata was captured.
            let replaced_path = project_dir
                .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
            fs::write(&replaced_path, b"old").unwrap();
            let old_identity =
                export_marker_file_identity(&fs::symlink_metadata(&replaced_path).unwrap())
                    .unwrap();
            fs::remove_file(&replaced_path).unwrap();
            fs::write(&replaced_path, b"replacement-victim-longer").unwrap();
            assert!(!remove_stale_export_attempt_if_same_identity(
                &replaced_path,
                old_identity
            ));
            assert_eq!(fs::read(&replaced_path).unwrap(), b"replacement-victim-longer");
            fs::remove_file(&replaced_path).unwrap();

            // Owner-alive locked scan must return the authoritative error for
            // a non-regular marker instead of skipping it and waiting 60 s.
            let data_dir = temp.path().join("data");
            let scanned_project = data_dir.join("projects").join(project_id.to_string());
            fs::create_dir_all(&scanned_project).unwrap();
            fs::write(
                scanned_project.join("project.json"),
                serde_json::to_vec(&snapshot).unwrap(),
            )
            .unwrap();
            let scanned_marker = export_attempt_path(&scanned_project, operation_id).unwrap();
            symlink(&dangling_target, &scanned_marker).unwrap();
            let error = scan_export_attempt_locked(
                &data_dir,
                workspace.to_str().unwrap(),
                TaskExportFormat::Srt,
                Some(project_id),
                Some("deliv/a.srt"),
                false,
                operation_id,
            )
            .expect_err("locked scan dangling marker");
            assert!(error.authoritative, "{error:?}");
            assert!(matches!(error.code, ERR_CORRUPT_LEDGER | ERR_STORAGE), "{error:?}");
            assert!(fs::symlink_metadata(&scanned_marker).unwrap().file_type().is_symlink());
            fs::remove_file(&scanned_marker).unwrap();
        }

        // Published marker content mismatches (sha/bytes/ledger/target) must
        // fail closed immediately as authoritative errors, never Ambiguous.
        let target_path = workspace.join("deliv/a.srt");
        let ledger_path = project_dir.join("export_ledger.json");
        let baseline_target = fs::read(&target_path).unwrap();
        let baseline_ledger = fs::read(&ledger_path).unwrap();
        let ledger_json: Value = serde_json::from_slice(&baseline_ledger).unwrap();
        let assert_mismatch_error = |label: &str| {
            let error = verify_export_attempt(
                &project_dir,
                &workspace,
                &snapshot,
                TaskExportFormat::Srt,
                Some("deliv/a.srt"),
                false,
                operation_id,
                temp.path(),
            )
            .expect_err(label);
            assert!(error.authoritative, "{label}: {error:?}");
            assert!(
                matches!(error.code, ERR_CORRUPT_LEDGER | ERR_STORAGE),
                "{label}: {error:?}"
            );
        };
        fs::write(&marker_path, serde_json::to_vec(&base_record).unwrap()).unwrap();

        let mut sha_zero = base_record.clone();
        sha_zero["sha256"] = json!("0".repeat(64));
        fs::write(&marker_path, serde_json::to_vec(&sha_zero).unwrap()).unwrap();
        assert_mismatch_error("published marker sha256 zero");
        assert_eq!(fs::read(&target_path).unwrap(), baseline_target);
        assert_eq!(fs::read(&ledger_path).unwrap(), baseline_ledger);

        let mut bytes_wrong = base_record.clone();
        bytes_wrong["bytes"] = json!(6);
        fs::write(&marker_path, serde_json::to_vec(&bytes_wrong).unwrap()).unwrap();
        assert_mismatch_error("published marker bytes mismatch");
        assert_eq!(fs::read(&target_path).unwrap(), baseline_target);
        assert_eq!(fs::read(&ledger_path).unwrap(), baseline_ledger);

        fs::write(&marker_path, serde_json::to_vec(&base_record).unwrap()).unwrap();
        let write_ledger = |value: &Value| {
            fs::write(&ledger_path, serde_json::to_vec(value).unwrap()).unwrap();
        };
        let mut ledger_missing_entry = ledger_json.clone();
        ledger_missing_entry["entries"] = json!([]);
        write_ledger(&ledger_missing_entry);
        assert_mismatch_error("ledger missing matching entry");
        assert_eq!(fs::read(&target_path).unwrap(), baseline_target);

        let mut ledger_duplicate = ledger_json.clone();
        let duplicate_entry = ledger_duplicate["entries"][0].clone();
        ledger_duplicate["entries"]
            .as_array_mut()
            .unwrap()
            .push(duplicate_entry);
        write_ledger(&ledger_duplicate);
        assert_mismatch_error("ledger duplicate path entry");
        assert_eq!(fs::read(&target_path).unwrap(), baseline_target);

        for (label, mutate) in [
            ("ledger wrong format", 0usize),
            ("ledger wrong revision", 1usize),
            ("ledger wrong bytes", 2usize),
            ("ledger wrong sha", 3usize),
            ("ledger extra field", 4usize),
        ] {
            let mut bad = ledger_json.clone();
            match mutate {
                0 => {
                    bad["entries"][0]["format"] = json!("fcpxml");
                    bad["entries"][0]["source"]["format"] = json!("fcpxml");
                }
                1 => bad["entries"][0]["source"]["revision_number"] = json!(2),
                2 => bad["entries"][0]["bytes"] = json!(6),
                3 => bad["entries"][0]["sha256"] = json!("0".repeat(64)),
                _ => bad["entries"][0]["extra"] = json!(true),
            }
            write_ledger(&bad);
            assert_mismatch_error(label);
            assert_eq!(fs::read(&target_path).unwrap(), baseline_target);
        }
        // Another valid entry for a different path (even with the same sha and
        // version) must not break matching this marker's own path.
        let mut ledger_with_other_path = ledger_json.clone();
        let mut other_entry = ledger_with_other_path["entries"][0].clone();
        other_entry["relative_path"] = json!("deliv/b.srt");
        ledger_with_other_path["entries"]
            .as_array_mut()
            .unwrap()
            .push(other_entry);
        write_ledger(&ledger_with_other_path);
        match verify_export_attempt(
            &project_dir,
            &workspace,
            &snapshot,
            TaskExportFormat::Srt,
            Some("deliv/a.srt"),
            false,
            operation_id,
            temp.path(),
        )
        .expect("valid ledger with unrelated same-sha path")
        {
            ExportRecovery::Published(value) => {
                assert_eq!(value["result"]["relative_path"], json!("deliv/a.srt"));
            }
            other => panic!("expected published, got {other:?}"),
        }
        fs::write(&ledger_path, &baseline_ledger).unwrap();

        fs::remove_file(&target_path).unwrap();
        assert_mismatch_error("published target missing");
        assert!(!target_path.exists());
        fs::write(&target_path, &baseline_target).unwrap();

        fs::write(&target_path, b"hello!").unwrap();
        assert_mismatch_error("published target size mismatch");
        assert_eq!(fs::read(&target_path).unwrap(), b"hello!");
        fs::write(&target_path, &baseline_target).unwrap();

        fs::write(&target_path, b"HELLO").unwrap();
        assert_mismatch_error("published target digest mismatch");
        assert_eq!(fs::read(&target_path).unwrap(), b"HELLO");
        fs::write(&target_path, &baseline_target).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            let victim = temp.path().join("target-victim.txt");
            fs::write(&victim, b"hello").unwrap();
            fs::remove_file(&target_path).unwrap();
            symlink(&victim, &target_path).unwrap();
            assert_mismatch_error("published target symlink");
            assert_eq!(fs::read(&victim).unwrap(), b"hello");
            assert!(fs::symlink_metadata(&target_path).unwrap().file_type().is_symlink());
            fs::remove_file(&target_path).unwrap();
            fs::write(&target_path, &baseline_target).unwrap();

            fs::remove_file(&target_path).unwrap();
            fs::create_dir(&target_path).unwrap();
            assert_mismatch_error("published target directory");
            assert!(target_path.is_dir());
            fs::remove_dir(&target_path).unwrap();
            fs::write(&target_path, &baseline_target).unwrap();

            fs::set_permissions(&target_path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_mismatch_error("published target unreadable");
            fs::set_permissions(&target_path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&target_path).unwrap(), baseline_target);
        }
    }

    fn round7_fixture(
        temp: &std::path::Path,
        format: &str,
        relative: &str,
        target_bytes: &[u8],
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        Project,
        Uuid,
        Uuid,
        String,
        String,
        std::path::PathBuf,
        std::path::PathBuf,
        Value,
        Value,
    ) {
        let workspace = temp.join(format!("workspace-{format}"));
        let project_dir = temp.join(format!("project-{format}"));
        let target_path = workspace.join(relative);
        fs::create_dir_all(target_path.parent().unwrap()).unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(&target_path, target_bytes).unwrap();
        let project_id = Uuid::new_v4();
        let revision_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let snapshot: Project = serde_json::from_value(json!({
            "id": project_id,
            "name": "round7-marker-test",
            "created_at": 0,
            "rate": {"num": 25, "den": 1},
            "assets": [],
            "revisions": [{
                "id": revision_id,
                "number": 1,
                "parent": null,
                "actor": "user",
                "turn_id": turn_id,
                "clips": [],
                "rate": {"num": 25, "den": 1},
                "width": 160,
                "height": 90,
                "frames": 50,
                "focus_frame": 0
            }],
            "current": revision_id,
            "turns": [],
            "workspace_dir": workspace.to_string_lossy()
        }))
        .expect("minimal project json");
        let sha = crate::session::publish::sha256_hex(target_bytes);
        let source = if format == "mp4" {
            json!({
                "kind": "preview_copy",
                "revision_id": revision_id,
                "revision_number": 1,
                "preview_state": "playable",
                "reencoded": false,
                "new_version": false,
                "revision_count_unchanged": 1
            })
        } else {
            json!({
                "kind": "revision_export",
                "format": format,
                "revision_id": revision_id,
                "revision_number": 1
            })
        };
        let ledger = json!({
            "version": 2,
            "project_id": project_id,
            "entries": [{
                "relative_path": relative,
                "format": format,
                "source": source,
                "bytes": target_bytes.len(),
                "sha256": sha
            }]
        });
        let ledger_path = project_dir.join("export_ledger.json");
        fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
        let operation_id = format!("op-r7-{format}");
        let marker_path = export_attempt_path(&project_dir, &operation_id).unwrap();
        let marker = json!({
            "version": EXPORT_ATTEMPT_VERSION,
            "operation_id": operation_id,
            "project_id": project_id,
            "relative_path": relative,
            "format": format,
            "revision_id": revision_id,
            "revision_number": 1,
            "overwrite": false,
            "bytes": target_bytes.len(),
            "sha256": sha,
            "state": "published"
        });
        (
            workspace,
            project_dir,
            snapshot,
            project_id,
            revision_id,
            sha,
            operation_id,
            marker_path,
            ledger_path,
            marker,
            ledger,
        )
    }

    #[test]
    fn export_attempt_strict_schema_preparing_and_ledger_file_contract() {
        #[cfg(unix)]
        use std::process::Command;
        let temp = tempfile::tempdir().expect("tempdir");
        let (
            workspace,
            project_dir,
            snapshot,
            project_id,
            revision_id,
            _sha,
            operation_id,
            marker_path,
            ledger_path,
            base_record,
            ledger_json,
        ) = round7_fixture(
            temp.path(),
            "srt",
            "deliv/a.srt",
            b"hello",
        );
        let target_path = workspace.join("deliv/a.srt");
        let baseline_target = fs::read(&target_path).unwrap();
        let baseline_ledger = fs::read(&ledger_path).unwrap();
        let reset_marker = || {
            fs::write(&marker_path, serde_json::to_vec(&base_record).unwrap()).unwrap();
        };
        let reset_ledger = || fs::write(&ledger_path, &baseline_ledger).unwrap();
        reset_marker();
        reset_ledger();
        let verify_base = |overwrite: bool| {
            verify_export_attempt(
                &project_dir,
                &workspace,
                &snapshot,
                TaskExportFormat::Srt,
                Some("deliv/a.srt"),
                overwrite,
                &operation_id,
                temp.path(),
            )
        };
        assert!(matches!(
            verify_base(false).expect("baseline published"),
            ExportRecovery::Published(_)
        ));
        assert_eq!(fs::read(&target_path).unwrap(), baseline_target);
        assert_eq!(fs::read(&ledger_path).unwrap(), baseline_ledger);

        let assert_marker_error = |label: &str, record: &Value, overwrite: bool| {
            fs::write(&marker_path, serde_json::to_vec(record).unwrap()).unwrap();
            let error = verify_base(overwrite).expect_err(label);
            assert!(error.authoritative, "{label}: {error:?}");
            assert!(
                matches!(error.code, ERR_CORRUPT_LEDGER | ERR_STORAGE),
                "{label}: {error:?}"
            );
            assert_eq!(fs::read(&target_path).unwrap(), baseline_target, "{label}");
            assert_eq!(fs::read(&ledger_path).unwrap(), baseline_ledger, "{label}");
        };

        // Published marker exact 11-field schema/type/value/overwrite binding.
        let mut extra = base_record.clone();
        extra["unexpected_extra"] = json!("tamper");
        assert_marker_error("published extra field", &extra, false);
        let mut missing_overwrite = base_record.clone();
        missing_overwrite.as_object_mut().unwrap().remove("overwrite");
        assert_marker_error("published missing overwrite", &missing_overwrite, false);
        let mut flipped_overwrite = base_record.clone();
        flipped_overwrite["overwrite"] = json!(true);
        assert_marker_error("published flipped overwrite", &flipped_overwrite, false);
        let mut overwrite_type = base_record.clone();
        overwrite_type["overwrite"] = json!("false");
        assert_marker_error("published overwrite wrong type", &overwrite_type, false);
        let mut future_version = base_record.clone();
        future_version["version"] = json!(2);
        assert_marker_error("published future version", &future_version, false);
        let mut wrong_state = base_record.clone();
        wrong_state["state"] = json!("completed");
        assert_marker_error("published unknown state", &wrong_state, false);
        let mut uppercase_sha = base_record.clone();
        uppercase_sha["sha256"] = json!(uppercase_sha["sha256"].as_str().unwrap().to_uppercase());
        assert_marker_error("published uppercase sha", &uppercase_sha, false);
        let duplicate_marker = serde_json::to_string(&base_record).unwrap();
        let replaced = duplicate_marker.replace(
            "\"overwrite\":false",
            "\"overwrite\":false,\"overwrite\":false",
        );
        assert_ne!(replaced, duplicate_marker);
        fs::write(&marker_path, replaced).unwrap();
        let error = verify_base(false).expect_err("duplicate marker key");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);
        assert!(error.authoritative);

        // Preparing must pass the exact same field/path/value validation; any
        // malformed preparing marker is a fast authoritative error, not Ambiguous.
        let mut preparing_invalid: Vec<(&str, Value)> = Vec::new();
        let mut push_prep = |label: &'static str, mutate: &dyn Fn(&mut Value)| {
            let mut record = base_record.clone();
            record["state"] = json!("preparing");
            mutate(&mut record);
            preparing_invalid.push((label, record));
        };
        push_prep("preparing traversal", &|r| r["relative_path"] = json!("../escape.srt"));
        push_prep("preparing absolute", &|r| r["relative_path"] = json!("/etc/passwd"));
        push_prep("preparing empty path", &|r| r["relative_path"] = json!(""));
        push_prep("preparing path mismatch", &|r| r["relative_path"] = json!("deliv/other.srt"));
        push_prep("preparing missing revision_id", &|r| {
            r.as_object_mut().unwrap().remove("revision_id");
        });
        push_prep("preparing missing revision_number", &|r| {
            r.as_object_mut().unwrap().remove("revision_number");
        });
        push_prep("preparing missing overwrite", &|r| {
            r.as_object_mut().unwrap().remove("overwrite");
        });
        push_prep("preparing missing bytes", &|r| {
            r.as_object_mut().unwrap().remove("bytes");
        });
        push_prep("preparing missing sha", &|r| {
            r.as_object_mut().unwrap().remove("sha256");
        });
        push_prep("preparing extra field", &|r| r["unexpected_extra"] = json!(true));
        push_prep("preparing future version", &|r| r["version"] = json!(2));
        push_prep("preparing future state", &|r| r["state"] = json!("future_state"));
        push_prep("preparing wrong operation", &|r| r["operation_id"] = json!("other-op"));
        push_prep("preparing wrong project", &|r| {
            r["project_id"] = json!(Uuid::new_v4().to_string());
        });
        push_prep("preparing wrong format", &|r| r["format"] = json!("fcpxml"));
        push_prep("preparing invalid uuid", &|r| r["revision_id"] = json!("not-a-uuid"));
        push_prep("preparing noncanonical uuid", &|r| {
            r["revision_id"] = json!(Uuid::new_v4().simple().to_string());
        });
        push_prep("preparing missing revision", &|r| {
            r["revision_id"] = json!(Uuid::new_v4().to_string());
        });
        push_prep("preparing revision mismatch", &|r| r["revision_number"] = json!(2));
        push_prep("preparing bytes string", &|r| r["bytes"] = json!("5"));
        push_prep("preparing bytes negative", &|r| r["bytes"] = json!(-1));
        push_prep("preparing sha short", &|r| r["sha256"] = json!("0".repeat(63)));
        push_prep("preparing sha nonhex", &|r| r["sha256"] = json!("z".repeat(64)));
        push_prep("preparing sha uppercase", &|r| {
            r["sha256"] = json!(r["sha256"].as_str().unwrap().to_uppercase());
        });
        push_prep("preparing overwrite wrong type", &|r| r["overwrite"] = json!(0));
        for (label, record) in preparing_invalid {
            assert_marker_error(label, &record, false);
        }
        let mut duplicate_preparing = base_record.clone();
        duplicate_preparing["state"] = json!("preparing");
        let mut duplicate_preparing_text = serde_json::to_string(&duplicate_preparing).unwrap();
        let replaced = duplicate_preparing_text.replace(
            "\"overwrite\":false",
            "\"overwrite\":false,\"overwrite\":false",
        );
        assert_ne!(replaced, duplicate_preparing_text);
        duplicate_preparing_text = replaced;
        fs::write(&marker_path, duplicate_preparing_text).unwrap();
        let error = verify_base(false).expect_err("duplicate preparing key");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);
        assert!(error.authoritative);
        assert_eq!(fs::read(&target_path).unwrap(), baseline_target);
        assert_eq!(fs::read(&ledger_path).unwrap(), baseline_ledger);

        reset_marker();
        let mut valid_preparing = base_record.clone();
        valid_preparing["state"] = json!("preparing");
        fs::write(&marker_path, serde_json::to_vec(&valid_preparing).unwrap()).unwrap();
        assert!(matches!(
            verify_base(false).expect("valid preparing"),
            ExportRecovery::Ambiguous
        ));

        // Ledger top-level/entry exact schema and strict duplicate-key parsing.
        reset_marker();
        let assert_ledger_value_error = |label: &str, ledger: &Value| {
            fs::write(&ledger_path, serde_json::to_vec(ledger).unwrap()).unwrap();
            let error = verify_base(false).expect_err(label);
            assert!(error.authoritative, "{label}: {error:?}");
            assert_eq!(error.code, ERR_CORRUPT_LEDGER, "{label}: {error:?}");
            assert_eq!(fs::read(&target_path).unwrap(), baseline_target, "{label}");
        };
        let mut ledger_extra = ledger_json.clone();
        ledger_extra["unexpected_extra"] = json!(true);
        assert_ledger_value_error("ledger extra top field", &ledger_extra);
        let mut ledger_missing_project = ledger_json.clone();
        ledger_missing_project.as_object_mut().unwrap().remove("project_id");
        assert_ledger_value_error("ledger missing project", &ledger_missing_project);
        let mut ledger_future_version = ledger_json.clone();
        ledger_future_version["version"] = json!(3);
        assert_ledger_value_error("ledger future version", &ledger_future_version);
        let mut ledger_entries_type = ledger_json.clone();
        ledger_entries_type["entries"] = json!({});
        assert_ledger_value_error("ledger entries wrong type", &ledger_entries_type);
        let mut ledger_simple_project = ledger_json.clone();
        ledger_simple_project["project_id"] =
            json!(Uuid::parse_str(&project_id.to_string()).unwrap().simple().to_string());
        assert_ledger_value_error("ledger noncanonical project", &ledger_simple_project);
        let mut ledger_source_extra = ledger_json.clone();
        ledger_source_extra["entries"][0]["source"]["extra"] = json!(true);
        assert_ledger_value_error("ledger source extra", &ledger_source_extra);
        let mut ledger_source_missing = ledger_json.clone();
        ledger_source_missing["entries"][0]["source"]
            .as_object_mut()
            .unwrap()
            .remove("kind");
        assert_ledger_value_error("ledger source missing", &ledger_source_missing);
        let mut ledger_source_uuid = ledger_json.clone();
        ledger_source_uuid["entries"][0]["source"]["revision_id"] =
            json!(revision_id.simple().to_string());
        assert_ledger_value_error("ledger source noncanonical revision", &ledger_source_uuid);
        let mut ledger_sha_upper = ledger_json.clone();
        ledger_sha_upper["entries"][0]["sha256"] = json!(
            ledger_sha_upper["entries"][0]["sha256"].as_str().unwrap().to_uppercase()
        );
        assert_ledger_value_error("ledger uppercase sha", &ledger_sha_upper);
        let mut ledger_bytes_string = ledger_json.clone();
        ledger_bytes_string["entries"][0]["bytes"] = json!("5");
        assert_ledger_value_error("ledger bytes wrong type", &ledger_bytes_string);
        let ledger_text = String::from_utf8(baseline_ledger.clone()).unwrap();
        let duplicate_ledger = ledger_text.replace(
            "\"version\":2",
            "\"version\":2,\"version\":2",
        );
        assert_ne!(duplicate_ledger, ledger_text);
        fs::write(&ledger_path, duplicate_ledger).unwrap();
        let error = verify_base(false).expect_err("duplicate ledger key");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);
        assert!(error.authoritative);
        reset_ledger();

        // Ledger file path safety: symlink/FIFO/directory/oversize/unreadable/
        // malformed must fail closed without following, blocking, OOM or edits.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _, symlink};
            let victim = temp.path().join("ledger-victim.json");
            fs::rename(&ledger_path, &victim).unwrap();
            symlink(&victim, &ledger_path).unwrap();
            let error = verify_base(false).expect_err("valid ledger symlink");
            assert!(error.authoritative);
            assert_eq!(error.code, ERR_CORRUPT_LEDGER);
            assert_eq!(fs::read(&victim).unwrap(), baseline_ledger);
            assert!(fs::symlink_metadata(&ledger_path).unwrap().file_type().is_symlink());
            fs::remove_file(&ledger_path).unwrap();
            fs::rename(&victim, &ledger_path).unwrap();

            let dangling = temp.path().join("dangling-ledger.json");
            fs::rename(&ledger_path, &victim).unwrap();
            symlink(&dangling, &ledger_path).unwrap();
            let error = verify_base(false).expect_err("dangling ledger symlink");
            assert_eq!(error.code, ERR_CORRUPT_LEDGER);
            fs::remove_file(&ledger_path).unwrap();
            fs::rename(&victim, &ledger_path).unwrap();

            fs::rename(&ledger_path, &victim).unwrap();
            fs::create_dir(&ledger_path).unwrap();
            let error = verify_base(false).expect_err("directory ledger");
            assert_eq!(error.code, ERR_CORRUPT_LEDGER);
            assert!(ledger_path.is_dir());
            fs::remove_dir(&ledger_path).unwrap();
            fs::rename(&victim, &ledger_path).unwrap();

            let fifo_path = temp.path().join("ledger-fifo");
            if Command::new("mkfifo").arg(&fifo_path).status().is_ok_and(|s| s.success()) {
                fs::rename(&ledger_path, &victim).unwrap();
                fs::rename(&fifo_path, &ledger_path).unwrap();
                assert!(fs::symlink_metadata(&ledger_path).unwrap().file_type().is_fifo());
                let error = verify_base(false).expect_err("fifo ledger");
                assert_eq!(error.code, ERR_CORRUPT_LEDGER);
                fs::remove_file(&ledger_path).unwrap();
                fs::rename(&victim, &ledger_path).unwrap();
            }

            let oversize = vec![b' '; (MAX_EXPORT_LEDGER_BYTES + 1) as usize];
            fs::write(&ledger_path, &oversize).unwrap();
            let error = verify_base(false).expect_err("oversize ledger");
            assert_eq!(error.code, ERR_CORRUPT_LEDGER);
            assert_eq!(fs::metadata(&ledger_path).unwrap().len(), MAX_EXPORT_LEDGER_BYTES + 1);
            reset_ledger();

            fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o000)).unwrap();
            let error = verify_base(false).expect_err("unreadable ledger");
            assert_eq!(error.code, ERR_STORAGE);
            fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&ledger_path).unwrap(), baseline_ledger);
        }
        fs::write(&ledger_path, b"\xff\xfe").unwrap();
        let error = verify_base(false).expect_err("non-utf8 ledger");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);
        fs::write(&ledger_path, b"{").unwrap();
        let error = verify_base(false).expect_err("truncated ledger");
        assert_eq!(error.code, ERR_CORRUPT_LEDGER);
        reset_ledger();
        assert!(matches!(
            verify_base(false).expect("restored ledger"),
            ExportRecovery::Published(_)
        ));

        // Cleanup accepts only canonical hyphenated UUID own namespaces and
        // skips nonregular, noncanonical and oversize entries.
        #[cfg(unix)]
        {
            let stale_simple = project_dir
                .join(format!(".export-attempt-{}.json", Uuid::new_v4().simple()));
            let stale_braced = project_dir
                .join(format!(".export-attempt-{{{}}}.json", Uuid::new_v4()));
            let stale_big = project_dir
                .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
            let stale_own = project_dir
                .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
            fs::write(&stale_simple, b"simple").unwrap();
            fs::write(&stale_braced, b"braced").unwrap();
            fs::write(&stale_big, vec![b'x'; (MAX_EXPORT_ATTEMPT_MARKER_BYTES + 1) as usize]).unwrap();
            fs::write(&stale_own, b"own").unwrap();
            for path in [&stale_simple, &stale_braced, &stale_big, &stale_own] {
                age_export_marker(path);
            }
            cleanup_stale_export_attempts(&project_dir);
            assert!(stale_simple.exists(), "simple UUID name must be preserved");
            assert!(stale_braced.exists(), "braced UUID name must be preserved");
            assert!(stale_big.exists(), "oversize stale marker is skipped safely");
            assert!(!stale_own.exists(), "canonical own stale marker removed");
            let _ = fs::remove_file(&stale_simple);
            let _ = fs::remove_file(&stale_braced);
            let _ = fs::remove_file(&stale_big);
        }
    }

    #[test]
    fn export_mp4_recovery_ledger_source_schema_is_strict() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (
            workspace,
            project_dir,
            snapshot,
            _project_id,
            _revision_id,
            _sha,
            operation_id,
            marker_path,
            ledger_path,
            base_marker,
            base_ledger,
        ) = round7_fixture(temp.path(), "mp4", "deliv/out.mp4", b"mp4-bytes");
        let baseline_ledger = fs::read(&ledger_path).unwrap();
        let baseline_target = fs::read(workspace.join("deliv/out.mp4")).unwrap();
        fs::write(&marker_path, serde_json::to_vec(&base_marker).unwrap()).unwrap();
        let verify = || {
            verify_export_attempt(
                &project_dir,
                &workspace,
                &snapshot,
                TaskExportFormat::Mp4,
                Some("deliv/out.mp4"),
                false,
                &operation_id,
                temp.path(),
            )
        };
        match verify().expect("valid mp4 recovery") {
            ExportRecovery::Published(value) => {
                assert_eq!(value["result"]["format"], json!("mp4"));
                assert_eq!(value["result"]["source"]["kind"], json!("preview_copy"));
                assert_eq!(value["result"]["source"]["revision_count_unchanged"], json!(1));
            }
            other => panic!("expected published mp4, got {other:?}"),
        }
        let assert_bad_ledger = |label: &str, ledger: &Value| {
            fs::write(&ledger_path, serde_json::to_vec(ledger).unwrap()).unwrap();
            let error = verify().expect_err(label);
            assert_eq!(error.code, ERR_CORRUPT_LEDGER, "{label}: {error:?}");
            assert!(error.authoritative, "{label}");
            assert_eq!(fs::read(workspace.join("deliv/out.mp4")).unwrap(), baseline_target);
            fs::write(&ledger_path, &baseline_ledger).unwrap();
        };
        let mut extra = base_ledger.clone();
        extra["entries"][0]["source"]["extra"] = json!(true);
        assert_bad_ledger("mp4 source extra", &extra);
        let mut missing = base_ledger.clone();
        missing["entries"][0]["source"]
            .as_object_mut()
            .unwrap()
            .remove("preview_state");
        assert_bad_ledger("mp4 source missing preview_state", &missing);
        let mut reencoded = base_ledger.clone();
        reencoded["entries"][0]["source"]["reencoded"] = json!(true);
        assert_bad_ledger("mp4 source reencoded true", &reencoded);
        let mut new_version = base_ledger.clone();
        new_version["entries"][0]["source"]["new_version"] = json!(true);
        assert_bad_ledger("mp4 source new_version true", &new_version);
        let mut count_upper = base_ledger.clone();
        count_upper["entries"][0]["source"]["revision_count_unchanged"] = json!(2);
        assert_bad_ledger("mp4 source count above snapshot revisions", &count_upper);
        let mut count_lower = base_ledger.clone();
        count_lower["entries"][0]["source"]["revision_count_unchanged"] = json!(0);
        assert_bad_ledger("mp4 source count below revision", &count_lower);
        let mut state = base_ledger.clone();
        state["entries"][0]["source"]["preview_state"] = json!("failed");
        assert_bad_ledger("mp4 source preview_state invalid", &state);
        let mut wrong_format = base_ledger.clone();
        wrong_format["entries"][0]["format"] = json!("srt");
        assert_bad_ledger("mp4 entry format mismatch", &wrong_format);
        fs::write(&ledger_path, &baseline_ledger).unwrap();
        assert!(matches!(verify().expect("valid mp4 after tamper"), ExportRecovery::Published(_)));
    }

    #[test]
    fn cleanup_preserves_marker_refreshed_in_place_after_age_check() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(format!(".export-attempt-{}.json", Uuid::new_v4()));
        fs::write(&path, b"old").unwrap();
        age_export_marker(&path);
        let file = open_preview_no_follow(&path).unwrap();
        let stale = export_marker_file_identity(&file.metadata().unwrap()).unwrap();
        fs::write(&path, b"new").unwrap();
        assert!(!remove_stale_export_attempt_if_same_identity(&path, stale));
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn cleanup_skips_noncanonical_uuid_names_and_oversize_regular_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project_dir = temp.path();
        let victim = temp.path().join("victim.txt");
        fs::write(&victim, b"victim").unwrap();
        let canonical = project_dir
            .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
        let tmp_canonical = project_dir
            .join(format!(".export-attempt-tmp-{}", Uuid::new_v4()));
        let simple = project_dir
            .join(format!(".export-attempt-{}.json", Uuid::new_v4().simple()));
        let braced = project_dir
            .join(format!(".export-attempt-{{{}}}.json", Uuid::new_v4()));
        let non_uuid_tmp = project_dir.join(".export-attempt-tmp-user");
        let stale_big = project_dir
            .join(format!(".export-attempt-{}.json", Uuid::new_v4()));
        fs::write(&canonical, b"old").unwrap();
        fs::write(&tmp_canonical, b"old-tmp").unwrap();
        fs::write(&simple, b"simple").unwrap();
        fs::write(&braced, b"braced").unwrap();
        fs::write(&non_uuid_tmp, b"user").unwrap();
        fs::write(&stale_big, vec![b'x'; (MAX_EXPORT_ATTEMPT_MARKER_BYTES + 1) as usize]).unwrap();
        for path in [&canonical, &tmp_canonical, &simple, &braced, &non_uuid_tmp, &stale_big] {
            age_export_marker(path);
        }
        cleanup_stale_export_attempts(project_dir);
        assert!(!canonical.exists());
        assert!(!tmp_canonical.exists());
        assert!(simple.exists());
        assert!(braced.exists());
        assert!(non_uuid_tmp.exists());
        assert!(stale_big.exists());
        assert_eq!(fs::read(&victim).unwrap(), b"victim");
    }

}
