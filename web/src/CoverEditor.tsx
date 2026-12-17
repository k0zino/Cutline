import { useEffect, useRef, useState } from "react";
import { coverPath, projectPath, request, stamp, type Asset, type Design, type Project, type Revision, type UpdateProject } from "./api";
import { Icon, IconButton } from "./Icon";
import { Filmstrip } from "./Timeline";

const formats = { "16:9": [1920, 1080], "3:4": [1080, 1440], "1:1": [1440, 1440], "9:16": [1080, 1920] } as const;
const positions = ["左上", "上中", "右上", "左中", "居中", "右中", "左下", "下中", "右下"];
const inks = { white: "白色", cream: "奶油色", black: "黑色" } as const;

export function newDesign(project: Project, media: Asset | Revision | undefined, playheads: Map<string, number>): Design | null {
  const image = project.artwork.at(-1);
  if (!media && !image) return null;
  return {
    background: media ? { kind: "clips" in media ? "timeline" : "source", id: media.id, frame: playheads.get(media.id) ?? 0 }
      : { kind: "image", id: image!.id },
    ratio: (media ?? image!).width < (media ?? image!).height ? "9:16" : "16:9",
    title: /^剪辑 \d+$/.test(project.name) ? "" : project.name.split(" · ")[0].slice(0, 40),
    subtitle: "", font: "sans", color: "white",
    position: 6, size: 100, zoom: 100, focus_x: 50, focus_y: 50,
  };
}

function savedCover(project: Project, design: Design) {
  const key = JSON.stringify(design);
  return [...project.covers].reverse().find(cover => JSON.stringify(cover.design) === key);
}

interface Props {
  project: Project;
  design: Design | null;
  disabled: boolean;
  update: UpdateProject;
  onDesign: (design: Design) => void;
}

export function CoverActions({ project, design, disabled, update }: Props) {
  if (!design) return null;
  const saved = savedCover(project, design);
  const dimensions = formats[design.ratio].join(" × ");
  async function save(download: boolean) {
    if (!design) return;
    const next = await update("covers", design);
    const cover = next?.covers.at(-1);
    if (download && cover) window.location.assign(`${coverPath(project.id, cover.id)}?download=true`);
  }
  const label = <><Icon name="download" size={17} /><span>导出 JPG</span></>;
  return <div className="top-actions cover-actions">
    {saved ? <a className="button export" aria-label="导出 JPG" title={`导出封面 · ${dimensions}`}
      href={`${coverPath(project.id, saved.id)}?download=true`}>{label}</a> : <>
      <button className="plain" disabled={disabled} type="button" onClick={() => void save(false)}>保存封面</button>
      <button type="button" className="export" aria-label="导出 JPG" disabled={disabled} title={`保存并导出 · ${dimensions}`}
        onClick={() => void save(true)}>{label}</button>
    </>}
  </div>;
}

