//! Workspace export path authorization, target selection and staged publish.
//!
//! The work is split into three phases so a rejected request never creates a
//! directory, temporary file or partial artifact:
//!
//! 1. [`ExportPlan::prepare`] validates the relative path, rejects `..` / root
//!    prefixes / symlinks in every existing parent, checks the nearest existing
//!    parent and the target leaf without creating anything, and (for explicit
//!    overwrite) verifies that the target is an allowed delivery file rather
//!    than bound source media, its alias, project data or a non-regular entry.
//! 2. [`ExportPlan::create_missing_dirs`] creates only the missing parent
//!    components *after* rendering/preview staging has succeeded, re-checking
//!    each component and the canonical containment under the authorized
//!    workspace root (never the Cutline data directory). A drop guard removes
//!    only directories created by this call if the later publish fails.
//! 3. [`ExportPlan::publish_bytes`] / [`ExportPlan::publish_file`] reuse the
//!    shared same-directory `ArtifactPublisher` (private staging file,
//!    `sync_all`, read-back SHA-256 verification, atomic rename, busy/read-only
//!    handling) and then verify the final regular file is still inside the
//!    authorized workspace.
//! 4. After a successful publish, an independent per-project export ledger
//!    (`export_ledger.json` under the project data directory, never
//!    `project.json` or the workspace) records relative path, format/source,
//!    byte length and SHA-256. Explicit overwrite is allowed only when the
//!    current regular target still matches that recorded identity/digest;
//!    corrupt/malformed ledgers fail closed (`corrupt_ledger`) leaving the
//!    original ledger file untouched.
//!
//! Trust boundaries: the workspace directory is authorized by the host via
//! the bound project/`folder` argument plus `validate_workspace_dir`; the data
//! directory is fixed by server startup. File contents are never overwritten
//! through symlinks, hard links to protected media, or special files. The
//! remaining local-write trust boundary is another process racing path
//! replacement between checks and rename (the published staging file itself is
//! verified and renamed atomically).

use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    io::{Read as _, Write as _},
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    application::locate::ERR_INVALID_ARGUMENTS,
    project::Project,
    session::publish::{ArtifactPublisher, PublishError, PublishOptions},
    store::Workspace,
};

use super::{
    ERR_ACTION_FAILED, ERR_CORRUPT_LEDGER, ERR_INTERNAL, ERR_OUTPUT_EXISTS,
    ERR_UNAUTHORIZED_PATH, ToolError,
};

fn unauthorized(message: impl Into<String>) -> ToolError {
    ToolError::new(ERR_UNAUTHORIZED_PATH, message)
}

fn action_failed(message: impl Into<String>) -> ToolError {
    ToolError::new(ERR_ACTION_FAILED, message)
}

/// Single-file exports and package directories must use the same path rules.
pub(super) fn export_components(raw: &str) -> Result<Vec<OsString>, ToolError> {
    if raw.trim().is_empty() {
        return Err(ToolError::new(ERR_INVALID_ARGUMENTS, "export.path 不能为空"));
    }
    if raw.contains('\0') {
        return Err(unauthorized("导出路径包含非法字符"));
    }
    #[cfg(not(windows))]
    if raw.contains('\\') {
        return Err(unauthorized(
            "导出路径在 Unix 平台上不能包含反斜杠；反斜杠是普通文件名字符，不能当作分隔符归一化",
        ));
    }
    let relative = Path::new(raw);
    if relative.is_absolute() {
        return Err(unauthorized("导出路径必须是工作区内的相对路径"));
    }
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                #[cfg(windows)]
                {
                    let text = name.to_string_lossy();
                    if text.ends_with([' ', '.']) || text.contains(':') {
                        return Err(unauthorized("Windows 导出路径不能包含冒号或以空格、点结尾的文件名"));
                    }
                }
                components.push(name.to_os_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(unauthorized("路径不能包含父目录或根前缀"));
            }
        }
    }
    Ok(components)
}

