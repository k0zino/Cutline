use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::Serialize;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::project::{Asset, Project, Revision, Status, ToolStep, Turn, TurnUsage};

#[derive(Serialize)]
pub struct ProjectEntry {
    id: Uuid,
    name: String,
    created_at: u64,
    cover_asset: Option<Uuid>,
    cover_id: Option<Uuid>,
    asset_count: usize,
    version_count: usize,
}

pub struct Store {
    data_dir: PathBuf,
    root: PathBuf,
    projects: Mutex<BTreeMap<Uuid, Arc<Workspace>>>,
    _lock: File,
}

impl Store {
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(dir)?;
        let dir = dir.canonicalize()?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join(".lock"))?;
        lock.try_lock().context("此工作区已由另一个 Cutline 进程打开")?;
        let root = dir.join("projects");
        fs::create_dir_all(&root)?;
        let mut projects = BTreeMap::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() else { continue };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let manifest = dir.join("project.json");
            if !manifest.is_file() {
                continue;
            }
            let bytes = match fs::read(&manifest) {
                Ok(bytes) => bytes,
                Err(error) => {
                    eprintln!("Cutline: 跳过无法读取的工作区 {id}: {error}");
                    continue;
                }
            };
            let mut project: Project = match serde_json::from_slice(&bytes) {
                Ok(project) => project,
                Err(error) => {
                    eprintln!("Cutline: 跳过已损坏的工作区 {id}: {error}");
                    continue;
                }
            };
            if project.id != id {
                eprintln!("Cutline: 跳过 ID 不一致的工作区 {id}");
                continue;
            }
            if let Some(turn) = project.turns.last_mut().filter(|turn| turn.status == Status::Running) {
                turn.finish(Status::Stopped, Some("上次运行已中断，可以继续发送消息。".into()));
                persist(&dir, &project)?;
            }
            projects.insert(id, Arc::new(Workspace::new(dir, project)));
        }
        Ok(Self { data_dir: dir, root, projects: Mutex::new(projects), _lock: lock })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub async fn list(&self) -> Vec<ProjectEntry> {
        let projects = self.projects.lock().await;
        let mut entries = Vec::with_capacity(projects.len());
        for workspace in projects.values() {
            let project = &workspace.state.lock().await.project;
            entries.push(ProjectEntry {
                id: project.id, name: project.name.clone(), created_at: project.created_at,
                cover_asset: project.assets.first().map(|asset| asset.id),
                cover_id: project.covers.last().map(|cover| cover.id),
                asset_count: project.assets.len() + project.artwork.len() + project.sounds.len(),
                version_count: project.revisions.len(),
            });
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        entries
    }

    pub async fn get(&self, id: Uuid) -> Option<Arc<Workspace>> {
        self.projects.lock().await.get(&id).cloned()
    }

    pub async fn create(&self, name: String) -> anyhow::Result<Project> {
        let mut projects = self.projects.lock().await;
        let dir = tempfile::Builder::new().prefix(".project-").tempdir_in(&self.root)?;
        let id = Uuid::new_v4();
        let name = if name.is_empty() { format!("剪辑 {:02}", projects.len() + 1) } else { name };
        let project = Project {
            id, name, created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis().try_into()?,
            rate: None, assets: Vec::new(), revisions: Vec::new(), current: None, turns: Vec::new(),
            artwork: Vec::new(), covers: Vec::new(), sounds: Vec::new(),
        };
        fs::create_dir(dir.path().join("media"))?;
        fs::create_dir(dir.path().join("revisions"))?;
        fs::create_dir(dir.path().join("work"))?;
        persist(dir.path(), &project)?;
        let destination = self.root.join(id.to_string());
        fs::rename(dir.path(), &destination)?;
        let _ = dir.keep();
        projects.insert(id, Arc::new(Workspace::new(destination, project.clone())));
        Ok(project)
    }
}

struct State {
    project: Project,
    cancel: Option<CancellationToken>,
}

pub struct Workspace {
    pub dir: PathBuf,
    pub preview_lock: Mutex<()>,
    state: Mutex<State>,
    writer: Arc<Mutex<()>>,
    session_token: String,
    notify: watch::Sender<u64>,
}

impl Workspace {
    fn new(dir: PathBuf, project: Project) -> Self {
        let (notify, _) = watch::channel(0u64);
        Self {
            dir,
            preview_lock: Mutex::new(()),
            state: Mutex::new(State { project, cancel: None }),
            writer: Arc::new(Mutex::new(())),
            session_token: Uuid::new_v4().to_string(),
            notify,
        }
    }

    fn bump(&self) {
        self.notify.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.notify.subscribe()
    }

    pub fn session_token(&self) -> &str {
        &self.session_token
    }

    pub async fn active_turn_for_token(&self, token: &str) -> Option<(Uuid, CancellationToken)> {
        if token != self.session_token {
            return None;
        }
        let state = self.state.lock().await;
        let turn = state.project.turns.last().filter(|t| t.status == Status::Running && t.model.is_some())?;
        let cancel = state.cancel.clone()?;
        Some((turn.id, cancel))
    }

    pub fn work_dir(&self) -> PathBuf {
        self.dir.join("work")
    }

    pub fn pi_sessions_dir(&self) -> PathBuf {
        self.dir.join("pi-sessions")
    }