export function CoverEditor({ project, design, disabled, update, onDesign, model, onSettings, playheads }: Props & {
  model: string | null; onSettings: () => void; playheads: Map<string, number>;
}) {
  const [prompt, setPrompt] = useState("");
  const [creating, setCreating] = useState(false);
  const [running, setRunning] = useState(false);
  const abort = useRef<AbortController | null>(null);
  useEffect(() => () => abort.current?.abort(), []);

  async function generate() {
    if (!model) { onSettings(); return; }
    if (!prompt.trim() || disabled) return;
    setRunning(true);
    abort.current = new AbortController();
    const next = await update("artwork/generate", { prompt, ratio: design?.ratio ?? "16:9" }, abort.current.signal);
    abort.current = null;
    setRunning(false);
    if (next) {
      onDesign({ ...(design ?? newDesign(next, undefined, playheads)!),
        background: { kind: "image", id: next.artwork.at(-1)!.id }, zoom: 100, focus_x: 50, focus_y: 50 });
      setCreating(false);
    }
  }

  const bg = design?.background;
  const video = bg?.kind === "timeline" ? project.revisions.find(v => v.id === bg.id)
    : project.assets.find(a => a.id === bg?.id);
  const saved = design && savedCover(project, design);
  const change = (patch: Partial<Design>) => { if (design) onDesign({ ...design, ...patch }); };
  return <div className="cover-editor">
    {design && <CoverCanvas project={project} design={design} change={change} />}
    <div className="studio-line source-line">
      {design && <select aria-label="封面底图" value={design.background.id} onChange={(event) => {
        const id = event.target.value;
        const media = [...project.revisions, ...project.assets].find(item => item.id === id);
        change({ background: media
          ? { kind: "clips" in media ? "timeline" : "source", id, frame: playheads.get(id) ?? 0 }
          : { kind: "image", id }, zoom: 100, focus_x: 50, focus_y: 50 });
      }}>
        {[...project.revisions].reverse().map(v => <option key={v.id} value={v.id}>第 {v.number} 版{v.id === project.current ? " · 当前" : ""}</option>)}
        {project.assets.map(a => <option key={a.id} value={a.id}>{a.name}</option>)}
        {project.artwork.map(a => <option key={a.id} value={a.id}>{a.model ? "AI · " : ""}{a.name}</option>)}
      </select>}
      {video && bg && bg.kind !== "image" && project.rate && <>
        <span className="time">{stamp(bg.frame, project.rate, true)}</span>
        <button type="button" className="plain use-playhead" disabled={!playheads.has(bg.id) || bg.frame === playheads.get(bg.id)}
          onClick={() => change({ background: { ...bg, frame: playheads.get(bg.id) ?? 0 } })}>取播放帧</button>
      </>}
      {!design && <span>导入视频或图片作为底图</span>}
      <button type="button" className="plain push-end" aria-expanded={creating} disabled={running}
        onClick={() => setCreating(!creating)}>AI 底图<Icon name="down" size={13} /></button>
    </div>
    {creating && <form className="generate" onSubmit={event => { event.preventDefault(); void generate(); }}>
      <textarea value={prompt} maxLength={1500} aria-label="描述底图" disabled={running}
        placeholder="描述画面、构图和光线，标题稍后单独排版…" onChange={event => setPrompt(event.target.value)} />
      <div className="studio-line"><span>{model ?? "需要配置模型"} · 只发送描述</span>
        {running ? <button type="button" className="push-end" onClick={() => abort.current?.abort()}>停止生成</button>
          : <button type="submit" className="push-end studio-primary" disabled={disabled || (!!model && !prompt.trim())}>
            {model ? "生成底图" : "配置模型"}</button>}
      </div>
    </form>}
    {design && <>
      {video && bg && bg.kind !== "image" && <div className="frame-picker">
        <Filmstrip key={bg.id} path={`${projectPath(project.id)}/timeline/${bg.kind === "source" ? "asset" : "version"}/${bg.id}`}
          total={video.frames} segments={[{ start: 0, end: video.frames, title: "", id: null }]} />
        <input type="range" min={0} max={video.frames - 1} aria-label="选择封面帧" value={bg.frame}
          onChange={event => change({ background: { ...bg, frame: event.target.valueAsNumber } })} />
      </div>}
      <div className="cover-layout">
        <div className="studio-line">
          <div className="switch-group" aria-label="画幅">
            {(Object.keys(formats) as Design["ratio"][]).map(ratio => <button key={ratio} type="button"
              aria-pressed={ratio === design.ratio} onClick={() => change({ ratio })}>{ratio}</button>)}
          </div>
          <label className="zoom-control push-end">缩放<input type="range" min="100" max="200" value={design.zoom}
            onChange={e => change({ zoom: e.target.valueAsNumber })} /></label>
          <IconButton icon="undo" size={16} label="重置取景" disabled={design.zoom === 100 && design.focus_x === 50 && design.focus_y === 50}
            onClick={() => change({ zoom: 100, focus_x: 50, focus_y: 50 })} />
        </div>
        <div className="title-fields">
          <div>
            <textarea rows={design.title.includes("\n") ? 2 : 1} value={design.title} placeholder="标题" aria-label="封面标题" maxLength={40}
              onChange={event => change({ title: event.target.value.split("\n").slice(0, 2).join("\n") })} />
            <input placeholder="副标题（可选）" value={design.subtitle} maxLength={64} aria-label="封面副标题"
              onChange={event => change({ subtitle: event.target.value })} />
          </div>
          <div className="alignment" role="group" aria-label="文字位置">
            {positions.map((label, position) => <button key={position} type="button" title={label} aria-label={label}
              aria-pressed={position === design.position} onClick={() => change({ position })}><span /></button>)}
          </div>
        </div>
        <div className="studio-line">
          <div className="switch-group" aria-label="字体">
            <button type="button" aria-pressed={design.font === "sans"} onClick={() => change({ font: "sans" })}>黑体</button>
            <button type="button" aria-pressed={design.font === "serif"} onClick={() => change({ font: "serif" })}>宋体</button>
          </div>
          <div className="ink-picker">
            {(Object.keys(inks) as Design["color"][]).map(color => <button key={color} type="button" aria-label={inks[color]}
              className={color} aria-pressed={design.color === color} onClick={() => change({ color })} />)}
          </div>
          <label className="zoom-control push-end">字号<input type="range" min="60" max="140" value={design.size}
            onChange={e => change({ size: e.target.valueAsNumber })} /></label>
        </div>
      </div>
      {project.covers.length > 0 && <div className="cover-history">
        <span>已保存</span>
        {project.covers.slice().reverse().map((c, index) => <button type="button" aria-label={`封面 ${c.number}`} key={c.id}
          aria-pressed={c.id === saved?.id} onClick={() => onDesign(c.design)}>
          <img loading={index < 6 ? "eager" : "lazy"} src={coverPath(project.id, c.id)} alt="" />
        </button>)}
      </div>}
    </>}
  </div>;
}