const EXPORT_LEDGER_FILE: &str = "export_ledger.json";
const EXPORT_LEDGER_VERSION: u32 = 2;
const MAX_EXPORT_LEDGER_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct ExportLedgerFile {
    version: u32,
    project_id: Uuid,
    entries: Vec<ExportLedgerEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct ExportLedgerEntry {
    relative_path: String,
    format: String,
    source: Value,
    bytes: u64,
    sha256: String,
}

fn corrupt_ledger_error(reason: &str) -> ToolError {
    ToolError::new(
        ERR_CORRUPT_LEDGER,
        format!("导出记录损坏或格式无效（{reason}）；已保留原文件，未执行导出"),
    )
}

fn export_ledger_path(project_dir: &Path) -> PathBuf {
    project_dir.join(EXPORT_LEDGER_FILE)
}

fn valid_ledger_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || Path::new(raw).is_absolute() {
        return false;
    }
    let mut normal_count = 0usize;
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(_) => normal_count += 1,
            _ => return false,
        }
    }
    normal_count > 0
}

fn validate_ledger_source(entry: &ExportLedgerEntry) -> Result<(Uuid, usize), &'static str> {
    let Some(source) = entry.source.as_object() else {
        return Err("导出来源不是对象");
    };
    let kind = source
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("导出来源缺少类型")?;
    let revision_id = source
        .get("revision_id")
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .ok_or("导出来源版本无效")?;
    let revision_number = source
        .get("revision_number")
        .and_then(Value::as_u64)
        .filter(|number| *number > 0)
        .ok_or("导出来源版本号无效")?;
    let revision_number = usize::try_from(revision_number).map_err(|_| "导出来源版本号无效")?;
    match kind {
        "revision_export" => {
            if !matches!(entry.format.as_str(), "srt" | "fcpxml") {
                return Err("导出来源与格式不匹配");
            }
            let allowed = ["kind", "format", "revision_id", "revision_number"];
            if source.len() != allowed.len()
                || source.keys().any(|key| !allowed.contains(&key.as_str()))
            {
                return Err("导出来源包含未知字段");
            }
            if source.get("format").and_then(Value::as_str) != Some(entry.format.as_str()) {
                return Err("导出来源格式不匹配");
            }
        }
        "preview_copy" => {
            if entry.format != "mp4" {
                return Err("导出来源与格式不匹配");
            }
            let allowed = [
                "kind",
                "revision_id",
                "revision_number",
                "preview_state",
                "reencoded",
                "new_version",
                "revision_count_unchanged",
            ];
            if source.len() != allowed.len()
                || source.keys().any(|key| !allowed.contains(&key.as_str()))
            {
                return Err("导出来源包含未知字段");
            }
            if source.get("preview_state").and_then(Value::as_str) != Some("playable") {
                return Err("导出来源预览状态无效");
            }
            if source.get("reencoded").and_then(Value::as_bool) != Some(false)
                || source.get("new_version").and_then(Value::as_bool) != Some(false)
            {
                return Err("导出来源来源标记无效");
            }
            let revision_count = source
                .get("revision_count_unchanged")
                .and_then(Value::as_u64)
                .ok_or("导出来源版本数无效")?;
            if revision_count < revision_number as u64 {
                return Err("导出来源版本数无效");
            }
        }
        _ => return Err("导出来源类型无效"),
    }
    Ok((revision_id, revision_number))
}

fn validate_export_ledger(
    ledger: &ExportLedgerFile,
    expected_project_id: Uuid,
    revision_bindings: &[(Uuid, usize)],
) -> Result<(), &'static str> {
    if ledger.version != EXPORT_LEDGER_VERSION {
        return Err("不支持的记录版本");
    }
    if ledger.project_id != expected_project_id {
        return Err("导出记录的项目绑定不一致");
    }
    let mut seen = HashSet::new();
    for entry in &ledger.entries {
        if !valid_ledger_relative_path(&entry.relative_path) {
            return Err("导出路径无效");
        }
        if !seen.insert(entry.relative_path.as_str()) {
            return Err("存在重复导出路径");
        }
        if !matches!(entry.format.as_str(), "srt" | "fcpxml" | "mp4") {
            return Err("导出格式无效");
        }
        if entry.sha256.len() != 64
            || !entry.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("导出内容摘要无效");
        }
        let (revision_id, revision_number) = validate_ledger_source(entry)?;
        if !revision_bindings
            .iter()
            .any(|(id, number)| *id == revision_id && *number == revision_number)
        {
            return Err("导出记录的版本绑定无效");
        }
    }
    Ok(())
}

