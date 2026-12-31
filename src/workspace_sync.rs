//! Codex-style local workspace folder binding, directory browsing, native folder picker,
//! and automatic zero-copy / auto-normalized media & document discovery.
use std::{
    collections::HashSet,
    env,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context;
use serde::Serialize;
use uuid::Uuid;

use crate::{
    audio,
    cover,
    media::{self, Engines},
    platform,
    project::{Asset, MAX_ASSETS, Project},
    store::Workspace,
};

const MAX_VIDEO_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SCAN_DEPTH: usize = 3;
const MAX_VISITED_ENTRIES: usize = 800;
const MAX_WORKSPACE_SOUNDS: usize = 48;
const MAX_WORKSPACE_DOCS: usize = 64;

#[derive(Clone, Serialize)]
pub struct QuickRoot {
    pub label: String,
    pub path: String,
}

#[derive(Clone, Serialize)]
pub struct SubDirEntry {
    pub name: String,
    pub path: String,
    pub media_count: usize,
}

#[derive(Clone, Default, Serialize)]
pub struct FolderCounts {
    pub videos: usize,
    pub sounds: usize,
    pub images: usize,
    pub docs: usize,
}

#[derive(Clone, Serialize)]
pub struct DirListing {
    pub current: String,
    pub parent: Option<String>,
    pub roots: Vec<QuickRoot>,
    pub dirs: Vec<SubDirEntry>,
    pub counts: FolderCounts,
}

#[derive(Clone, Default, Serialize)]
pub struct SyncSummary {
    pub workspace_dir: String,
    pub added_videos: usize,
    pub added_sounds: usize,
    pub added_images: usize,
    pub total_docs: usize,
    pub skipped_errors: Vec<String>,
}

pub fn clean_canonical_path(path: &Path) -> anyhow::Result<PathBuf> {
    // Use the same representation as Store, leases and canonicalized imports.
    // Stripping the Windows prefix also turns UNC paths into relative paths.
    fs::canonicalize(path).with_context(|| format!("找不到目录：{}", path.display()))
}

pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = platform::home_dir() {
            return home;
        }
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix(r"~\"))
        && let Some(home) = platform::home_dir()
    {
        return home.join(rest);
    }
    let p = PathBuf::from(trimmed);
    if p.is_relative()
        && let Ok(cwd) = env::current_dir()
    {
        return cwd.join(p);
    }
    p
}

pub fn validate_workspace_dir(raw_dir: &Path, data_dir: &Path) -> anyhow::Result<PathBuf> {
    let canon = clean_canonical_path(raw_dir)?;
    anyhow::ensure!(canon.is_dir(), "路径不是文件夹：{}", canon.display());
    anyhow::ensure!(canon.parent().is_some(), "不能将磁盘根目录设为剪辑工作区");
    if let Ok(canon_data) = clean_canonical_path(data_dir) {
        anyhow::ensure!(
            !canon.starts_with(&canon_data),
            "不能将 Cutline 内部数据目录设为素材工作区"
        );
    }
    Ok(canon)
}

fn is_ignored_dir_name(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "node_modules"
                | "target"
                | "dist"
                | "build"
                | "__pycache__"
                | "venv"
                | "Library"
                | "AppData"
                | "System Volume Information"
                | "$RECYCLE.BIN"
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileCategory {
    Video,
    Sound,
    Image,
    Doc,
}

fn classify_file(path: &Path) -> Option<(FileCategory, String)> {
    let file_name = path.file_name()?.to_str()?;
    if file_name.starts_with('.') || file_name.starts_with("._") {
        return None;
    }
    let lower_name = file_name.to_ascii_lowercase();
    if matches!(
        lower_name.as_str(),
        "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "cargo.lock" | "tsconfig.json"
    ) {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let cat = match ext.as_str() {
        "mp4" | "mov" | "mkv" | "webm" => FileCategory::Video,
        "mp3" | "m4a" | "aac" | "wav" | "ogg" | "flac" => FileCategory::Sound,
        "png" | "jpg" | "jpeg" => FileCategory::Image,
        "md" | "txt" | "srt" | "vtt" | "ass" | "csv" | "json" | "yaml" | "yml" => FileCategory::Doc,
        _ => return None,
    };
    Some((cat, ext))
}

fn shallow_media_counts(dir: &Path) -> FolderCounts {
    let mut counts = FolderCounts::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return counts;
    };
    for entry in entries.take(250).flatten() {
        let path = entry.path();
        if path.is_file()
            && let Some((cat, _)) = classify_file(&path)
        {
            match cat {
                FileCategory::Video => counts.videos += 1,
                FileCategory::Sound => counts.sounds += 1,
                FileCategory::Image => counts.images += 1,
                FileCategory::Doc => counts.docs += 1,
            }
        }
    }
    counts
}

pub fn list_directory(raw_path: Option<&str>, data_dir: &Path) -> anyhow::Result<DirListing> {
    let target = match raw_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => expand_user_path(raw),
        None => platform::home_dir()
            .or_else(|| env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let current_path = clean_canonical_path(&target)?;
    anyhow::ensure!(current_path.is_dir(), "不是有效的目录：{}", current_path.display());

    let canon_data = clean_canonical_path(data_dir).ok();
    let parent = current_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && *p != current_path)
        .map(|p| p.to_string_lossy().into_owned());

    let mut roots = Vec::new();
    if let Some(home) = platform::home_dir().and_then(|h| clean_canonical_path(&h).ok()) {
        roots.push(QuickRoot { label: "主目录".into(), path: home.to_string_lossy().into_owned() });
        for (label, folder) in [
            ("影片", "Movies"),
            ("视频", "Videos"),
            ("桌面", "Desktop"),
            ("下载", "Downloads"),
            ("文稿", "Documents"),
        ] {
            let candidate = home.join(folder);
            if candidate.is_dir()
                && let Ok(c) = clean_canonical_path(&candidate)
            {
                roots.push(QuickRoot { label: label.into(), path: c.to_string_lossy().into_owned() });
            }
        }
    }
    if let Some(cwd) = env::current_dir().ok().and_then(|c| clean_canonical_path(&c).ok())
        && !roots.iter().any(|r| r.path == cwd.to_string_lossy())
    {
        roots.push(QuickRoot { label: "启动目录".into(), path: cwd.to_string_lossy().into_owned() });
    }

    let counts = shallow_media_counts(&current_path);
    let mut dirs = Vec::new();
    if let Ok(read_dir) = fs::read_dir(&current_path) {
        for entry in read_dir.take(300).flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if is_ignored_dir_name(name) {
                continue;
            }
            let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            if !is_dir {
                continue;
            }
            if let Some(cd) = &canon_data
                && path == *cd
            {
                continue;
            }
            // Do NOT read_dir into child subdirectories here: on macOS, reading inside
            // ~/Desktop, ~/Documents, ~/Downloads, ~/Movies, or ~/Pictures triggers TCC
            // permission prompts before the user even clicks a folder.
            dirs.push(SubDirEntry {
                name: name.to_owned(),
                path: path.to_string_lossy().into_owned(),
                media_count: 0,
            });
        }
    }
    dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)));

    Ok(DirListing {
        current: current_path.to_string_lossy().into_owned(),
        parent,
        roots,
        dirs,
        counts,
    })
}