function CoverCanvas({ project, design, change }: {
  project: Project; design: Design; change: (patch: Partial<Design>) => void;
}) {
  const [proof, setProof] = useState({ key: "", image: "", error: "" });
  const [pending, setPending] = useState(false);
  const requestRef = useRef<AbortController | null>(null);
  const key = JSON.stringify(design);
  const saved = savedCover(project, design);
  const preview = saved ? coverPath(project.id, saved.id) : proof.image;
  const busy = !saved && key !== proof.key;
  const error = !saved && !busy && proof.error;
  const [w, h] = formats[design.ratio];
  const src = [...project.assets, ...project.revisions, ...project.artwork].find(a => a.id === design.background.id)
    ?? { width: w, height: h };
  const scale = Math.min(src.width / w, src.height / h) * 100 / design.zoom;
  const dx = src.width / (w * scale) - 1;
  const dy = src.height / (h * scale) - 1;
  const movable = dx > 0.001 || dy > 0.001;
  const start = useRef<{ x: number; y: number; left: number; top: number } | null>(null);
  useEffect(() => () => requestRef.current?.abort(), []);
  // Keep a single render in flight while dragging. Skip intermediate pointer
  // positions and render the newest crop as soon as the previous image arrives.
  useEffect(() => {
    if (saved) {
      requestRef.current?.abort();
      setPending(false);
      setProof({ key, image: coverPath(project.id, saved.id), error: "" });
      return;
    }
    if (pending || !busy) return;
    const controller = new AbortController();
    requestRef.current = controller;
    setPending(true);
    void request<string>(`${projectPath(project.id)}/covers/preview`, design, controller.signal)
      .then(jpg => {
        if (!controller.signal.aborted) setProof({ key, image: `data:image/jpeg;base64,${jpg}`, error: "" });
      })
      .catch(reason => {
        if (!controller.signal.aborted) setProof(prev => ({ ...prev, key, error: reason.message }));
      })
      .finally(() => { if (!controller.signal.aborted) setPending(false); });
  }, [project.id, key, saved?.id, pending, busy]);
  return <div className="cover-stage">
    <div className="cover-canvas" data-movable={movable} title={`${w} × ${h}${movable ? " · 拖动取景" : ""}`}
      style={{ aspectRatio: `${w}/${h}`, width: `min(100%, max(${180 * w / h}px, (100dvh - 472px) * ${w / h}))` }}
      onPointerDown={e => {
        if (!movable || e.button !== 0) return;
        e.currentTarget.setPointerCapture(e.pointerId);
        start.current = { x: e.clientX, y: e.clientY, left: design.focus_x, top: design.focus_y };
      }}
      onPointerMove={e => {
        const drag = start.current;
        if (!drag || !e.currentTarget.hasPointerCapture(e.pointerId)) return;
        const clamp = (n: number) => Math.max(0, Math.min(100, Math.round(n)));
        change({
          focus_x: dx > 0.001 ? clamp(drag.left - (e.clientX - drag.x) * 100 / e.currentTarget.clientWidth / dx) : 50,
          focus_y: dy > 0.001 ? clamp(drag.top - (e.clientY - drag.y) * 100 / e.currentTarget.clientHeight / dy) : 50,
        });
      }}
      onLostPointerCapture={() => { start.current = null; }}>
      {preview && <img src={preview} draggable={false} alt="封面预览" />}
    </div>
    {error ? <span className="cover-error" role="alert">{error}</span>
      : busy && <span className="canvas-spec" role="status" aria-label="正在更新封面"><span className="status-dot working" /></span>}
  </div>;
}
