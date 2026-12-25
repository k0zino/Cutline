//! Standalone project location and `inspect` application operations (T09-A).
//!
//! These operations run in a fresh CLI process with an explicit workspace
//! folder and data directory. They never read `CUTLINE_URL`,
//! `CUTLINE_INTERNAL_TOKEN`, `CUTLINE_PROJECT_ID`, start an HTTP server, or
//! depend on an active Pi turn. The existing Pi session-token checks in
//! `src/api.rs` remain untouched.
//!
//! ## Data directory resolution
//!
//! 1. Explicit `--data <dir>` (non-blank; expanded with [`expand_cli_path`],
//!    which preserves leading/trailing spaces and only expands `~` / `~/` /
//!    `~\` prefixes and relative paths against the current working directory).
//! 2. Non-empty `CUTLINE_DATA` environment variable (raw path, same as
//!    `main.rs`; an empty value means unset, a whitespace-only value is
//!    rejected with `invalid_arguments` instead of creating a blank directory).
//! 3. Default `data` relative to the current working directory (the
//!    non-desktop server default in `main.rs`).
//!
//! `Locate` and `inspect` do not create the data directory when it (or its
//! `projects/` subdirectory) does not exist; they return `project_not_found`
//! without touching disk. `open` creates the data directory through
//! `Store::open_quiet` only after the workspace directory has been authorized.
//!
//! ## Workspace directory authorization
//!
//! `<folder>` is mandatory and blank input (`trim().is_empty()`) is rejected
//! (never falls back to the current directory or home). A non-blank argument is
//! expanded with [`expand_cli_path`] so genuine leading/trailing spaces in a
//! directory name are preserved; it then goes through canonicalization and
//! `workspace_sync::validate_workspace_dir`. Rejected cases share the stable
//! error code `unauthorized_directory`:
//!
//! - path missing / cannot be canonicalized / cannot be accessed;
//! - path is a regular file, not a directory;
//! - filesystem root;
//! - the data directory itself or any descendant after symlink
//!   canonicalization (including relative paths and symlinks that resolve
//!   inside the data directory);
//! - any other rule enforced by `validate_workspace_dir`.
//!
//! The returned `workspace_dir` is always the canonical path. Relative input
//! paths are expanded against the current working directory, and `~` follows
//! `platform::home_dir`. Binding lookup uses `Store::find_by_workspace_dir`
//! with that canonical path, matching the canonical `workspace_dir` written by
//! the API and `bind_startup_workspace`.
//!
//! ## Open/create semantics
//!
//! `open_project` reuses an existing binding (syncing with `bind_dir = None`
//! so an unchanged empty directory does not rewrite `project.json`). Otherwise
//! it creates a project named from the folder's basename, binds it with
//! `sync_workspace_locked(..., Some(workspace_dir))`, and reports
//! `created = true`. `locate_project` and `inspect_project_at` never create a
//! project, never scan/sync, and never create the data directory.
//!
//! ## Store lock and quiet-open caveat
//!
//! Every command opens `Store::open_quiet`, which takes the exclusive `.lock`
//! file in the data directory (and may create it / recover an interrupted
//! `running` turn exactly like `Store::open`) but suppresses sibling-project
//! warnings so CLI stdout/stderr stay pure JSON. While another Cutline process
//! (for example a running desktop server) holds that lock, CLI commands fail
//! with `store_locked`. Sharing a live server with the CLI requires the
//! cross-process transport planned for T07-B/T09-B; this module does not claim
//! concurrent desktop access.

use std::{
    env,
    path::{Path, PathBuf},
};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    application::{
        ApplicationError,
        inspect::{self, InspectProjectContent, InspectProjectRequest, ProjectContext},
    },
    media::Engines,
    platform,
    project::Project,
    store::{STORE_LOCKED_CONTEXT, Store},
    workspace_sync,
};

pub const ERR_INVALID_ARGUMENTS: &str = "invalid_arguments";
pub const ERR_UNAUTHORIZED_DIRECTORY: &str = "unauthorized_directory";
pub const ERR_PROJECT_NOT_FOUND: &str = "project_not_found";
pub const ERR_PROJECT_MISMATCH: &str = "project_mismatch";
pub const ERR_STORE_LOCKED: &str = "store_locked";
pub const ERR_STORE_OPEN: &str = "store_open";
pub const ERR_WORKSPACE_SYNC: &str = "workspace_sync";
pub const ERR_WORKSPACE_BUSY: &str = "workspace_busy";
pub const ERR_INTERNAL: &str = "internal";