/// Open the native OS folder chooser dialog when available on desktop/local session.
/// Returns `Ok(None)` if the user cancels the dialog.
pub async fn pick_system_folder() -> anyhow::Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("osascript");
        cmd.args(["-e", "POSIX path of (choose folder with prompt \"选择 Cutline 素材工作区目录\")"]);
        let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
            .await
            .context("系统文件夹选择框等待超时")?
            .context("无法调用 macOS 文件夹选择框")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("-128") || stderr.to_lowercase().contains("cancel") {
                return Ok(None);
            }
            anyhow::bail!("无法打开系统文件夹选择框（可直接输入或点击下方目录列表）");
        }
        let chosen = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if chosen.is_empty() {
            return Ok(None);
        }
        return Ok(Some(clean_canonical_path(Path::new(&chosen))?));
    }
    #[cfg(windows)]
    {
        let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.FolderBrowserDialog
$dlg.Description = '选择 Cutline 素材工作区目录'
$dlg.ShowNewFolderButton = $false
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    [Console]::Out.WriteLine($dlg.SelectedPath)
}
"#;
        let mut cmd = tokio::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-STA", "-Command", script]);
        platform::configure_background_command(&mut cmd);
        let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
            .await
            .context("系统文件夹选择框等待超时")?
            .context("无法调用 Windows 文件夹选择框")?;
        let chosen = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if chosen.is_empty() {
            return Ok(None);
        }
        return Ok(Some(clean_canonical_path(Path::new(&chosen))?));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for (prog, args) in [
            ("zenity", &["--file-selection", "--directory", "--title=选择 Cutline 素材工作区目录"][..]),
            ("kdialog", &["--getexistingdirectory", "."][..]),
        ] {
            let mut cmd = tokio::process::Command::new(prog);
            platform::configure_background_command(&mut cmd);
            if let Ok(Ok(out)) = tokio::time::timeout(
                Duration::from_secs(120),
                cmd.args(args).output(),
            )
            .await
            {
                if !out.status.success() {
                    return Ok(None);
                }
                let chosen = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !chosen.is_empty() {
                    return Ok(Some(clean_canonical_path(Path::new(&chosen))?));
                }
                return Ok(None);
            }
        }
        anyhow::bail!("未找到系统图形文件夹选择器（zenity / kdialog），请直接在下方目录列表中点选")
    }
}

