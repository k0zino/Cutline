import { useEffect, useState } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import { fcpxmlPath, fetchPreviewStatus, moviePath, srtPath, type PreviewState, type Revision } from "./api";
import { Icon, IconButton } from "./Icon";
import { previewPollInterval } from "./previewState";

// An export can target a different revision from the player. Check the file
// when the menu opens, including for older projects with no preview record.
function MovieItem({ projectId, versionId }: { projectId: string; versionId: string }) {
  const [state, setState] = useState<PreviewState | "checking" | "unavailable">("checking");
  useEffect(() => {
    const controller = new AbortController();
    let timer: number | undefined;
    async function check() {
      try {
        const status = await fetchPreviewStatus(projectId, versionId, controller.signal);
        if (controller.signal.aborted) return;
        setState(status.state);
        const delay = previewPollInterval(status);
        if (delay !== null) timer = window.setTimeout(check, delay);
      } catch {
        if (!controller.signal.aborted) setState("unavailable");
      }
    }
    void check();
    return () => {
      controller.abort();
      window.clearTimeout(timer);
    };
  }, [projectId, versionId]);

  if (state === "playable") return <Menu.Item asChild>
    <a className="menu-item" aria-label="导出 MP4" download href={`${moviePath(projectId, versionId)}?download=true`}>
      <Icon name="video" />成片视频<small>MP4</small>
    </a>
  </Menu.Item>;
  const reason = {
    checking: "正在检查预览…", saved: "尚未生成预览", pending: "预览已排队", generating: "预览生成中…",
    failed: "预览不可用", unavailable: "无法检查预览",
  }[state];
  return <Menu.Item disabled className="menu-item">
    <Icon name="video" />{reason}<small>MP4</small>
  </Menu.Item>;
}

export function ExportMenu({ projectId, version }: { projectId: string; version?: Revision }) {
  return <Menu.Root modal={false}>
    <Menu.Trigger className="export" aria-label="导出" disabled={!version}
      aria-description={version ? `导出第 ${version.number} 版` : undefined}
      title={version ? undefined : "生成剪辑版本后即可导出"}>
      <Icon name="download" size={17} /><span>导出</span><Icon name="down" size={12} />
    </Menu.Trigger>
    {version && <Menu.Portal>
      <Menu.Content className="menu export-menu" align="end" sideOffset={8} collisionPadding={10}>
        <Menu.Label className="menu-label">导出第 {version.number} 版</Menu.Label>
        <MovieItem key={version.id} projectId={projectId} versionId={version.id} />
        {!!version.captions?.length && <Menu.Item asChild>
          <a className="menu-item" aria-label="导出 SRT 字幕" download href={srtPath(projectId, version.id)}>
            <Icon name="captions" />字幕文件<small>SRT</small>
          </a>
        </Menu.Item>}
        <Menu.Item asChild>
          <a className="menu-item" aria-label="导出 FCPXML 工程" download href={fcpxmlPath(projectId, version.id)}>
            <Icon name="timeline" />剪辑工程<small>FCPXML</small>
          </a>
        </Menu.Item>
      </Menu.Content>
    </Menu.Portal>}
  </Menu.Root>;
}

// Native downloads have no browser download shelf and can finish after a
// project change. Show only the destination reported by the desktop shell.
type DownloadResult = { success: boolean; name: string | null; directory: string | null };

export function DownloadNotice() {
  const [result, setResult] = useState<DownloadResult | null>(null);
  useEffect(() => {
    function finished(event: Event) {
      const detail = (event as CustomEvent<DownloadResult>).detail;
      if (typeof detail?.success === "boolean") setResult(detail);
    }
    window.addEventListener("cutline:download", finished);
    return () => window.removeEventListener("cutline:download", finished);
  }, []);
  useEffect(() => {
    if (!result?.success) return;
    const timer = window.setTimeout(() => setResult(null), 6000);
    return () => window.clearTimeout(timer);
  }, [result]);

  if (!result) return null;
  return <div className="download-notice" role={result.success ? "status" : "alert"}>
    {result.success && <Icon name="done" weight="bold" />}
    <div>{result.success ? <>
      <strong>已导出{result.name && ` ${result.name}`}</strong>
      {result.directory && <small>{result.directory}</small>}
    </> : <>
      <strong>未能确认导出</strong>
      <small>请检查下载目录、可用空间和写入权限。</small>
    </>}</div>
    <IconButton icon="close" label="关闭导出提示" onClick={() => setResult(null)} />
  </div>;
}
