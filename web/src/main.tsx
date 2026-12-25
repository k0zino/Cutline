import { useEffect, useLayoutEffect, useRef, useState, type DragEvent, type FormEvent } from "react";
import { createRoot } from "react-dom/client";
import * as Tooltip from "@radix-ui/react-tooltip";
import { fcpxmlPath, folderBasename, moviePath, projectEntry, projectPath, request, srtPath, type Design, type EditAction, type Entry, type Health, type LibraryTab, type Mix, type Project, type Revision, type Selection, type Turn, type UpdateProject, type WorkspaceSyncResponse } from "./api";
import { newDesign } from "./CoverEditor";
import { Conversation, selectionLabel } from "./Conversation";
import { Icon, IconButton } from "./Icon";
import { Navigation, type Theme, type Panel } from "./Navigation";
import { Preview, type Cue, type PreviewTab, type Target } from "./Preview";
import { ResizeHandle, WorkspaceDialog } from "./Workspace";
import "./style.css";

const wideScreen = "(min-width: 820px)";

function loadTheme(): Theme {
  const value = window.localStorage.getItem("cutline-appearance");
  return value === "light" || value === "dark" ? value : "system";
}

function App() {
  const [theme, setTheme] = useState<Theme>(loadTheme);
  const [health, setHealth] = useState<Health | null>(null);
  const [entries, setEntries] = useState<Entry[]>([]);
  const [project, setProject] = useState<Project | null>(null);
  const [opening, setOpening] = useState(true);
  const [writing, setWriting] = useState(false);
  const [syncNotice, setSyncNotice] = useState<WorkspaceSyncResponse["summary"]>(null);
  const [importing, setImporting] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [error, setError] = useState("");
  const [draft, setDraft] = useState("");
  const [selection, setSelection] = useState<Selection | null>(null);
  const [panel, setPanel] = useState<Panel | null>(null);
  const [redo, setRedo] = useState<string[]>([]);
  const [dismissed, setDismissed] = useState<string>();
  const [sidebarChoice, setSidebarChoice] = useState<boolean | null>(null);
  const [desktop, setDesktop] = useState(() => window.matchMedia(wideScreen).matches);
  const [previewTab, setPreviewTab] = useState<PreviewTab | null>(null);
  const [library, setLibrary] = useState<LibraryTab>("video");
  const [cover, setCover] = useState<Design | null>(null);
  const [mix, setMix] = useState<Mix | null>(null);
  const previewOpen = previewTab !== null;
  const togglePreview = () => setPreviewTab(previewOpen ? null : "monitor");
  const sidebarOpen = sidebarChoice ?? (desktop && !previewOpen);
  const toggleSidebar = () => setSidebarChoice(!sidebarOpen);
  const [target, setTarget] = useState<Target | null>(null);
  const [cue, setCue] = useState<Cue | null>(null);
  const playheads = useRef(new Map<string, number>());
  const filePicker = useRef<HTMLInputElement>(null);
  const composer = useRef<HTMLTextAreaElement>(null);
  const previous = useRef<{ project: string; current: string | null; count: number } | null>(null);

  const lastTurn = project?.turns.at(-1);
  const busy = lastTurn?.status === "running";
  const current = project?.revisions.find((entry) => entry.id === project.current);
  const nextRedo = project?.revisions.find((entry) => entry.id === redo.at(-1) && entry.parent === project.current);
  const version = target?.kind === "version" ? project?.revisions.find((entry) => entry.id === target.id)
    : target?.kind === "asset" ? undefined : current;
  const asset = target?.kind === "asset" ? project?.assets.find((entry) => entry.id === target.id)
    : !version ? project?.assets[0] : undefined;
  const exportVersion = previewTab === "assets" && library === "audio" ? current : version ?? current;
  const id = project?.id;
  const design = project && (cover ?? project.covers.at(-1)?.design ?? newDesign(project, version ?? asset, playheads.current));

  function openLibrary(tab: LibraryTab, draft?: Design | Mix) {
    if (draft && "background" in draft) setCover(draft);
    if (draft && "cues" in draft) setMix(draft);
    setLibrary(tab);
    setPreviewTab("assets");
  }

  function showScanIssues(next: Project) {
    setSyncNotice(next.workspace_issues?.length && next.workspace_dir ? {
      workspace_dir: next.workspace_dir, added_videos: 0, added_images: 0, added_sounds: 0,
      total_docs: next.workspace_files?.length ?? 0, skipped_errors: next.workspace_issues,
    } : null);
  }

  function enter(next: Project) {
    showScanIssues(next);
    setProject(next);
    setDraft(window.sessionStorage.getItem(`cutline-draft-${next.id}`) ?? "");
    setRedo([]);
    setSelection(null);
    setTarget(null);
    setCue(null);
    setCover(null);
    setMix(null);
    setLibrary(next.assets.length ? "video" : next.sounds.length ? "audio" : next.artwork.length ? "cover" : "video");
    setPreviewTab(!desktop ? null : next.assets.length ? "monitor" : next.sounds.length || next.artwork.length ? "assets" : null);
    const url = new URL(window.location.href);
    url.searchParams.set("project", next.id);
    window.history.replaceState(null, "", url);
  }

  useLayoutEffect(() => {
    const scheme = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      document.documentElement.classList.toggle("dark", theme === "dark" || (theme === "system" && scheme.matches));
      document.documentElement.dataset.theme = theme;
    };
    apply();
    window.localStorage.setItem("cutline-appearance", theme);
    scheme.addEventListener("change", apply);
    return () => scheme.removeEventListener("change", apply);
  }, [theme]);

  useEffect(() => {
    if (project) setEntries((list) => list.map((entry) => entry.id === project.id ? projectEntry(project) : entry));
  }, [id, project?.name, project?.assets.length, project?.revisions.length, project?.covers.length, project?.sounds.length, project?.artwork.length]);

  useEffect(() => {
    if (!id) return;
    const key = `cutline-draft-${id}`;
    if (draft) window.sessionStorage.setItem(key, draft);
    else window.sessionStorage.removeItem(key);
  }, [id, draft]);

  useEffect(() => {
    document.title = project?.name ? `${project.name} · Cutline` : "Cutline";
  }, [project?.name]);

  useEffect(() => {
    const screen = window.matchMedia(wideScreen);
    const resize = () => {
      setDesktop(screen.matches);
      setSidebarChoice(null);
    };
    screen.addEventListener("change", resize);
    return () => screen.removeEventListener("change", resize);
  }, []);

  useEffect(() => {
    void (async () => {
      try {
        const [status, list] = await Promise.all([
          request<Health>("/api/status"),
          request<Entry[]>("/api/projects"),
        ]);
        setHealth(status);
        const requested = new URLSearchParams(window.location.search).get("project");
        const entry = list.find((item) => item.id === requested) ?? list[0];
        const next = entry
          ? await request<Project>(projectPath(entry.id))
          : await request<Project>("/api/projects", {});
        setEntries(list.length ? list : [projectEntry(next)]);
        enter(next);
      } catch (reason) {
        setError(message(reason));
      } finally {
        setOpening(false);
      }
    })();
  }, []);

  useEffect(() => {
    if (!id || !busy) return;
    const path = projectPath(id);
    let closed = false;
    let fallbackTimer: number | undefined;
    const source = new EventSource(`${path}/events?delta=true`);
    source.addEventListener("turn", event => {
      if (closed) return;
      const turn = JSON.parse(event.data) as Turn;
      setProject(previous => {
        if (previous?.id !== id || previous.turns.at(-1)?.id !== turn.id) return previous;
        return { ...previous, turns: [...previous.turns.slice(0, -1), turn] };
      });
    });
    source.onmessage = (event) => {
      if (closed) return;
      try {
        const next = JSON.parse(event.data) as Project;
        setProject((previous) => previous?.id === id ? next : previous);
      } catch {
        // Ignore malformed SSE frames.
      }
    };
    source.onerror = () => {
      if (closed || fallbackTimer !== undefined) return;
      fallbackTimer = window.setTimeout(async () => {
        fallbackTimer = undefined;
        if (closed) return;
        try {
          const next = await request<Project>(path);
          if (!closed && source.readyState !== EventSource.OPEN) setProject((previous) => previous?.id === id ? next : previous);
        } catch {
          // EventSource reconnects automatically.
        }
      }, 600);
    };
    return () => {
      closed = true;
      source.close();
      if (fallbackTimer !== undefined) window.clearTimeout(fallbackTimer);
    };
  }, [id, busy]);

  useEffect(() => {
    if (!project) return;
    const old = previous.current;
    previous.current = { project: project.id, current: project.current, count: project.revisions.length };
    if (old?.project !== project.id || old.current === project.current) return;
    setMix(null);
    if (old.count < project.revisions.length) setRedo([]);
    setTarget(null);
    if (current && selection && "revision_id" in selection && selection.revision_id === current.id) {
      setCue({ id: current.id, frame: selection.start_frame, play: false });
      if (previewOpen) setPreviewTab("monitor");
      return;
    }
    setSelection(null);
    if (current && current.turn_id === lastTurn?.id) {
      setCue({ id: current.id, frame: beforeChange(current), play: false });
      if (desktop || previewOpen) setPreviewTab("monitor");
    } else {
      setCue(null);
    }
  }, [id, project?.current]);

  useEffect(() => {
    const latest = project?.covers.at(-1);
    if (latest?.turn_id && latest.turn_id === lastTurn?.id && previewTab === "assets" && library === "cover") {
      setCover(latest.design);
    }
  }, [project?.covers.at(-1)?.id]);

  async function changeProject(next?: string) {
    if (opening || writing || importing) return;
    if (!desktop || window.innerWidth < 1220) setSidebarChoice(null);
    if (next && next === project?.id) return;
    setOpening(true);
    setError("");
    try {
      const loaded = next
        ? await request<Project>(projectPath(next))
        : await request<Project>("/api/projects", {});
      if (!next) setEntries((list) => [projectEntry(loaded), ...list]);
      enter(loaded);
    } catch (reason) {
      setError(message(reason));
    } finally {
      setOpening(false);
    }
  }

  function handleWorkspaceUpdated({ project: next, summary }: WorkspaceSyncResponse) {
    setProject(next);
    setSyncNotice(summary);
    if (!summary || (project?.assets.length && !summary.added_videos)) return;
    if (next.assets.length) {
      setLibrary("video");
      if (window.matchMedia(wideScreen).matches) setPreviewTab((tab) => tab ?? "monitor");
      if (!next.current) openTarget({ kind: "asset", id: next.assets[0].id });
    } else if (next.sounds.length) {
      openLibrary("audio");
    } else if (next.artwork.length) {
      openLibrary("cover");
    }
  }

  async function syncBoundWorkspace() {
    if (!project?.workspace_dir || opening || writing || importing || busy) return;
    setImporting(true);
    setError("");
    try {
      const res = await request<WorkspaceSyncResponse>(`${projectPath(project.id)}/workspace`, { action: "sync" });
      handleWorkspaceUpdated(res);
    } catch (reason) {
      setError(message(reason));
    } finally {
      setImporting(false);
    }
  }

  async function importFiles(files: FileList | File[]) {
    if (!project || opening || writing || importing || busy || !files.length) return;
    setImporting(true);
    setError("");
    const errors: string[] = [];
    let first: Target | null = null;
    let imported: LibraryTab | undefined;
    try {
      for (const file of Array.from(files)) {
        const form = new FormData();
        form.append("file", file);
        try {
          const type = /\.(mp3|wav|ogg|flac|aac|m4a)$/i.test(file.name) ? "sounds"
            : /\.(png|jpe?g)$/i.test(file.name) ? "artwork" : "assets";
          const next = await request<Project>(`${projectPath(project.id)}/${type}`, form);
          setProject(next);
          if (type === "assets") {
            const asset = next.assets.at(-1);
            if (!first && asset) first = { kind: "asset", id: asset.id };
            imported = "video";
          } else if (type === "sounds") {
            imported = "audio";
          } else {
            imported = "cover";
            const background = { kind: "image" as const, id: next.artwork.at(-1)!.id };
            setCover({ ...(design ?? newDesign(next, undefined, playheads.current)!), background,
              zoom: 100, focus_x: 50, focus_y: 50 });
          }
        } catch (reason) {
          errors.push(`${file.name}: ${message(reason)}`);
        }
      }
      if (imported && imported !== "video") openLibrary(imported);
      else if (first) {
        setLibrary("video");
        if (window.matchMedia(wideScreen).matches) setPreviewTab((tab) => tab ?? "monitor");
        if (!current) openTarget(first);
      }
      if (errors.length) setError(errors.join("\n"));
    } finally {
      setImporting(false);
    }
  }

  function drop(event: DragEvent<HTMLElement>) {
    event.preventDefault();
    setDragging(false);
    void importFiles(event.dataTransfer.files);
  }

  function openTarget(next: Target, frame?: number, play = false) {
    setTarget(next);
    setCue(frame === undefined ? null : { id: next.id, frame, play });
    setSelection(null);
  }

  function playVersion(revision: Revision, frame = beforeChange(revision)) {
    setPreviewTab("monitor");
    openTarget({ kind: "version", id: revision.id }, frame, true);
  }

  function returnToSelection(reference: Selection) {
    const next: Target = "asset_id" in reference ? { kind: "asset", id: reference.asset_id }
      : { kind: "version", id: reference.revision_id };
    setPreviewTab("monitor");
    openTarget(next, reference.start_frame);
    setSelection(reference);
  }

  function focusComposer() {
    if (!desktop) setPreviewTab(null);
    requestAnimationFrame(() => composer.current?.focus());
  }

  const update: UpdateProject = async (path, data, signal) => {
    if (!project || busy || disabled) return null;
    setWriting(true);
    setError("");
    try {
      const next = await request<Project>(`${projectPath(project.id)}/${path}`, data, signal);
      setProject(next);
      return next;
    } catch (reason) {
      if (!signal?.aborted) setError(message(reason));
      return null;
    } finally {
      setWriting(false);
    }
  };

  function edit(action: EditAction, reference: Selection) {
    void update("edits", { action, selection: reference, expected_revision: project?.current });
  }

  function manualEdit(payload: Record<string, unknown>) {
    void update("edits", { expected_revision: project?.current, ...payload });
  }

  async function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const user = draft.trim();
    if (!project || !user || busy || disabled) return;
    if (!health?.model_ready) {
      setPanel("settings");
      return;
    }
    setWriting(true);
    setError("");
    try {
      const next = await request<Project>(`${projectPath(project.id)}/turns`, {
        text: user, selection, cover: previewTab === "assets" && library === "cover" ? design : undefined,
        mix_draft: previewTab === "assets" && library === "audio" && current && mix &&
          JSON.stringify(mix) !== JSON.stringify(current.mix) ? { revision_id: current.id, mix } : undefined,
      });
      setProject(next);
      showScanIssues(next);
      setDraft("");
      setSelection(null);
    } catch (reason) {
      setError(message(reason));
    } finally {
      setWriting(false);
    }
  }

  async function stop() {
    if (!project || !lastTurn || !busy || writing) return;
    setWriting(true);
    try {
      await request(`${projectPath(project.id)}/turns/${lastTurn.id}/stop`, {});
    } catch (reason) {
      setError(message(reason));
    } finally {
      setWriting(false);
    }
  }

  async function activate(revision: string | null, action: "undo" | "redo" | "switch" = "switch") {
    if (!project || busy || writing || importing || opening) return;
    setWriting(true);
    setError("");
    try {
      const next = await request<Project>(`${projectPath(project.id)}/current`, {
        expected_revision: project.current, revision,
      });
      setTarget(null);
      setCue(null);
      if (action === "undo" && current) setRedo([...redo, current.id]);
      else setRedo(action === "redo" ? redo.slice(0, -1) : []);
      setProject(next);
    } catch (reason) {
      setError(message(reason));
    } finally {
      setWriting(false);
    }
  }

  const missingEngines = health ? [
    !health.engines.ffmpeg && "FFmpeg",
    !health.engines.ffprobe && "FFprobe",
  ].filter(Boolean) : [];
  const disabled = opening || writing || importing;
  const canImport = !!project && !disabled && !busy;
  const manualRun = busy && lastTurn.model === null;
  const manualFailure = lastTurn?.model === null && lastTurn.status === "failed" && lastTurn.id !== dismissed ? lastTurn.notice : null;
  const chooseFiles = () => filePicker.current?.click();
  const appClasses = ["app", sidebarOpen && "with-navigation", previewOpen && project && "with-preview"].filter(Boolean).join(" ");

  const keydownRef = useRef<(event: KeyboardEvent) => void>(() => {});
  keydownRef.current = (event: KeyboardEvent) => {
    if (panel || !project || event.isComposing || event.defaultPrevented || document.querySelector("[role=menu]")) return;
    if (event.key === "Escape" && sidebarOpen && (!desktop || (previewOpen && window.innerWidth < 1220))) {
      setSidebarChoice(false);
      return;
    }
    if (!(event.metaKey || event.ctrlKey) || event.altKey) return;
    switch (event.key.toLowerCase()) {
      case "b":
        if (event.shiftKey) togglePreview();
        else toggleSidebar();
        break;
      case "/": setPanel("keys"); break;
      case "z":
        if (event.target instanceof HTMLElement && event.target.closest("input, textarea, [contenteditable=true]")) return;
        if (!event.shiftKey && current) void activate(current.parent, "undo");
        if (event.shiftKey && nextRedo) void activate(nextRedo.id, "redo");
        break;
      default: return;
    }
    event.preventDefault();
  };

  useEffect(() => {
    const handler = (event: KeyboardEvent) => keydownRef.current(event);
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, []);

  const issues = syncNotice?.skipped_errors ?? [];
  const scanResult = syncNotice && <div className={`banner scan-result${issues.length ? " has-issues" : ""}`} role="status">
    <div>
      <span>{syncNotice.added_videos + syncNotice.added_sounds + syncNotice.added_images > 0
        ? `新增 ${syncNotice.added_videos} 个视频、${syncNotice.added_sounds} 个音频、${syncNotice.added_images} 张图片`
        : issues.length ? "工作区扫描" : "没有新增素材"} · {syncNotice.total_docs} 份文稿</span>
      {issues.length > 0 && <details open={issues.length <= 2}>
        <summary>{issues.length} 项需要处理</summary>
        <ul>{issues.map((issue, i) => <li key={i}>{issue}</li>)}</ul>
      </details>}
    </div>
    {issues.length > 0 && <button type="button" disabled={!canImport} onClick={() => void syncBoundWorkspace()}>重试</button>}
    <IconButton icon="close" label="关闭扫描结果" onClick={() => setSyncNotice(null)} />
  </div>;

  const editActions = <div className="top-actions">
    {project?.revisions.length ? <div className="version-actions">
      <IconButton label="撤销当前版本" icon="undo" shortcut="Ctrl Z" disabled={disabled || busy || !current}
        onClick={() => current && void activate(current.parent, "undo")} />
      <IconButton label="重做版本" icon="redo" shortcut="Ctrl Shift Z" disabled={disabled || busy || !nextRedo}
        onClick={() => nextRedo && void activate(nextRedo.id, "redo")} />
    </div> : null}
    {exportVersion && project && <>
      {(exportVersion.captions?.length ?? 0) > 0 && <a className="button plain fcpxml-export" aria-label="导出 SRT 字幕"
        href={srtPath(project.id, exportVersion.id)}
        title={`导出第 ${exportVersion.number} 版 SRT 字幕文件`}>SRT</a>}
      <a className="button plain fcpxml-export" aria-label="导出 FCPXML 工程"
        href={fcpxmlPath(project.id, exportVersion.id)}
        title={`导出第 ${exportVersion.number} 版 FCPXML（DaVinci Resolve / Final Cut Pro）`}>FCPXML</a>
      <a className="button export" aria-label="导出 MP4"
        href={`${moviePath(project.id, exportVersion.id)}?download=true`}
        title={`下载第 ${exportVersion.number} 版 · MP4`}><Icon name="download" size={17} /><span>导出</span></a>
    </>}
  </div>;

  return <Tooltip.Provider delayDuration={400} skipDelayDuration={150}>
    <main className={appClasses}
      onDragOver={(event) => {
        if (!event.dataTransfer.types.includes("Files")) return;
        event.preventDefault();
        if (canImport) setDragging(true);
      }}
      onDragLeave={(event) => {
        if (!(event.relatedTarget instanceof Node) || !event.currentTarget.contains(event.relatedTarget)) setDragging(false);
      }}
      onDrop={drop}>
      <Navigation entries={entries} current={id} busy={busy} disabled={disabled} theme={theme} onTheme={setTheme}
        expanded={sidebarOpen} onToggle={toggleSidebar} onPanel={setPanel} onOpen={(id) => void changeProject(id)} />

      <section className={`chat${project?.turns.length ? "" : " empty"}`} aria-label="剪辑对话">
        <header className="chat-head">
          {!desktop && !sidebarOpen && <IconButton label="切换项目侧栏" icon="left" size={21} onClick={toggleSidebar} />}
          <div className="head-title-group">
            <h1><button type="button" aria-label="重命名项目" title="重命名项目" disabled={!project || busy || disabled}
              onClick={() => setPanel("rename")}><span>{project?.name ?? "Cutline"}</span><Icon name="edit" size={15} /></button></h1>
            {project && <button type="button" className="head-workspace-pill" disabled={busy || disabled}
              title={project.workspace_dir ? `工作区目录：${project.workspace_dir}（点击切换或重新扫描）` : "绑定本地文件夹，自动读取目录内素材与文稿"}
              onClick={() => setPanel("workspace")}>
              <Icon name="folder" size={14} />
              <span>{project.workspace_dir ? folderBasename(project.workspace_dir) : "设置工作区"}</span>
            </button>}
            {project?.workspace_dir && <button type="button" className="head-sync-btn plain" disabled={busy || disabled}
              title="重新扫描工作区目录中的新增文件" onClick={() => void syncBoundWorkspace()}>同步</button>}
          </div>
          {!previewOpen && editActions}
          <IconButton label="切换预览侧栏" icon="panel" size={21} shortcut="Ctrl Shift B" aria-pressed={previewOpen}
            disabled={!project} onClick={togglePreview} />
        </header>
        {(desktop || !previewOpen) && scanResult}
        {error && !previewOpen && <div className="banner error" role="alert">
          <span>{error}</span>
          {project
            ? <IconButton icon="close" label="关闭错误" onClick={() => setError("")} />
            : <button type="button" className="plain" onClick={() => window.location.reload()}>重试</button>}
        </div>}
        {missingEngines.length > 0 && <div className="banner">
          找不到 {missingEngines.join(" / ")}。安装或指定引擎路径后重启 Cutline。
        </div>}
        <div className="chat-body">
          <Conversation key={id ?? "initial"} project={project} opening={opening}
            canImport={canImport} onImport={chooseFiles} onWorkspace={() => setPanel("workspace")}
            onAssets={openLibrary} onPlay={playVersion}
            onSelection={returnToSelection} />
          <div className="compose-area">
            <form className="composer" onSubmit={(event) => void send(event)}>
              {selection && project && <span className="draft-reference">
                <button type="button" className="plain" onClick={() => returnToSelection(selection)}>
                  <Icon name="range" size={14} />{selectionLabel(project, selection)}
                </button>
                <IconButton label="移除选区引用" icon="close" onClick={() => setSelection(null)} />
              </span>}
              <textarea ref={composer} aria-label="剪辑要求" value={draft} rows={2} maxLength={4000}
                placeholder={selection ? "这段画面要怎么改？" : project?.turns.length ? "继续描述想做的调整…" : "描述你想剪出的视频…"}
                onChange={(event) => setDraft(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Escape" && !event.nativeEvent.isComposing) {
                    if (selection) setSelection(null);
                    else event.currentTarget.blur();
                  }
                  if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
                    event.preventDefault();
                    event.currentTarget.form?.requestSubmit();
                  }
                }} />
              <div className="composer-actions">
                <div className="composer-inputs">
                  <IconButton label="导入单文件素材" icon="add" size={23} disabled={!canImport} onClick={chooseFiles} />
                  <IconButton label={project?.workspace_dir ? `工作区：${project.workspace_dir}` : "设置工作区目录"}
                    icon="folder" size={20} disabled={!canImport} onClick={() => setPanel("workspace")} />
                  {importing && <span role="status" className="model-name">正在读取素材…</span>}
                  {!importing && <button type="button" className="model-name" aria-label="模型设置"
                    title={health?.model_ready ? [health.pi_provider, health.model, health.thinking_level].filter(Boolean).join(" · ") : undefined}
                    disabled={!project} onClick={() => setPanel("settings")}>
                    <span>{health?.model_ready ? health.model : opening ? "正在打开…" : "配置模型"}</span>
                    <Icon name="down" size={12} />
                  </button>}
                </div>
                {busy
                  ? <IconButton className="send stop" icon="stop" weight="fill" label={manualRun ? "停止剪辑" : "停止回复"} disabled={writing} onClick={() => void stop()} />
                  : <IconButton type="submit" className="send" icon="send" weight="bold" size={19} label="发送剪辑要求"
                      disabled={!draft.trim() || !project || disabled} />}
              </div>
            </form>
            <input className="visually-hidden" ref={filePicker} type="file" accept=".mp4,.mov,.mkv,.webm,.mp3,.m4a,.aac,.wav,.flac,.ogg,.jpg,.jpeg,.png,video/mp4,video/quicktime,video/x-matroska,video/webm" multiple
              aria-label="上传素材" tabIndex={-1} onChange={(event) => {
                const files = Array.from(event.currentTarget.files ?? []);
                event.currentTarget.value = "";
                void importFiles(files);
              }} />
          </div>
        </div>
      </section>

      {previewOpen && project && <>
        <Preview maxCaptions={health!.max_captions} key={project.id} project={project} version={version} source={asset} cue={cue}
          library={{ tab: library, onTab: setLibrary, design, onDesign: setCover, mix, onMix: setMix, update,
            model: health?.model_ready ? health.image_model : null, onSettings: () => setPanel("settings") }}
          tab={previewTab} onTab={setPreviewTab} playheads={playheads.current} onCueHandled={() => setCue(null)} actions={editActions}
          onProjects={!desktop && !sidebarOpen ? toggleSidebar : undefined}
          selection={selection} disabled={disabled || busy} onEdit={(action, range) => void edit(action, range)}
          onManualEdit={manualEdit}
          onTarget={openTarget} onSelect={setSelection} onImport={chooseFiles} onCompose={focusComposer}
          onActivate={(id) => void activate(id)} />
        <ResizeHandle side="dock" />
        {!desktop && syncNotice && !error && !manualRun && <div className="preview-notice scan-popup">{scanResult}</div>}
        {(manualRun || error || manualFailure) && <div className="preview-notice" role="status">
          {manualRun ? <><span className="status-dot working" />正在生成试看…
            <button className="plain" type="button" disabled={writing} onClick={() => void stop()}>停止</button></>
            : <><span>{error || manualFailure}</span>
              <IconButton icon="close" label="关闭提示" onClick={() => {
                if (error) setError("");
                else setDismissed(lastTurn?.id);
              }} /></>}
        </div>}
      </>}
      {panel && project && health && <WorkspaceDialog panel={panel} project={project} health={health} onHealth={setHealth}
        onRename={setProject}
        onWorkspaceUpdated={handleWorkspaceUpdated}
        onClose={() => setPanel(null)} />}
      {dragging && <div className="upload-overlay"><Icon name="upload" size={24} /><span>松开以导入素材</span></div>}
    </main>
  </Tooltip.Provider>;
}

function beforeChange(revision: Revision) {
  return Math.max(0, revision.focus_frame - Math.ceil(revision.rate.num / revision.rate.den));
}

function message(reason: unknown) {
  return reason instanceof Error ? reason.message : "操作失败，请重试";
}

createRoot(document.getElementById("root")!).render(<App />);
