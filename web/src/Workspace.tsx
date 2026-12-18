import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { projectPath, request, type Health, type ModelCatalog, type PiModel, type Project } from "./api";
import { Icon } from "./Icon";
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

const headings = { settings: "模型设置", rename: "重命名项目", keys: "键盘快捷键" };

export function WorkspaceDialog({ panel, health, project, onHealth, onRename, onClose }: {
  panel: Panel;
  health: Health;
  project: Project;
  onHealth: (health: Health) => void;
  onRename: (project: Project) => void;
  onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const isPi = panel === "settings" && health.runtime === "pi";
  const [catalog, setCatalog] = useState<ModelCatalog | null>(null);
  const [selectedKey, setSelectedKey] = useState(() =>
    health.pi_provider && health.model ? `${health.pi_provider}/${health.model}` : health.model
  );
  const [thinking, setThinking] = useState(health.thinking_level ?? "high");

  useEffect(() => {
    const element = dialog.current!;
    element.showModal();
    const input = element.querySelector<HTMLElement>("select, input");
    input?.focus();
    if (input instanceof HTMLInputElement) input.select();
    return () => element.close();
  }, []);

  useEffect(() => {
    if (!isPi) return;
    let active = true;
    void request<ModelCatalog>("/api/models").then((next) => {
      if (!active) return;
      setCatalog(next);
      if (next.provider && next.model) setSelectedKey(`${next.provider}/${next.model}`);
      else if (next.model) setSelectedKey(next.model);
      if (next.thinking_level) setThinking(next.thinking_level);
    }).catch(() => {});
    return () => { active = false; };
  }, [isPi]);

  const groupedModels = useMemo(() => {
    const map = new Map<string, PiModel[]>();
    for (const m of catalog?.models ?? []) {
      const list = map.get(m.provider) ?? [];
      list.push(m);
      map.set(m.provider, list);
    }
    return Array.from(map.entries());
  }, [catalog]);

  const activePiModel = useMemo(() => {
    const [provider, ...rest] = selectedKey.split("/");
    const id = rest.join("/");
    return catalog?.models.find((m) => m.provider === provider && m.id === id);
  }, [catalog, selectedKey]);

  const thinkingLevels = activePiModel?.thinking_levels ?? catalog?.thinking_levels ?? ["off", "low", "medium", "high"];

  async function save(data: FormData, reset: boolean) {
    setPending(true);
    setError("");
    try {
      if (panel === "settings") {
        if (reset) {
          onHealth(await request<Health>("/api/model", { action: "reset" }));
        } else if (isPi) {
          const rawModel = String(data.get("model_choice") || data.get("model") || "").trim();
          const slash = rawModel.indexOf("/");
          const provider = slash > 0 ? rawModel.slice(0, slash) : undefined;
          const model = slash > 0 ? rawModel.slice(slash + 1) : rawModel;
          const imageModel = String(data.get("image_model") || "").trim() || undefined;
          const key = String(data.get("key") || "");
          onHealth(await request<Health>("/api/model", {
            action: "set",
            provider,
            model,
            thinking_level: thinking,
            image_model: imageModel,
            key,
          }));
        } else {
          onHealth(await request<Health>("/api/model", {
            action: "set", model: data.get("model"), image_model: data.get("image_model"), key: data.get("key"),
          }));
        }
      } else if (panel === "rename") {
        onRename(await request<Project>(`${projectPath(project.id)}/name`, { name: data.get("name") }));
      }
      onClose();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "保存失败");
      setPending(false);
    }
  }

  return <dialog ref={dialog} className="workspace-dialog" aria-labelledby="dialog-title"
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
    {panel === "keys" ? <Shortcuts /> : <form onSubmit={(event) => {
      event.preventDefault();
      if (!pending) void save(new FormData(event.currentTarget), false);
    }}>
      {panel === "settings" ? (isPi ? <>
        <p className="model-origin">运行引擎 <span className="time">{health.model_origin}</span></p>
        {groupedModels.length > 0 ? <label>对话模型
          <select name="model_choice" value={selectedKey} onChange={(e) => {
            const val = e.target.value;
            setSelectedKey(val);
            const [prov, ...rest] = val.split("/");
            const id = rest.join("/");
            const found = catalog?.models.find((m) => m.provider === prov && m.id === id);
            if (found && !found.thinking_levels.includes(thinking)) {
              setThinking(found.thinking_levels.at(-1) ?? "off");
            }
          }}>
            {groupedModels.map(([provider, list]) => <optgroup key={provider} label={provider}>
              {list.map((m) => <option key={`${m.provider}/${m.id}`} value={`${m.provider}/${m.id}`}>
                {m.name || m.id}{m.input.includes("image") ? "" : "（无视觉）"}
              </option>)}
            </optgroup>)}
          </select>
        </label> : <label>模型 ID（provider/model）<input name="model" autoComplete="off" spellCheck={false}
          maxLength={128} defaultValue={selectedKey} placeholder="例如 opencode-go/kimi-k3" required /></label>}
        <label>思考强度
          <select name="thinking_level" value={thinkingLevels.includes(thinking) ? thinking : thinkingLevels[0]}
            onChange={(e) => setThinking(e.target.value)}>
            {thinkingLevels.map((level) => <option key={level} value={level}>{level}</option>)}
          </select>
        </label>
        <details className="optional-settings">
          <summary>封面 AI 底图设置（可选）</summary>
          <label>封面生图模型<input name="image_model" autoComplete="off" spellCheck={false} maxLength={128} defaultValue={health.image_model} /></label>
          <label>Images API 密钥<input type="password" name="key" autoComplete="off" maxLength={4096}
            placeholder="仅使用「AI 底图」时需要，留空沿用" /></label>
        </details>
        <p>由本机 Pi 驱动，复用 Pi 已配置的模型、登录态与通用工具（read / write / edit / shell）。</p>
      </> : <>
        <p className="model-origin">Responses API <span className="time">{health.model_origin}</span></p>
        <label>模型 ID<input name="model" autoComplete="off" spellCheck={false} maxLength={128} defaultValue={health.model} required /></label>
        <label>封面生图模型<input name="image_model" autoComplete="off" spellCheck={false} maxLength={128} defaultValue={health.image_model} required /></label>
        <label>API 密钥<input type="password" name="key" autoComplete="off" maxLength={4096}
          required={!health.model_ready} placeholder={health.model_ready ? "已配置，留空沿用当前密钥" : "输入密钥"} /></label>
        <p>设置对本机工作区的下一轮对话生效。密钥仅保存在服务内存中，重启后恢复启动配置。</p>
      </>) : <label>项目名称<input name="name" maxLength={64} defaultValue={project.name} required autoComplete="off" /></label>}
      {error && <p className="form-error" role="alert">{error}</p>}
      <div className="dialog-footer">
        {panel === "settings" && <button type="button" className="plain" disabled={pending}
          onClick={() => void save(new FormData(), true)}>恢复启动配置</button>}
        <button type="button" onClick={onClose} disabled={pending}>取消</button>
        <button type="submit" className="primary" disabled={pending}>保存</button>
      </div>
    </form>}
  </dialog>;
}

function Shortcuts() {
  const mod = /Mac/.test(navigator.platform) ? "⌘" : "Ctrl";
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
    {row("项目侧栏", `${mod} + B`)}
    {row("预览侧栏", `${mod} + Shift + B`)}
    {row("键盘快捷键", `${mod} + /`)}
  </>;
}
