import { useEffect, useMemo, useState } from "react";
import {
  assetPath, clipEnd, request, stamp, transcriptPath,
  type Asset, type Caption, type EditAction, type Project, type Revision, type Selection, type Transcript,
} from "./api";
import { Icon } from "./Icon";
import type { PreviewTab, Target } from "./Preview";

interface Props {
  project: Project;
  source?: Asset;
  version?: Revision;
  disabled: boolean;
  onTarget: (target: Target, frame?: number, play?: boolean) => void;
  onSelect: (selection: Selection | null) => void;
  onCompose: () => void;
  onEdit: (action: EditAction, selection: Selection) => void;
  onManualEdit: (payload: Record<string, unknown>) => void;
  onTab: (tab: PreviewTab) => void;
}

export function TranscriptPanel({
  project, source, version, disabled, onTarget, onSelect, onCompose, onEdit, onManualEdit, onTab,
}: Props) {
  const defaultAsset = source?.id
    ?? version?.clips[0]?.asset_id
    ?? project.assets.find(a => a.has_audio)?.id
    ?? project.assets[0]?.id
    ?? "";
  const [assetId, setAssetId] = useState(defaultAsset);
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
    if (!currentRev || !transcript || !asset) return;
    const captions: Caption[] = [];
    for (const clip of currentRev.clips) {
      if (clip.asset_id !== asset.id) continue;
      const speed = clip.speed ?? 1;
      for (const seg of transcript.segments) {
        const ovStart = Math.max(clip.in_frame, seg.start_frame);
        const ovEnd = Math.min(clip.out_frame, seg.end_frame);
        if (ovEnd <= ovStart) continue;
        const tlStart = Math.max(0, clip.start_frame + Math.round((ovStart - clip.in_frame) / speed));
        const tlEnd = Math.min(
          currentRev.frames,
          clipEnd(clip),
          Math.max(tlStart + 1, clip.start_frame + Math.round((ovEnd - clip.in_frame) / speed)),
        );
        const text = seg.text.trim();
        if (!text || tlEnd <= tlStart) continue;
        captions.push({
          start_frame: tlStart,
          end_frame: tlEnd,
          text,
          style: "subtitle",
          position: "bottom",
          color: "white",
          size: 100,
        });
        if (captions.length >= 256) break;
      }
      if (captions.length >= 256) break;
    }
    if (!captions.length) {
      setNotice("当前成片时间线中未使用这段素材的对白片段");
      return;
    }
    setNotice("");
    onManualEdit({ action: "captions", captions });
  }

  if (!project.assets.length) {
    return <div className="assets-empty">
      <Icon name="transcript" size={20} />
      <span>导入含原声的视频后，可在此转写台词并按文字剪辑</span>
    </div>;
  }

  return <div className="transcript-panel">
    <div className="transcript-bar">
      <select aria-label="选择素材" value={assetId} onChange={(e) => setAssetId(e.target.value)}>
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
        disabled={disabled || running || !asset?.has_audio}
        onClick={() => void runTranscribe(!!transcript)}>
        {running ? "转写中…" : transcript ? "重新转写" : "转写对白"}
      </button>
    </div>

    {notice && <p className="studio-error" role="alert">{notice}</p>}

    {loading && !transcript && <p className="studio-note">正在读取缓存台词…</p>}

    {!loading && !transcript && !running && <div className="transcript-empty">
      <p className="studio-note">
        {asset?.has_audio
          ? "点击「转写对白」提取带精确帧号时间戳的口播文稿。优先使用本机 faster-whisper / whisper，未安装时自动回退云端转写。"
          : "当前选中的素材不含原声音轨，请选择其他有对白的视频素材。"}
      </p>
    </div>}

    {transcript && <>
      <div className="transcript-tools">
        <div className="transcript-search">
          <Icon name="search" size={15} />
          <input value={query} aria-label="搜索台词" placeholder="搜索台词关键词…"
            onChange={(e) => setQuery(e.target.value)} />
        </div>
        {currentRev && <button type="button" disabled={disabled || running} onClick={applySubtitles}>
          <Icon name="captions" size={16} />一键生成字幕轨
        </button>}
      </div>
      <div className="transcript-meta">
        <span>{transcript.segments.length} 句对白</span>
        {transcript.language && <><span className="separator">·</span><span>{transcript.language}</span></>}
        <span className="separator">·</span><span>{transcript.engine}</span>
      </div>
      <ul className="transcript-list" aria-label="对白列表">
        {filtered.map((seg) => {
          const range: Selection = { asset_id: assetId, start_frame: seg.start_frame, end_frame: seg.end_frame };
          return <li key={seg.id} className="transcript-item">
            <button type="button" className="transcript-body" onClick={() => {
              onTarget({ kind: "asset", id: assetId }, seg.start_frame, true);
              onSelect(range);
              onTab("monitor");
            }}>
              <span className="transcript-time time">
                {rate ? `${stamp(seg.start_frame, rate, true)} – ${stamp(seg.end_frame, rate, true)}`
                  : `${(seg.start_ms / 1000).toFixed(1)}s`}
              </span>
              <span className="transcript-text">{seg.text}</span>
            </button>
            <div className="transcript-actions">
              <button type="button" className="plain" title="引用这段台词到对话" onClick={() => {
                onSelect(range);
                onCompose();
              }}><Icon name="chat" size={14} /></button>
              <button type="button" className="plain" title="添加到时间线" disabled={disabled}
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