    pub fn acquire(&self) -> anyhow::Result<OwnedMutexGuard<()>> {
        self.writer.clone().try_lock_owned().context("当前项目正在处理素材或执行剪辑")
    }

    pub async fn snapshot(&self) -> Project {
        self.state.lock().await.project.clone()
    }

    pub fn source_path(&self, asset: &Asset) -> PathBuf {
        self.dir.join("media").join(format!("{}.{}", asset.id, asset.extension))
    }

    pub fn poster_path(&self, id: Uuid) -> PathBuf {
        self.dir.join("media").join(format!("{id}.jpg"))
    }

    pub fn asset_transcript_path(&self, id: Uuid) -> PathBuf {
        self.dir.join("media").join(format!("{id}.transcript.json"))
    }

    pub fn revision_dir(&self, id: Uuid) -> PathBuf {
        self.dir.join("revisions").join(id.to_string())
    }

    pub fn revision_transcript_path(&self, id: Uuid) -> PathBuf {
        self.revision_dir(id).join("transcript.json")
    }

    pub fn sound_path(&self, id: Uuid) -> PathBuf {
        self.dir.join("sounds").join(format!("{id}.flac"))
    }

    pub async fn update<T>(&self, change: impl FnOnce(&mut Project) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut state = self.state.lock().await;
        let mut next = state.project.clone();
        let result = change(&mut next)?;
        persist(&self.dir, &next)?;
        state.project = next;
        drop(state);
        self.bump();
        Ok(result)
    }

    pub async fn begin(&self, turn: Turn, cancel: CancellationToken) -> anyhow::Result<Project> {
        let mut state = self.state.lock().await;
        let mut next = state.project.clone();
        next.turns.push(turn);
        persist(&self.dir, &next)?;
        state.project = next;
        state.cancel = Some(cancel);
        let project = state.project.clone();
        drop(state);
        self.bump();
        Ok(project)
    }

    pub async fn cancel(&self, id: Uuid) -> bool {
        let state = self.state.lock().await;
        if state.project.turns.last().is_some_and(|turn| turn.id == id && turn.status == Status::Running)
            && let Some(cancel) = &state.cancel
        {
            cancel.cancel();
            return true;
        }
        false
    }

    pub async fn append_reply(&self, id: Uuid, text: &str, paragraph: bool) {
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(id) {
            if paragraph && !turn.reply.is_empty() {
                turn.reply.push_str("\n\n");
            }
            turn.reply.push_str(text);
            drop(state);
            self.bump();
        }
    }

    pub async fn add_usage(&self, id: Uuid, delta: TurnUsage) {
        if delta.is_empty() {
            return;
        }
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(id) {
            turn.usage.get_or_insert_with(TurnUsage::default).add(&delta);
            drop(state);
            self.bump();
        }
    }

    pub async fn start_step(&self, turn_id: Uuid, step: ToolStep) -> anyhow::Result<()> {
        self.update(|project| {
            project.turn_mut(turn_id)?.steps.push(step);
            Ok(())
        }).await
    }

    pub async fn update_step_live(&self, turn_id: Uuid, step_id: Uuid, summary: Option<String>, detail: Option<String>) {
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(turn_id)
            && let Some(step) = turn.steps.iter_mut().find(|s| s.id == step_id)
        {
            if let Some(summary) = summary {
                step.summary = summary;
            }
            if detail.is_some() {
                step.detail = detail;
            }
            drop(state);
            self.bump();
        }
    }

    pub async fn finish_step(
        &self,
        turn_id: Uuid,
        step_id: Uuid,
        status: Status,
        summary: String,
        detail: Option<String>,
    ) -> anyhow::Result<()> {
        self.update(|project| {
            let step = project.turn_mut(turn_id)?.steps.iter_mut().find(|s| s.id == step_id)
                .context("工具记录已切换")?;
            step.status = status;
            step.summary = summary;
            if detail.is_some() {
                step.detail = detail;
            }
            Ok(())
        }).await
    }

    pub async fn finish(&self, id: Uuid, status: Status, notice: Option<String>) {
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(id) {
            turn.finish(status, notice);
        }
        state.cancel = None;
        if let Err(error) = persist(&self.dir, &state.project) {
            eprintln!("Could not save the end of turn {id}: {error:#}");
            if let Ok(turn) = state.project.turn_mut(id) {
                turn.notice = Some("消息未能写入本机存储。".into());
            }
        }
        drop(state);
        self.bump();
    }

    pub async fn publish(&self, revision: Revision, staged: tempfile::TempDir) -> anyhow::Result<()> {
        let destination = self.revision_dir(revision.id);
        let mut installed = false;
        let result = self.update(|project| {
            anyhow::ensure!(project.current == revision.parent, "版本已变化");
            project.turn_mut(revision.turn_id)?.revision = Some(revision.id);
            fs::rename(staged.path(), &destination).context("无法保存剪辑文件")?;
            installed = true;
            project.current = Some(revision.id);
            project.revisions.push(revision);
            Ok(())
        }).await.inspect_err(|_| {
            if installed {
                let _ = fs::remove_dir_all(&destination);
            }
        });
        if installed {
            let _ = staged.keep();
        }
        result
    }
}

fn persist(dir: &Path, project: &Project) -> anyhow::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), project)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(dir.join("project.json"))?;
    Ok(())
}