/// Stable summary of a project's current revision (`null` when no revision exists).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevisionSummary {
    pub id: Uuid,
    pub number: usize,
}

/// Stable project summary shared by open/locate/inspect and the future MCP layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectSummary {
    pub id: Uuid,
    pub name: String,
    pub workspace_dir: PathBuf,
    pub version_count: usize,
    pub current_revision: Option<RevisionSummary>,
    /// Present only for `project.open` (`true` when the project was created).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
}

impl ProjectSummary {
    pub fn from_project(project: &Project, workspace_dir: &Path, created: Option<bool>) -> Self {
        let current_revision = project.current().map(|revision| RevisionSummary {
            id: revision.id,
            number: revision.number,
        });
        Self {
            id: project.id,
            name: project.name.clone(),
            workspace_dir: workspace_dir.to_path_buf(),
            version_count: project.revisions.len(),
            current_revision,
            created,
        }
    }
}

/// Result of locating an already-bound project without scanning or creating anything.
#[derive(Debug, Clone)]
pub struct ProjectLocation {
    pub project: ProjectSummary,
    pub data_dir: PathBuf,
}

/// Result of opening (locating or creating + binding) an explicit workspace folder.
#[derive(Debug, Clone)]
pub struct OpenOutcome {
    pub project: ProjectSummary,
    pub data_dir: PathBuf,
}

/// CLI-facing options for the read-only inspect operation.
#[derive(Debug, Clone, Default)]
pub struct InspectOptions {
    pub compact: bool,
    /// Only `"json"` is supported when provided (matches `inspect_project`'s `detail`).
    pub detail: Option<String>,
    /// Optional expected project id; mismatch fails with `project_mismatch`.
    pub expected_project: Option<Uuid>,
}

/// Result of executing the read-only inspect application operation.
#[derive(Debug, Clone)]
pub struct InspectOutcome {
    pub project: ProjectSummary,
    pub data_dir: PathBuf,
    pub summary: String,
    pub content: InspectProjectContent,
}

fn invalid_arguments(message: impl Into<String>) -> ApplicationError {
    ApplicationError::new(ERR_INVALID_ARGUMENTS, message)
}

fn project_not_found() -> ApplicationError {
    ApplicationError::new(ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目")
}

fn unauthorized(message: impl Into<String>) -> ApplicationError {
    ApplicationError::new(ERR_UNAUTHORIZED_DIRECTORY, message)
}

/// Expand a CLI path while preserving the original argument bytes.
///
/// Unlike `workspace_sync::expand_user_path` (which trims leading/trailing
/// whitespace), this keeps the raw path so real directories such as `padded `
/// are not silently rewritten to `padded`. Only these rules apply:
/// - exact `~` -> home directory (when known);
/// - raw prefix `~/` or `~\` -> home joined with the untouched remainder;
/// - relative path -> current working directory joined with the untouched path;
/// - absolute path -> used as-is.
///
/// Callers remain responsible for rejecting blank input via `trim().is_empty()`.
pub fn expand_cli_path(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = platform::home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = platform::home_dir()
    {
        return home.join(rest);
    }
    let path = PathBuf::from(raw);
    if path.is_relative()
        && let Ok(cwd) = env::current_dir()
    {
        return cwd.join(path);
    }
    path
}

/// Resolve the data directory for a CLI invocation (see module docs for precedence).
pub fn resolve_data_dir(explicit: Option<&str>) -> Result<PathBuf, ApplicationError> {
    if let Some(raw) = explicit {
        if raw.trim().is_empty() {
            return Err(invalid_arguments("--data 参数值不能为空"));
        }
        return Ok(expand_cli_path(raw));
    }
    if let Some(value) = env::var_os("CUTLINE_DATA").filter(|value| !value.is_empty()) {
        if value.to_str().is_some_and(|text| text.trim().is_empty()) {
            return Err(invalid_arguments("CUTLINE_DATA 不能只包含空白字符"));
        }
        return Ok(PathBuf::from(value));
    }
    Ok(PathBuf::from("data"))
}

/// Authorize an explicitly supplied workspace folder and return its canonical path.
///
/// The folder argument must be non-blank. The rules mirror
/// `workspace_sync::validate_workspace_dir`, with stable error messages and the
/// single error code `unauthorized_directory` for every rejected path.
pub fn authorize_workspace_dir(folder_raw: &str, data_dir: &Path) -> Result<PathBuf, ApplicationError> {
    if folder_raw.trim().is_empty() {
        return Err(invalid_arguments("缺少工作区目录参数"));
    }
    let expanded = expand_cli_path(folder_raw);
    let canon = workspace_sync::clean_canonical_path(&expanded)
        .map_err(|_| unauthorized("工作区目录不存在或无法访问"))?;
    if !canon.is_dir() {
        return Err(unauthorized("工作区目录不是文件夹"));
    }
    if canon.parent().is_none() {
        return Err(unauthorized("不能将磁盘根目录设为剪辑工作区"));
    }
    if let Ok(canon_data) = workspace_sync::clean_canonical_path(data_dir)
        && canon.starts_with(&canon_data)
    {
        return Err(unauthorized("不能将 Cutline 数据目录或其子目录设为剪辑工作区"));
    }
    // Re-run the existing shared validator so CLI rules cannot drift from API/startup rules.
    workspace_sync::validate_workspace_dir(&expanded, data_dir)
        .map_err(|_| unauthorized("工作区目录未获授权"))?;
    Ok(canon)
}

fn is_store_lock_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.to_string().contains(STORE_LOCKED_CONTEXT))
}