fn read_export_ledger(
    project_dir: &Path,
    expected_project_id: Uuid,
    revision_bindings: &[(Uuid, usize)],
) -> Result<ExportLedgerFile, ToolError> {
    let path = export_ledger_path(project_dir);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExportLedgerFile {
                version: EXPORT_LEDGER_VERSION,
                project_id: expected_project_id,
                entries: Vec::new(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(action_failed("无法读取导出记录：权限不足"));
        }
        Err(_) => return Err(action_failed("无法读取导出记录")),
    };
    if !metadata.file_type().is_file() {
        return Err(corrupt_ledger_error("记录路径不是普通文件"));
    }
    if metadata.len() > MAX_EXPORT_LEDGER_BYTES {
        return Err(corrupt_ledger_error("记录文件过大"));
    }
    let bytes = fs::read(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            action_failed("无法读取导出记录：权限不足")
        } else {
            action_failed("无法读取导出记录")
        }
    })?;
    let ledger: ExportLedgerFile =
        serde_json::from_slice(&bytes).map_err(|_| corrupt_ledger_error("JSON 解析失败"))?;
    validate_export_ledger(&ledger, expected_project_id, revision_bindings)
        .map_err(corrupt_ledger_error)?;
    Ok(ledger)
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            for byte in &mut self.buffer[self.buffer_len..] {
                *byte = 0;
            }
            let block = self.buffer;
            self.compress(&block);
            self.buffer = [0; 64];
            self.buffer_len = 0;
        } else {
            for byte in &mut self.buffer[self.buffer_len..] {
                *byte = 0;
            }
        }
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);
        let mut output = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            output[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        output
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut words = [0u32; 64];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

/// Streaming SHA-256 for an existing regular target or private staged preview.
pub fn sha256_file(path: &Path) -> Result<String, ToolError> {
    let mut file = fs::File::open(path)
        .map_err(|_| action_failed("无法读取待校验导出内容"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| action_failed("无法读取待校验导出内容"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

pub struct PublishedExport {
    pub bytes: u64,
    pub sha256: String,
}

pub struct PendingExportLedger {
    ledger_path: PathBuf,
    project_dir: PathBuf,
    temp: Option<tempfile::NamedTempFile>,
}

impl PendingExportLedger {
    fn prepare(
        plan: &ExportPlan,
        format: &str,
        source: Value,
        bytes: u64,
        sha256: String,
    ) -> Result<Self, ToolError> {
        let project_dir = &plan.project_dir;
        let ledger_path = export_ledger_path(project_dir);
        let mut ledger =
            read_export_ledger(project_dir, plan.project_id, &plan.revision_bindings)?;
        ledger
            .entries
            .retain(|entry| entry.relative_path != plan.relative_path);
        ledger.entries.push(ExportLedgerEntry {
            relative_path: plan.relative_path.clone(),
            format: format.to_string(),
            source,
            bytes,
            sha256,
        });
        ledger
            .entries
            .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        validate_export_ledger(&ledger, plan.project_id, &plan.revision_bindings)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "导出记录内容无效"))?;
        let payload = serde_json::to_vec(&ledger)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化导出记录"))?;
        let mut temp = tempfile::Builder::new()
            .prefix(".export-ledger-")
            .tempfile_in(project_dir)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    action_failed("无法创建导出记录暂存文件：权限不足")
                } else {
                    action_failed("无法创建导出记录暂存文件")
                }
            })?;
        temp.write_all(&payload)
            .map_err(|_| action_failed("无法写入导出记录暂存文件"))?;
        temp.flush()
            .map_err(|_| action_failed("无法刷新导出记录暂存文件"))?;
        temp.as_file()
            .sync_all()
            .map_err(|_| action_failed("无法同步导出记录暂存文件"))?;
        Ok(Self {
            ledger_path,
            project_dir: project_dir.to_path_buf(),
            temp: Some(temp),
        })
    }

    pub fn commit(mut self) -> Result<(), ToolError> {
        let temp = self
            .temp
            .take()
            .ok_or_else(|| action_failed("导出记录暂存状态无效"))?;
        temp.persist(&self.ledger_path)
            .map_err(|_| action_failed("无法原子更新导出记录"))?;
        if let Ok(dir) = fs::File::open(&self.project_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan {
    pub target: PathBuf,
    pub relative_path: String,
    pub overwrite: bool,
    workspace_root: PathBuf,
    data_root: Option<PathBuf>,
    nearest_existing_parent: PathBuf,
    missing_parent_components: Vec<OsString>,
    project_dir: PathBuf,
    project_id: Uuid,
    revision_bindings: Vec<(Uuid, usize)>,
}

pub struct CreatedDirs {
    created: Vec<PathBuf>,
    committed: bool,
}

impl CreatedDirs {
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for CreatedDirs {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Only remove directories this call created, deepest first, and only
        // when still empty. Anything else is left untouched.
        for dir in self.created.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn is_within(candidate: &Path, root: &Path) -> bool {
    candidate.starts_with(root)
}

fn reject_data_dir(candidate: &Path, data_root: Option<&Path>) -> Result<(), ToolError> {
    if data_root.is_some_and(|data| is_within(candidate, data)) {
        return Err(unauthorized("不能将导出文件写入 Cutline 数据目录或其子目录"));
    }
    Ok(())
}

fn check_bounds(
    candidate: &Path,
    workspace_root: &Path,
    data_root: Option<&Path>,
) -> Result<(), ToolError> {
    if !is_within(candidate, workspace_root) {
        return Err(unauthorized("导出路径必须位于已授权工作区内"));
    }
    reject_data_dir(candidate, data_root)
}

fn walk_existing_parents(
    workspace_root: &Path,
    data_root: Option<&Path>,
    components: &[OsString],
) -> Result<(PathBuf, Vec<OsString>), ToolError> {
    let parent_count = components.len().saturating_sub(1);
    let mut current = workspace_root.to_path_buf();
    let mut missing = Vec::new();
    let mut index = 0usize;
    while index < parent_count {
        let next = current.join(&components[index]);
        match fs::symlink_metadata(&next) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_symlink() {
                    return Err(unauthorized("导出路径不能包含符号链接目录"));
                }
                if !file_type.is_dir() {
                    return Err(unauthorized("导出路径的父组件不是目录"));
                }
                let canonical = fs::canonicalize(&next)
                    .map_err(|_| action_failed("无法访问导出目录"))?;
                check_bounds(&canonical, workspace_root, data_root)?;
                current = next;
                index += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.extend(components[index..parent_count].iter().cloned());
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(action_failed("无法访问导出目录：权限不足"));
            }
            Err(_) => return Err(action_failed("无法访问导出目录")),
        }
    }
    Ok((current, missing))
}

fn protected_source_paths(
    workspace: &Workspace,
    snapshot: &Project,
    workspace_root: &Path,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for asset in &snapshot.assets {
        paths.push(workspace.source_path(asset));
        if let Some(external) = &asset.external_path {
            paths.push(external.clone());
        }
        if let Some(relative) = &asset.workspace_rel {
            paths.push(workspace_root.join(relative));
        }
        paths.push(
            workspace
                .dir
                .join("media")
                .join(format!("{}.{}", asset.id, asset.extension)),
        );
    }
    for sound in &snapshot.sounds {
        paths.push(workspace.sound_path(sound.id));
        if let Some(relative) = &sound.workspace_rel {
            paths.push(workspace_root.join(relative));
        }
    }
    for artwork in &snapshot.artwork {
        paths.push(
            workspace
                .dir
                .join("artwork")
                .join(format!("{}.jpg", artwork.id)),
        );
        if let Some(relative) = &artwork.workspace_rel {
            paths.push(workspace_root.join(relative));
        }
    }
    paths
}

#[cfg(unix)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file_identity(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    false
}

fn validate_overwrite_target(
    target: &Path,
    target_metadata: &fs::Metadata,
    target_canonical: &Path,
    format_extension: &str,
    relative_path: &str,
    ledger: &ExportLedgerFile,
    workspace: &Workspace,
    snapshot: &Project,
    workspace_root: &Path,
) -> Result<(), ToolError> {
    if target_metadata.permissions().readonly() {
        return Err(action_failed("导出目标文件只读，拒绝覆盖"));
    }
    #[cfg(unix)]
    let links = std::os::unix::fs::MetadataExt::nlink(target_metadata);
    #[cfg(windows)]
    let links = crate::platform::windows_file_info(target)
        .map_err(|_| unauthorized("无法核对导出目标的硬链接数"))?
        .nNumberOfLinks;
    #[cfg(any(unix, windows))]
    if links > 1 {
        return Err(unauthorized("导出目标存在硬链接别名，拒绝覆盖"));
    }
    for protected in protected_source_paths(workspace, snapshot, workspace_root) {
        if protected == target {
            return Err(unauthorized("导出目标与已绑定素材或项目源文件相同，拒绝覆盖"));
        }
        if let Ok(protected_canonical) = fs::canonicalize(&protected)
            && protected_canonical == target_canonical
        {
            return Err(unauthorized("导出目标是已绑定素材或源文件的别名，拒绝覆盖"));
        }
        if let Ok(protected_metadata) = fs::metadata(&protected)
            && same_file_identity(target_metadata, &protected_metadata)
        {
            return Err(unauthorized("导出目标是已绑定素材或源文件的硬链接别名，拒绝覆盖"));
        }
    }
    let Some(record) = ledger
        .entries
        .iter()
        .find(|entry| entry.relative_path == relative_path)
    else {
        return Err(unauthorized(
            "只允许覆盖已由本应用成功导出并记录在导出账本中的既有交付；未记录文件拒绝覆盖",
        ));
    };
    if !record.format.eq_ignore_ascii_case(format_extension) {
        return Err(unauthorized("既有导出记录的格式与本次导出格式不一致，拒绝覆盖"));
    }
    if record.bytes != target_metadata.len() {
        return Err(unauthorized(
            "既有导出大小与导出记录不一致（可能已被用户替换或修改），拒绝覆盖",
        ));
    }
    let actual_sha256 = sha256_file(target)
        .map_err(|_| action_failed("无法读取既有导出以核对导出记录"))?;
    if !actual_sha256.eq_ignore_ascii_case(&record.sha256) {
        return Err(unauthorized(
            "既有导出内容与导出记录不一致（可能已被用户替换或修改），拒绝覆盖",
        ));
    }
    Ok(())
}

impl ExportPlan {
    pub fn prepare(
        workspace: &Workspace,
        snapshot: &Project,
        workspace_dir: &Path,
        data_dir: &Path,
        raw_path: Option<&str>,
        default_relative: &str,
        format_extension: &str,
        overwrite: bool,
    ) -> Result<Self, ToolError> {
        let components = export_components(raw_path.unwrap_or(default_relative))?;
        let Some(_leaf) = components.last() else {
            return Err(ToolError::new(
                ERR_INVALID_ARGUMENTS,
                "导出路径必须指向文件",
            ));
        };

        let workspace_root = fs::canonicalize(workspace_dir)
            .map_err(|_| unauthorized("无法访问已授权工作区目录"))?;
        if !workspace_root.is_dir() {
            return Err(unauthorized("已授权工作区路径不是目录"));
        }
        let data_root = fs::canonicalize(data_dir).ok();
        if data_root.as_ref().is_some_and(|data| is_within(&workspace_root, data)) {
            return Err(unauthorized("不能将 Cutline 数据目录或其子目录作为导出工作区"));
        }

        let (nearest_existing_parent, missing_parent_components) =
            walk_existing_parents(&workspace_root, data_root.as_deref(), &components)?;

        let mut target = workspace_root.clone();
        for component in &components {
            target.push(component);
        }
        let relative_path = components
            .iter()
            .map(|component| component.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let revision_bindings: Vec<(Uuid, usize)> = snapshot
            .revisions
            .iter()
            .map(|revision| (revision.id, revision.number))
            .collect();
        let ledger = read_export_ledger(&workspace.dir, snapshot.id, &revision_bindings)?;

        if let Ok(metadata) = fs::symlink_metadata(&target) {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                return Err(unauthorized("导出目标是符号链接，拒绝覆盖或跟随"));
            }
            if !file_type.is_file() {
                return Err(unauthorized("导出目标已存在且不是普通文件"));
            }
            if !overwrite {
                return Err(ToolError::new(
                    ERR_OUTPUT_EXISTS,
                    "导出目标已存在；请换一个 path 或显式 overwrite=true",
                ));
            }
            if fs::metadata(&nearest_existing_parent)
                .is_ok_and(|parent| parent.permissions().readonly())
            {
                return Err(action_failed("导出目录只读，拒绝覆盖"));
            }
            let target_canonical =
                fs::canonicalize(&target).map_err(|_| action_failed("无法访问导出目标"))?;
            check_bounds(&target_canonical, &workspace_root, data_root.as_deref())?;
            validate_overwrite_target(
                &target,
                &metadata,
                &target_canonical,
                format_extension,
                &relative_path,
                &ledger,
                workspace,
                snapshot,
                &workspace_root,
            )?;
        } else if let Err(error) = fs::symlink_metadata(&target) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(if error.kind() == std::io::ErrorKind::PermissionDenied {
                    action_failed("无法访问导出目标：权限不足")
                } else {
                    action_failed("无法访问导出目标")
                });
            }
        }

        Ok(Self {
            target,
            relative_path,
            overwrite,
            workspace_root,
            data_root,
            nearest_existing_parent,
            missing_parent_components,
            project_dir: workspace.dir.clone(),
            project_id: snapshot.id,
            revision_bindings,
        })
    }

    pub fn create_missing_dirs(&self) -> Result<CreatedDirs, ToolError> {
        let mut guard = CreatedDirs {
            created: Vec::new(),
            committed: false,
        };
        let mut current = self.nearest_existing_parent.clone();
        verify_existing_dir(&current, &self.workspace_root, self.data_root.as_deref())?;
        for component in &self.missing_parent_components {
            let next = current.join(component);
            match fs::symlink_metadata(&next) {
                Ok(metadata) => {
                    let file_type = metadata.file_type();
                    if file_type.is_symlink() || !file_type.is_dir() {
                        return Err(unauthorized(
                            "导出路径中出现了符号链接或非目录父组件",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match fs::create_dir(&next) {
                        Ok(()) => guard.created.push(next.clone()),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                            return Err(action_failed("无法创建导出目录：权限不足"));
                        }
                        Err(_) => return Err(action_failed("无法创建导出目录")),
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(action_failed("无法访问导出目录：权限不足"));
                }
                Err(_) => return Err(action_failed("无法访问导出目录")),
            }
            verify_existing_dir(&next, &self.workspace_root, self.data_root.as_deref())?;
            current = next;
        }
        Ok(guard)
    }

    pub fn verify_final_location(&self, expected_bytes: u64) -> Result<(), ToolError> {
        let metadata = fs::symlink_metadata(&self.target)
            .map_err(|_| action_failed("导出完成后无法核对目标文件"))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() || !file_type.is_file() {
            return Err(unauthorized("导出完成后目标不再是普通文件，拒绝确认发布"));
        }
        let canonical =
            fs::canonicalize(&self.target).map_err(|_| action_failed("无法核对导出目标位置"))?;
        check_bounds(&canonical, &self.workspace_root, self.data_root.as_deref())?;
        if metadata.len() != expected_bytes {
            return Err(action_failed("导出文件长度与写入结果不一致"));
        }
        Ok(())
    }

    pub fn publish_bytes(&self, bytes: &[u8]) -> Result<PublishedExport, ToolError> {
        let expected_sha256 = crate::session::publish::sha256_hex(bytes);
        let options = PublishOptions::new()
            .with_overwrite(self.overwrite)
            .with_stage_label("export")
            .with_expected_sha256(expected_sha256.clone());
        let artifact = ArtifactPublisher::publish_bytes_with(&self.target, bytes, options)
            .map_err(map_publish_error)?;
        if artifact.bytes_written != bytes.len() as u64 || artifact.sha256 != expected_sha256 {
            return Err(action_failed("导出文件完整性校验失败"));
        }
        Ok(PublishedExport {
            bytes: artifact.bytes_written,
            sha256: artifact.sha256,
        })
    }

    pub fn publish_file(
        &self,
        source: &Path,
        expected_bytes: u64,
        expected_sha256: &str,
    ) -> Result<PublishedExport, ToolError> {
        let options = PublishOptions::new()
            .with_overwrite(self.overwrite)
            .with_stage_label("export")
            .with_expected_sha256(expected_sha256.to_string());
        let artifact = ArtifactPublisher::publish_file_with(source, &self.target, options)
            .map_err(map_publish_error)?;
        if artifact.bytes_written != expected_bytes
            || !artifact.sha256.eq_ignore_ascii_case(expected_sha256)
        {
            return Err(action_failed("导出成片与暂存预览校验不一致"));
        }
        Ok(PublishedExport {
            bytes: artifact.bytes_written,
            sha256: artifact.sha256,
        })
    }

    pub fn prepare_ledger_record(
        &self,
        format: &str,
        source: Value,
        bytes: u64,
        sha256: String,
    ) -> Result<PendingExportLedger, ToolError> {
        PendingExportLedger::prepare(self, format, source, bytes, sha256)
    }
}

fn verify_existing_dir(
    dir: &Path,
    workspace_root: &Path,
    data_root: Option<&Path>,
) -> Result<(), ToolError> {
    let metadata =
        fs::symlink_metadata(dir).map_err(|_| action_failed("无法访问导出目录"))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return Err(unauthorized("导出路径的父组件不是普通目录"));
    }
    let canonical = fs::canonicalize(dir).map_err(|_| action_failed("无法核对导出目录"))?;
    check_bounds(&canonical, workspace_root, data_root)
}

fn map_publish_error(error: PublishError) -> ToolError {
    match error {
        PublishError::AlreadyExists { .. } => ToolError::new(
            ERR_OUTPUT_EXISTS,
            "导出目标已存在；请换一个 path 或显式 overwrite=true",
        ),
        PublishError::TargetUnsafe { .. } => {
            unauthorized("导出目标是符号链接、目录或特殊文件，拒绝覆盖")
        }
        PublishError::TargetBusy { reason, .. } => {
            let message = if reason.contains("只读") {
                "导出目标文件只读，拒绝覆盖"
            } else if reason.contains("目录") || reason.contains("不可写") || reason.contains("拒绝访问")
            {
                "导出目录不可写、只读或目标文件被占用，无法发布"
            } else {
                "导出目标当前被占用，无法替换"
            };
            action_failed(message).with_retryable(true)
        }
        PublishError::ChecksumMismatch { .. } | PublishError::VerificationFailed { .. } => {
            action_failed("导出文件完整性校验失败").with_retryable(true)
        }
        PublishError::InvalidTarget(_)
        | PublishError::ParentMissing { .. }
        | PublishError::ParentNotDirectory { .. } => {
            action_failed("导出目录状态已变化，请重试").with_retryable(true)
        }
        PublishError::InvalidOptions(_) | PublishError::InvalidChecksumFormat { .. } => {
            ToolError::new(ERR_INTERNAL, "导出发布参数无效")
        }
        PublishError::SourceMissing { .. }
        | PublishError::SourceNotFile { .. }
        | PublishError::SourceIo { .. } => {
            action_failed("读取导出内容失败").with_retryable(true)
        }
        PublishError::Io { operation, .. } => {
            let message = if operation.contains("暂存") {
                "无法创建或写入导出暂存文件"
            } else if operation.contains("原子发布") {
                "无法原子发布导出文件"
            } else {
                "导出写入失败"
            };
            action_failed(message).with_retryable(true)
        }
    }
}
