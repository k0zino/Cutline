import { useEffect, useRef, useState, type ReactNode } from "react";
import { projectPath, request, type DirListing, type Health, type Project, type WorkspaceSyncResponse } from "./api";
import { ModelSettings } from "./ModelSettings";
import { Icon, modifier as mod } from "./Icon";
import type { Panel } from "./Navigation";

export function ResizeHandle({ side }: { side: "nav" | "dock" }) {
  const handle = useRef<HTMLDivElement>(null);
  const property = `--preferred-${side}`;
  const key = `cutline-width-${side}`;
  const sign = side === "nav" ? 1 : -1;
  const start = useRef<{ x: number; width: number } | null>(null);

  function resize(width: number) {
    const app = handle.current!.parentElement!;
    app.style.setProperty(property, `${Math.round(width)}px`);
    // Persist the clamped size, rather than the raw pointer position.
    const actual = Math.round(handle.current!.getBoundingClientRect().width);
    app.style.setProperty(property, `${actual}px`);
    window.localStorage.setItem(key, String(actual));
  }
  function reset() {
    handle.current!.parentElement!.style.removeProperty(property);
    window.localStorage.removeItem(key);
  }
  useEffect(() => {
    const saved = Number(window.localStorage.getItem(key));
    if (saved > 0) handle.current!.parentElement!.style.setProperty(property, `${saved}px`);
  }, [key, property]);

  return <div className={`resize-area resize-${side}`} ref={handle}>
    <div role="separator" tabIndex={0} aria-orientation="vertical" aria-label={side === "nav" ? "调整项目宽度" : "调整预览宽度"}
      className="resize-handle" title="拖动调整宽度，双击恢复默认"
      onDoubleClick={reset}
      onKeyDown={(event) => {
        if (event.key === "Home") reset();
        else if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
          resize(handle.current!.clientWidth + (event.key === "ArrowLeft" ? -20 : 20) * sign);
        } else return;
        event.preventDefault();
      }}
      onPointerDown={(event) => {
        if (event.button !== 0) return;
        event.preventDefault();
        start.current = { x: event.clientX, width: handle.current!.clientWidth };
        event.currentTarget.setPointerCapture(event.pointerId);
      }}
      onPointerMove={(event) => {
        if (!start.current || !event.currentTarget.hasPointerCapture(event.pointerId)) return;
        resize(start.current.width + (event.clientX - start.current.x) * sign);
      }}
      onLostPointerCapture={() => { start.current = null; }} />
  </div>;
}

const headings = { settings: "模型设置", rename: "重命名项目", keys: "键盘快捷键", workspace: "设置工作区目录" };

export function WorkspaceDialog({ panel, health, project, onHealth, onRename, onWorkspaceUpdated, onClose }: {
  panel: Panel;
  health: Health;
  project: Project;
  onHealth: (health: Health) => void;
  onRename: (project: Project) => void;
  onWorkspaceUpdated: (result: WorkspaceSyncResponse) => void;
  onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    const element = dialog.current!;
    element.showModal();
    const input = element.querySelector<HTMLElement>("select, input");
    input?.focus();
    if (input instanceof HTMLInputElement) input.select();
    return () => element.close();
  }, []);

  async function save(data: FormData) {
    setPending(true);
    setError("");
    try {
      onRename(await request<Project>(`${projectPath(project.id)}/name`, { name: data.get("name") }));
      onClose();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "保存失败");
      setPending(false);
    }
  }

  return <dialog ref={dialog} className={`workspace-dialog${panel === "workspace" ? " folder-dialog" : panel === "settings" ? " model-dialog" : ""}`} aria-labelledby="dialog-title"
    onKeyDown={(event) => {
      if (event.key !== "Escape" || event.nativeEvent.isComposing) return;
      event.preventDefault();
      if (!pending) onClose();
    }}
    onCancel={(event) => { event.preventDefault(); if (!pending) onClose(); }}>
    <div className="dialog-title">
      <h2 id="dialog-title">{headings[panel]}</h2>
      <button className="icon-button" type="button" aria-label="关闭" onClick={onClose} disabled={pending}><Icon name="close" /></button>
    </div>
    {panel === "keys" ? <Shortcuts /> : panel === "workspace" ? <WorkspaceFolderPanel
      project={project}
      pending={pending}
      setPending={setPending}
      onDone={(updated) => {
        onWorkspaceUpdated(updated);
        onClose();
      }}
      onClose={onClose}
    /> : panel === "settings" ? <ModelSettings health={health} onHealth={onHealth} onClose={onClose}
      pending={pending} setPending={setPending} /> : <form onSubmit={(event) => {
      event.preventDefault();
      if (!pending) void save(new FormData(event.currentTarget));
    }}>
      <label>项目名称<input name="name" maxLength={64} defaultValue={project.name} required autoComplete="off" /></label>
      {error && <p className="form-error" role="alert">{error}</p>}
      <div className="dialog-footer">
        <button type="button" onClick={onClose} disabled={pending}>取消</button>
        <button type="submit" className="primary" disabled={pending}>保存</button>
      </div>
    </form>}
  </dialog>;
}