fn open_store(data_dir: &Path) -> Result<Store, ApplicationError> {
    Store::open_quiet(data_dir).map_err(|error| {
        if is_store_lock_error(&error) {
            ApplicationError::new(ERR_STORE_LOCKED, "Cutline 数据目录正被另一个进程使用")
        } else {
            ApplicationError::new(ERR_STORE_OPEN, "无法打开 Cutline 数据目录")
        }
    })
}

/// Open an existing data directory for read-only operations without creating it.
fn open_existing_store(data_dir: &Path) -> Result<Store, ApplicationError> {
    if !data_dir.exists() {
        return Err(project_not_found());
    }
    if !data_dir.is_dir() {
        return Err(ApplicationError::new(ERR_STORE_OPEN, "无法打开 Cutline 数据目录"));
    }
    if !data_dir.join("projects").is_dir() {
        return Err(project_not_found());
    }
    open_store(data_dir)
}

fn workspace_title(workspace_dir: &Path) -> String {
    workspace_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
        .unwrap_or_default()
}

/// Locate an existing project bound to the canonical workspace folder.
///
/// Never creates a project, never scans or syncs workspace files, and returns
/// `project_not_found` when the folder is unbound or the data directory has no
/// projects yet.
pub async fn locate_project(
    folder_raw: &str,
    data_dir: &Path,
) -> Result<ProjectLocation, ApplicationError> {
    let workspace_dir = authorize_workspace_dir(folder_raw, data_dir)?;
    let store = open_existing_store(data_dir)?;
    let workspace = store
        .find_by_workspace_dir(&workspace_dir)
        .await
        .ok_or_else(project_not_found)?;
    let snapshot = workspace.snapshot().await;
    let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
    Ok(ProjectLocation {
        project,
        data_dir: store.data_dir().to_path_buf(),
    })
}

