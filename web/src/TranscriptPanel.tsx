import { useEffect, useMemo, useState } from "react";
import {
  assetPath, request, stamp, transcriptPath,
  type Asset, type EditAction, type Project, type Revision, type Selection, type Transcript,
} from "./api";
import { Icon } from "./Icon";
import type { Target } from "./Preview";

interface Props {
  project: Project;
  maxCaptions: number;
  source?: Asset;
  version?: Revision;
  selection: Selection | null;
  disabled: boolean;
  onTarget: (target: Target, frame?: number, play?: boolean, endFrame?: number) => void;
  onSelect: (selection: Selection | null) => void;
  onCompose: (range: Selection) => void;
  onEdit: (action: EditAction, selection: Selection) => void;
  onManualEdit: (payload: Record<string, unknown>) => void;
}

export function TranscriptPanel({
  project, maxCaptions, source, version, selection, disabled, onTarget, onSelect, onCompose, onEdit, onManualEdit,
}: Props) {
  const defaultAsset = source?.id
    ?? version?.clips[0]?.asset_id
    ?? project.assets.find(a => a.has_audio)?.id
    ?? project.assets[0]?.id
    ?? "";
  const [assetId, setAssetId] = useState(defaultAsset);
  const [mode, setMode] = useState("merge");
  const [language, setLanguage] = useState("");
  const [query, setQuery] = useState("");
  const [transcript, setTranscript] = useState<Transcript | null>(null);
  const [loading, setLoading] = useState(false);
  const [running, setRunning] = useState(false);
  const [notice, setNotice] = useState("");

  useEffect(() => {
    if (!project.assets.some(a => a.id === assetId)) {
      setAssetId(defaultAsset);
    }
  }, [project.assets, assetId, defaultAsset]);

  useEffect(() => {
    if (!assetId) {
      setTranscript(null);
      return;
    }
    const controller = new AbortController();
    setLoading(true);
    setTranscript(null);
    setMode("merge");
    setNotice("");
    void request<Transcript | null>(transcriptPath(project.id, assetId), undefined, controller.signal)
      .then((data) => { if (!controller.signal.aborted) setTranscript(data); })
      .catch(() => { if (!controller.signal.aborted) setTranscript(null); })
      .finally(() => { if (!controller.signal.aborted) setLoading(false); });
    return () => controller.abort();
  }, [project.id, assetId]);

  const asset = project.assets.find(a => a.id === assetId);
  const currentRev = project.revisions.find(r => r.id === project.current);
  const rate = project.rate;

  const filtered = useMemo(() => {
    const segs = transcript?.segments ?? [];
    const needle = query.trim().toLowerCase();
    if (!needle) return segs;
    return segs.filter(s => s.text.toLowerCase().includes(needle));
  }, [transcript, query]);

  async function runTranscribe(force = false) {
    if (!asset || running || disabled) return;
    setRunning(true);
    setNotice("");
    try {
      const body: { language?: string; force?: boolean } = {};
      if (language) body.language = language;
      if (force) body.force = true;
      const result = await request<Transcript>(`${assetPath(project.id, asset.id)}/transcribe`, body);
      setTranscript(result);
    } catch (reason) {
      setNotice(reason instanceof Error ? reason.message : "转写失败，请重试");
    } finally {
      setRunning(false);
    }
  }

  function applySubtitles() {
    if (!currentRev || !transcript || !asset || loading) return;
    setNotice("");
    onManualEdit({ action: "generate_captions", asset_id: asset.id, caption_mode: mode });
  }

  if (!project.assets.length) {
    return <div className="assets-empty">
      <Icon name="transcript" size={20} />
      <span>导入含原声的视频后，可在此转写台词并按文字剪辑</span>
    </div>;
  }

  return <div className="transcript-panel">
    <div className="transcript-bar">
      <select aria-label="选择素材" disabled={running} value={assetId} onChange={(e) => setAssetId(e.target.value)}>
        {project.assets.map(a => <option key={a.id} value={a.id}>
          {a.name}{a.has_audio ? "" : "（无原声）"}
        </option>)}
      </select>
      <select aria-label="语言" value={language} onChange={(e) => setLanguage(e.target.value)}>
        <option value="">自动语言</option>
        <option value="zh">中文</option>
        <option value="en">English</option>
        <option value="ja">日本語</option>
      </select>
      <button type="button" className={transcript ? "plain" : "studio-primary"}
        disabled={disabled || loading || running || !asset?.has_audio}
        onClick={() => void runTranscribe(!!transcript)}>
        {running ? "转写中…" : transcript ? "重新转写" : "转写对白"}
      </button>
    </div>

    {notice && <p className="studio-error" role="alert">{notice}</p>}

    {loading && !transcript && <p className="studio-note">正在读取缓存台词…</p>}

    {!loading && !transcript && !running && <div className="transcript-empty">
      <p className="studio-note">
        {asset?.has_audio
          ? "点击「转写对白」，之后点任意一句就能回看和引用。"
          : "这段素材没有原声，请选择有对白的视频。"}
      </p>
      {asset?.has_audio && <details className="optional-settings">
        <summary>本地引擎和模型要求</summary>
        <p className="studio-note">仅使用本机 faster-whisper / whisper-cli / whisper。请先安装其中一个引擎并准备好模型。
          本机引擎或模型不可用时返回结构化失败，不会自动回退到云端或下载模型。</p>
      </details>}
    </div>}

    {transcript && <>
      <div className="transcript-tools">
        <div className="transcript-search">
          <Icon name="search" size={15} />
          <input value={query} aria-label="搜索台词" placeholder="搜索台词关键词…"
            onChange={(e) => setQuery(e.target.value)} />
        </div>
        {currentRev && <div className="caption-mode">
          <button type="button" disabled={disabled || running || loading} onClick={applySubtitles}>
            <Icon name="captions" size={16} />{mode === "merge" ? (currentRev.captions?.length ? "补充字幕" : "一键生成字幕轨")
              : mode === "replace" ? "更新本素材字幕" : "重建全部对白字幕"}
          </button>
          <select aria-label="字幕生成方式" value={mode} disabled={disabled || running}
            onChange={e => setMode(e.target.value)}>
            <option value="merge">仅补充缺失字幕</option>
            <option value="replace">替换本素材自动字幕</option>
            <option value="rebuild">从全部台词重建对白字幕</option>
          </select>
          <Icon name="down" size={13} />
        </div>}
      </div>
      {currentRev && mode !== "merge" && <p className="studio-note">
        {mode === "replace" ? "将替换本素材自动生成的字幕，包括之后的修改。"
          : "将使用所有素材的已缓存台词替换全片对白字幕，保留标题和标注。"}
      </p>}
      {currentRev && transcript.segments.length + (currentRev.captions?.length ?? 0) >= 256 &&
        <p className="studio-note">长字幕将分批处理，每版最多 {maxCaptions} 条。超出上限会停止生成并保留原版。</p>}
      <div className="transcript-meta">
        <span>{transcript.segments.length} 句对白</span>
        {transcript.language && <><span className="separator">·</span><span>{transcript.language}</span></>}
        <span className="separator">·</span><span>{transcript.engine}</span>
      </div>
      <ul className="transcript-list" aria-label="对白列表">
        {filtered.map((seg) => {
          const range: Selection = { asset_id: assetId, start_frame: seg.start_frame, end_frame: seg.end_frame };
          const selected = selection && "asset_id" in selection && selection.asset_id === assetId
            && selection.start_frame === seg.start_frame && selection.end_frame === seg.end_frame;
          return <li key={seg.id} className="transcript-item">
            <button type="button" className="transcript-body" aria-current={selected || undefined} onClick={() => {
              onTarget({ kind: "asset", id: assetId }, seg.start_frame, true, seg.end_frame);
              onSelect(range);
            }}>
              <span className="transcript-time time">
                {rate ? `${stamp(seg.start_frame, rate, true)} – ${stamp(seg.end_frame, rate, true)}`
                  : `${(seg.start_ms / 1000).toFixed(1)}s`}
              </span>
              <span className="transcript-text">{seg.text}</span>
            </button>
            <div className="transcript-actions">
              <button type="button" className="plain" title="引用这段台词到对话" aria-label="引用这段台词到对话"
                onClick={() => onCompose(range)}><Icon name="chat" size={14} /></button>
              <button type="button" className="plain" title="添加到时间线" aria-label="添加这句台词到时间线" disabled={disabled}
                onClick={() => onEdit("append", range)}>
                <Icon name="plus" size={14} />
              </button>
            </div>
          </li>;
        })}
        {!filtered.length && <li className="studio-note">没有匹配的台词</li>}
      </ul>
    </>}
  </div>;
}