function Shortcuts() {
  function row(name: string, keys: ReactNode) {
    return <div className="key-row"><span>{name}</span><kbd>{keys}</kbd></div>;
  }
  return <>
    {row("播放 / 暂停", "Space")}
    {row("上一帧 / 下一帧", "← / →")}
    {row("前后移动 10 帧", "Shift + ← / →")}
    {row("标记入点 / 出点（含当前帧）", "I / O")}
    {row("清除选区", "Esc")}
    {row("撤销版本", `${mod} + Z`)}
    {row("重做版本", `${mod} + Shift + Z`)}
    {row("导入素材", `${mod} + O`)}
    {row("搜索并切换项目", `${mod} + K`)}
    {row("展开 / 隐藏项目侧栏", `${mod} + B`)}
    {row("预览侧栏", `${mod} + Shift + B`)}
    {row("键盘快捷键", `${mod} + /`)}
  </>;
}

function WorkspaceFolderPanel({ project, pending, setPending, onDone, onClose }: {
  project: Project;
  pending: boolean;
  setPending: (next: boolean) => void;
  onDone: (result: WorkspaceSyncResponse) => void;
  onClose: () => void;
}) {
  const [pathInput, setPathInput] = useState(project.workspace_dir ?? "");
  const [listing, setListing] = useState<DirListing | null>(null);
  const [browsing, setBrowsing] = useState(false);
  const [error, setError] = useState("");

  async function browse(targetPath?: string) {
    setBrowsing(true);
    setError("");
    try {
      const next = await request<DirListing>("/api/fs/list", { path: targetPath || undefined });
      setListing(next);
      setPathInput(next.current);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "无法读取该目录");
    } finally {
      setBrowsing(false);
    }
  }

  useEffect(() => {
    void browse(project.workspace_dir ?? undefined);
  }, []);

  async function pickNative() {
    if (pending || browsing) return;
    setBrowsing(true);
    setError("");
    try {
      const res = await request<{ path: string | null }>("/api/fs/pick", {});
      if (res.path) {
        await browse(res.path);
      }
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "无法调起系统文件夹选择框");
    } finally {
      setBrowsing(false);
    }
  }

  async function bindCurrent() {
    const trimmed = pathInput.trim();
    if (!trimmed) {
      setError("请输入或选择一个本地目录");
      return;
    }
    setPending(true);
    setError("");
    try {
      const res = await request<WorkspaceSyncResponse>(`${projectPath(project.id)}/workspace`, {
        action: "bind",
        path: trimmed,
      });
      onDone(res);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "绑定工作区失败");
      setPending(false);
    }
  }

  async function unbind() {
    setPending(true);
    setError("");
    try {
      const res = await request<WorkspaceSyncResponse>(`${projectPath(project.id)}/workspace`, {
        action: "clear",
      });
      onDone(res);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "解除绑定失败");
      setPending(false);
    }
  }

  const counts = listing?.counts;
  const countParts = counts ? [
    counts.videos ? `${counts.videos} 视频` : "",
    counts.sounds ? `${counts.sounds} 音频` : "",
    counts.images ? `${counts.images} 图片` : "",
    counts.docs ? `${counts.docs} 文稿/字幕` : "",
  ].filter(Boolean) : [];
  const isSameDir = !!project.workspace_dir && pathInput.trim() === project.workspace_dir;

  return <div className="folder-picker">
    <div className="folder-input-row">
      <input
        value={pathInput}
        aria-label="工作区目录路径"
        placeholder="~/Movies/你的素材文件夹"
        autoComplete="off"
        spellCheck={false}
        disabled={pending}
        onChange={(e) => setPathInput(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.nativeEvent.isComposing) {
            e.preventDefault();
            void browse(pathInput);
          }
        }}
      />
      <button type="button" disabled={pending || browsing || !pathInput.trim()} onClick={() => void browse(pathInput)}>跳转</button>
      <button type="button" disabled={pending || browsing} onClick={() => void pickNative()} title="打开系统文件夹选择框">选文件夹…</button>
    </div>

    {listing && <>
      <div className="folder-roots">
        {listing.roots.map((root) => <button key={root.path} type="button"
          className={`root-chip${listing.current === root.path ? " active" : ""}`}
          disabled={pending || browsing}
          onClick={() => void browse(root.path)}>{root.label}</button>)}
      </div>

      <div className="folder-list" role="listbox" aria-label="子目录列表">
        {listing.parent && <button type="button" className="folder-row parent-row" disabled={pending || browsing}
          onClick={() => void browse(listing.parent!)}>
          <Icon name="up" size={15} /><span>..（返回上一级）</span>
        </button>}
        {listing.dirs.map((dir) => <button key={dir.path} type="button" className="folder-row"
          disabled={pending || browsing}
          onClick={() => void browse(dir.path)}>
          <Icon name="folder" size={16} />
          <span className="folder-name">{dir.name}</span>
          {dir.media_count > 0 && <small className="folder-badge">{dir.media_count} 个媒体</small>}
        </button>)}
        {!listing.dirs.length && <div className="folder-empty">此目录下没有子文件夹</div>}
      </div>

      <p className="folder-summary">
        {countParts.length
          ? `当前目录直属：${countParts.join(" · ")}（确认后将自动递归扫描至多 3 层子目录）`
          : "确认后将自动扫描该目录及子目录中的视频、音频、图片与脚本文稿，不会修改你的原文件。"}
      </p>
    </>}

    {error && <p className="form-error" role="alert">{error}</p>}

    <div className="dialog-footer">
      {project.workspace_dir && <button type="button" className="plain" disabled={pending} onClick={() => void unbind()}>解除目录绑定</button>}
      <button type="button" onClick={onClose} disabled={pending}>取消</button>
      <button type="button" className="primary" disabled={pending || !pathInput.trim()} onClick={() => void bindCurrent()}>
        {pending ? "正在扫描读取…" : isSameDir ? "重新扫描工作区" : "设为工作区并读取"}
      </button>
    </div>
  </div>;
}