/// Open or create a project bound to the explicit workspace folder.
///
/// Semantics match `bind_startup_workspace` / the API create with `workspace_dir`:
/// an existing binding is reused and synced without re-binding; a new project is
/// created, bound to the canonical folder, and scanned. An empty folder yields
/// an empty project (no assets, no revisions) and no FFmpeg/network calls.
pub async fn open_project(folder_raw: &str, data_dir: &Path) -> Result<OpenOutcome, ApplicationError> {
    let workspace_dir = authorize_workspace_dir(folder_raw, data_dir)?;
    let store = open_store(data_dir)?;

    let (workspace, created) = if let Some(existing) = store.find_by_workspace_dir(&workspace_dir).await {
        (existing, false)
    } else {
        let title = workspace_title(&workspace_dir);
        let project = store.create(title).await.map_err(|_| {
            ApplicationError::new(ERR_STORE_OPEN, "无法在 Cutline 数据目录中创建项目")
        })?;
        let workspace = store.get(project.id).await.ok_or_else(|| {
            ApplicationError::new(ERR_STORE_OPEN, "创建项目后无法读取项目")
        })?;
        (workspace, true)
    };

    let guard = workspace
        .acquire()
        .map_err(|_| ApplicationError::new(ERR_WORKSPACE_BUSY, "当前项目正在执行其他写入"))?;
    // Existing bindings pass `None` so an unchanged empty workspace does not rewrite project.json.
    let bind = if created { Some(workspace_dir.clone()) } else { None };
    let engines = Engines::from_env();
    workspace_sync::sync_workspace_locked(&engines, &workspace, store.data_dir(), bind)
        .await
        .map_err(|_| ApplicationError::new(ERR_WORKSPACE_SYNC, "同步工作区目录失败"))?;
    drop(guard);

    let snapshot = workspace.snapshot().await;
    let project = ProjectSummary::from_project(&snapshot, &workspace_dir, Some(created));
    Ok(OpenOutcome {
        project,
        data_dir: store.data_dir().to_path_buf(),
    })
}

/// Run the read-only `inspect_project` application operation from a CLI-style request.
///
/// Does not write the project, revisions, or turns and never creates a revision.
/// `expected_project` is checked against the located project before constructing
/// the inspect result; mismatch returns `project_mismatch` without exposing ids.
pub async fn inspect_project_at(
    folder_raw: &str,
    data_dir: &Path,
    options: &InspectOptions,
) -> Result<InspectOutcome, ApplicationError> {
    if let Some(detail) = &options.detail
        && detail != "json"
    {
        return Err(invalid_arguments("inspect 仅支持 detail=json"));
    }
    let workspace_dir = authorize_workspace_dir(folder_raw, data_dir)?;
    let store = open_existing_store(data_dir)?;
    let workspace = store
        .find_by_workspace_dir(&workspace_dir)
        .await
        .ok_or_else(project_not_found)?;
    let snapshot = workspace.snapshot().await;
    if let Some(expected) = options.expected_project
        && expected != snapshot.id
    {
        return Err(ApplicationError::new(ERR_PROJECT_MISMATCH, "项目与定位到的工作区不匹配"));
    }
    let request = InspectProjectRequest {
        compact: options.compact,
        detail: options.detail.clone(),
    };
    let result = inspect::inspect_project(ProjectContext::new(&workspace, &snapshot), &request);
    let project = ProjectSummary::from_project(&snapshot, &workspace_dir, None);
    Ok(InspectOutcome {
        project,
        data_dir: store.data_dir().to_path_buf(),
        summary: result.summary,
        content: result.content,
    })
}

/// List summaries of projects that are bound to a workspace directory.
///
/// Returns an empty list without creating the data directory when nothing has
/// been opened yet. Provided for reuse by the future stdio MCP / task layer.
pub async fn list_projects(data_dir: &Path) -> Result<Vec<ProjectSummary>, ApplicationError> {
    if !data_dir.exists() {
        return Ok(Vec::new());
    }
    if !data_dir.is_dir() {
        return Err(ApplicationError::new(ERR_STORE_OPEN, "无法打开 Cutline 数据目录"));
    }
    if !data_dir.join("projects").is_dir() {
        return Ok(Vec::new());
    }
    let store = open_store(data_dir)?;
    let entries = store.list().await;
    let mut projects = Vec::new();
    for entry in entries {
        let value = serde_json::to_value(&entry)
            .map_err(|_| ApplicationError::new(ERR_INTERNAL, "无法读取项目列表"))?;
        let Some(id) = value
            .get("id")
            .and_then(|id| id.as_str())
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            continue;
        };
        let Some(workspace) = store.get(id).await else {
            continue;
        };
        let project = workspace.snapshot().await;
        if let Some(workspace_dir) = project.workspace_dir.clone() {
            projects.push(ProjectSummary::from_project(&project, &workspace_dir, None));
        }
    }
    Ok(projects)
}