struct DiscoveredFile {
    full_path: PathBuf,
    rel_path: String,
    display_name: String,
    category: FileCategory,
    extension: String,
    size: u64,
}

fn collect_workspace_files(root: &Path, data_dir: &Path) -> (Vec<DiscoveredFile>, Vec<String>) {
    let mut issues = Vec::new();
    let canon_data = clean_canonical_path(data_dir).ok();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    let mut found = Vec::new();

    while let Some((dir, depth)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                issues.push(format!("无法读取目录 {}（{err}）", dir.display()));
                continue;
            }
        };
        let mut children: Vec<PathBuf> = entries.filter_map(|entry| match entry {
            Ok(e) => Some(e.path()),
            Err(err) => { issues.push(format!("无法读取目录条目（{err}）")); None }
        }).collect();
        children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for path in children {
            visited += 1;
            if visited > MAX_VISITED_ENTRIES {
                break;
            }
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) => { issues.push(format!("{fname}（{err}）")); continue }
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth + 1 < MAX_SCAN_DEPTH && !is_ignored_dir_name(fname) {
                    if let Some(cd) = &canon_data
                        && clean_canonical_path(&path).ok().is_some_and(|p| p.starts_with(cd))
                    {
                        continue;
                    }
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Some((category, extension)) = classify_file(&path) else { continue };
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let display_name: String = rel_path.chars().filter(|c| !c.is_control()).take(120).collect();
            if display_name.is_empty() {
                continue;
            }
            found.push(DiscoveredFile {
                full_path: path,
                rel_path,
                display_name,
                category,
                extension,
                size: meta.len(),
            });
        }
        if visited > MAX_VISITED_ENTRIES {
            break;
        }
    }

    found.sort_by(|a, b| {
        a.rel_path
            .to_lowercase()
            .cmp(&b.rel_path.to_lowercase())
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    if visited > MAX_VISITED_ENTRIES {
        issues.push(format!("已达到扫描上限 {MAX_VISITED_ENTRIES} 项，请缩小目录范围"));
    }
    (found, issues)
}

fn is_default_untitled_project(project: &Project) -> bool {
    project.assets.is_empty()
        && project.sounds.is_empty()
        && project.artwork.is_empty()
        && project.revisions.is_empty()
        && project.turns.is_empty()
        && (project.name.trim().is_empty() || project.name.starts_with("剪辑 "))
}

/// Bind (optional) and scan the project's `workspace_dir`, importing newly discovered
/// videos (zero-copy when already clean CFR MP4/MOV!), audio files, images, and indexing
/// workspace text/script/subtitle files. Caller must already hold `workspace.acquire()`.
pub async fn sync_workspace_locked(
    engines: &Engines,
    workspace: &Workspace,
    data_dir: &Path,
    bind_dir: Option<PathBuf>,
) -> anyhow::Result<SyncSummary> {
    let target_dir = if let Some(raw) = bind_dir {
        let valid = validate_workspace_dir(&raw, data_dir)?;
        let folder_title = valid
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>());
        workspace
            .update(|project| {
                project.workspace_dir = Some(valid.clone());
                if is_default_untitled_project(project)
                    && let Some(title) = &folder_title
                {
                    project.name = title.clone();
                }
                Ok(())
            })
            .await?;
        valid
    } else {
        let current = workspace
            .snapshot()
            .await
            .workspace_dir
            .context("当前项目尚未设置工作区目录")?;
        validate_workspace_dir(&current, data_dir)?
    };

    let (files, skipped_errors) = tokio::task::spawn_blocking({
        let root = target_dir.clone();
        let dd = data_dir.to_path_buf();
        move || collect_workspace_files(&root, &dd)
    })
    .await?;

    let mut summary = SyncSummary {
        workspace_dir: target_dir.to_string_lossy().into_owned(),
        skipped_errors,
        ..Default::default()
    };

    let snap = workspace.read(|p| (p.assets.clone(), p.sounds.iter().map(|s| s.workspace_rel.clone()).collect::<Vec<_>>(),
        p.artwork.iter().map(|a| a.workspace_rel.clone()).collect::<Vec<_>>())).await;
    let (assets, sounds, images) = snap;
    for asset in &assets {
        if let Some(path) = &asset.external_path && !path.is_file() {
            summary.skipped_errors.push(format!("{} 缺少原文件，请恢复后重试", asset.name));
        }
    }
    let mut known_video_rels: HashSet<String> = assets
        .iter()
        .filter_map(|a| a.workspace_rel.clone())
        .collect();
    let mut known_video_paths: HashSet<PathBuf> = assets
        .iter()
        .filter_map(|a| a.external_path.clone())
        .collect();
    let mut known_sound_rels: HashSet<String> = sounds.iter().flatten().cloned()
        .collect();
    let mut known_image_rels: HashSet<String> = images.iter().flatten().cloned()
        .collect();

    let mut video_count = assets.len();
    let mut sound_count = sounds.len();
    let mut image_count = images.len();
    let mut doc_rels = Vec::new();

    for item in files {
        let issue = match item.category {
            FileCategory::Video if known_video_rels.contains(&item.rel_path)
                || known_video_paths.contains(&item.full_path) => continue,
            FileCategory::Sound if known_sound_rels.contains(&item.rel_path) => continue,
            FileCategory::Image if known_image_rels.contains(&item.rel_path) => continue,
            _ if item.size == 0 => Some("空文件"),
            FileCategory::Doc if doc_rels.len() >= MAX_WORKSPACE_DOCS => Some("已达文稿数量上限"),
            FileCategory::Video if video_count >= MAX_ASSETS => Some("已达视频数量上限"),
            FileCategory::Video if item.size > MAX_VIDEO_BYTES => Some("视频超过 2 GiB"),
            FileCategory::Sound if sound_count >= MAX_WORKSPACE_SOUNDS => Some("已达音频数量上限"),
            FileCategory::Sound if item.size > audio::MAX_BYTES as u64 => Some("音频文件过大"),
            FileCategory::Image if image_count >= 48 => Some("已达图片数量上限"),
            FileCategory::Image if item.size > cover::IMAGE_LIMIT as u64 => Some("图片超过 16 MiB"),
            _ => None,
        };
        if let Some(reason) = issue {
            summary.skipped_errors.push(format!("{}：{reason}", item.rel_path));
            continue;
        }
        match item.category {
            FileCategory::Doc => {
                if doc_rels.len() < MAX_WORKSPACE_DOCS {
                    doc_rels.push(item.rel_path);
                }
            }
            FileCategory::Video => {
                match import_workspace_video(engines, workspace, &item).await {
                    Ok(_) => {
                        known_video_rels.insert(item.rel_path);
                        known_video_paths.insert(item.full_path);
                        video_count += 1;
                        summary.added_videos += 1;
                    }
                    Err(err) => {
                        summary.skipped_errors.push(format!("{}: {err}", item.rel_path));
                    }
                }
            }
            FileCategory::Sound => {
                match tokio::fs::read(&item.full_path).await {
                    Ok(bytes) => {
                        let input = audio::Input {
                            name: item.display_name,
                            bytes,
                            credit: None,
                            synth: None,
                            workspace_rel: Some(item.rel_path.clone()),
                        };
                        match audio::import(engines, workspace, input, None).await {
                            Ok(_) => {
                                known_sound_rels.insert(item.rel_path);
                                sound_count += 1;
                                summary.added_sounds += 1;
                            }
                            Err(err) => {
                                summary.skipped_errors.push(format!("{}: {err}", item.rel_path));
                            }
                        }
                    }
                    Err(err) => {
                        summary.skipped_errors.push(format!("{}: {err}", item.rel_path));
                    }
                }
            }
            FileCategory::Image => {
                match tokio::fs::read(&item.full_path).await {
                    Ok(bytes) => {
                        match cover::add_artwork_with_rel(
                            workspace,
                            bytes,
                            item.display_name,
                            None,
                            Some(item.rel_path.clone()),
                        )
                        .await
                        {
                            Ok(_) => {
                                known_image_rels.insert(item.rel_path);
                                image_count += 1;
                                summary.added_images += 1;
                            }
                            Err(err) => {
                                summary.skipped_errors.push(format!("{}: {err}", item.rel_path));
                            }
                        }
                    }
                    Err(err) => {
                        summary.skipped_errors.push(format!("{}: {err}", item.rel_path));
                    }
                }
            }
        }
    }

    summary.total_docs = doc_rels.len();
    if workspace.read(|p| p.workspace_files != doc_rels || p.workspace_issues != summary.skipped_errors).await {
        workspace.update(|project| {
            project.workspace_files = doc_rels;
            project.workspace_issues.clone_from(&summary.skipped_errors);
            Ok(())
        }).await?;
    }

    Ok(summary)
}

async fn import_workspace_video(
    engines: &Engines,
    workspace: &Workspace,
    item: &DiscoveredFile,
) -> anyhow::Result<Asset> {
    let preferred_rate = workspace.read(|p| p.rate).await;
    let media_dir = workspace.dir.join("media");
    tokio::fs::create_dir_all(&media_dir).await?;

    // Fast zero-copy path: if the file is already a clean, upright CFR MP4/MOV, reference it directly in place!
    let (staged_norm, info, ext, external_path) = if matches!(item.extension.as_str(), "mp4" | "mov")
        && let Ok(clean_info) = media::probe(engines, &item.full_path).await
    {
        (None, clean_info, item.extension.clone(), Some(item.full_path.clone()))
    } else {
        let (norm_tmp, clean_info) =
            media::normalize_to_mp4(engines, &item.full_path, &media_dir, preferred_rate).await?;
        (Some(norm_tmp), clean_info, "mp4".to_owned(), None)
    };

    let rate = preferred_rate.unwrap_or(info.rate);
    let frames = rate.whole_frames(info.ticks)?;
    anyhow::ensure!(frames > 0, "按项目帧率换算后，素材不足一帧");

    let video_path = match &staged_norm {
        Some(tmp) => tmp.path(),
        None => &item.full_path,
    };
    let poster_frame = [frames / 3];
    let (cuts, images) = tokio::join!(
        media::scene_cuts(engines, video_path, frames, rate),
        media::extract(engines, video_path, &media_dir, &poster_frame, rate),
    );
    let cuts = cuts.unwrap_or_default();
    let samples = media::sample_frames(frames, &cuts);
    let image = images
        .map_err(|_| anyhow::anyhow!("无法解码出可用画面"))?
        .remove(0);

    let id = Uuid::new_v4();
    let asset = Asset {
        id,
        name: item.display_name.clone(),
        extension: ext.clone(),
        width: info.width,
        height: info.height,
        frames,
        has_audio: info.has_audio,
        cuts,
        samples,
        external_path,
        workspace_rel: Some(item.rel_path.clone()),
    };

    let internal_dest = media_dir.join(format!("{id}.{ext}"));
    let poster = workspace.poster_path(id);
    let mut saved_source = false;
    let mut saved_poster = false;
    let saved_asset = asset.clone();

    let res = workspace
        .update(|project| {
            anyhow::ensure!(project.assets.len() < MAX_ASSETS, "已达素材数量上限");
            if let Some(tmp) = staged_norm {
                tmp.persist_noclobber(&internal_dest)?;
                saved_source = true;
            }
            let mut cover = tempfile::NamedTempFile::new_in(&media_dir)?;
            cover.write_all(&image)?;
            cover.as_file().sync_all()?;
            cover.persist_noclobber(&poster)?;
            saved_poster = true;
            project.rate = Some(rate);
            project.assets.push(asset);
            Ok(())
        })
        .await;

    if res.is_err() {
        if saved_source {
            let _ = fs::remove_file(internal_dest);
        }
        if saved_poster {
            let _ = fs::remove_file(poster);
        }
    }
    res?;
    Ok(saved_asset)
}

pub async fn clear_workspace_locked(workspace: &Workspace) -> anyhow::Result<Project> {
    workspace
        .update(|project| {
            project.workspace_dir = None;
            project.workspace_files.clear();
            project.workspace_issues.clear();
            Ok(project.clone())
        })
        .await
}
