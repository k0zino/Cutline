import * as Menu from "@radix-ui/react-dropdown-menu";
import { useEffect, useState } from "react";
import { assetPath, coverPath, folderBasename, type Entry } from "./api";
import { Icon, IconButton, Mark } from "./Icon";
import { ResizeHandle } from "./Workspace";

const themes = { system: "跟随系统", light: "浅色", dark: "深色" } as const;
export type Theme = keyof typeof themes;
export type Panel = "settings" | "rename" | "keys" | "workspace";

interface Props {
  entries: Entry[];
  current?: string;
  expanded: boolean;
  busy: boolean;
  disabled: boolean;
  theme: Theme;
  onTheme: (theme: Theme) => void;
  onToggle: () => void;
  onOpen: (id?: string) => void;
  onPanel: (panel: Panel) => void;
}

export function Navigation({ entries, current, expanded, busy, disabled, theme, onTheme, onToggle, onOpen, onPanel }: Props) {
  const [query, setQuery] = useState<string | null>(null);
  const results = !query ? entries : entries.filter((entry) => entry.name.toLowerCase().includes(query.trim().toLowerCase()));

  useEffect(() => {
    setQuery(null);
  }, [current, expanded]);

  return <>
    {expanded && <button className="nav-scrim" type="button" aria-label="关闭项目侧栏" onClick={onToggle} />}
    <nav className={`navigation ${expanded ? "expanded" : "rail"}`} aria-label="剪辑项目">
      <div className="nav-head">
        <Menu.Root modal={false}>
          <Menu.Trigger className="brand" aria-label="Cutline" title="Cutline 菜单">
            <Mark size={28} />
            {expanded && <><span>Cutline</span><Icon name="down" size={13} /></>}
          </Menu.Trigger>
          <Menu.Portal>
            <Menu.Content className="menu" align="start" sideOffset={6}>
              <Menu.Item className="menu-item" onSelect={() => onPanel("settings")}><Icon name="settings" />模型设置</Menu.Item>
              <Menu.Item className="menu-item" disabled={busy || disabled} onSelect={() => onPanel("workspace")}><Icon name="folder" />工作区目录</Menu.Item>
              <Menu.Item className="menu-item" disabled={busy || disabled} onSelect={() => onPanel("rename")}><Icon name="edit" />重命名项目</Menu.Item>
              <Menu.Item className="menu-item" onSelect={() => onPanel("keys")}><Icon name="keys" />键盘快捷键</Menu.Item>
              <Menu.Separator className="menu-divider" />
              <Menu.Label className="menu-label">外观</Menu.Label>
              <Menu.RadioGroup value={theme} onValueChange={(value) => onTheme(value as Theme)}>
                {Object.entries(themes).map(([value, label]) =>
                  <Menu.RadioItem className="menu-item" value={value} key={value}>
                    {label}<Menu.ItemIndicator><Icon name="done" size={16} /></Menu.ItemIndicator>
                  </Menu.RadioItem>,
                )}
              </Menu.RadioGroup>
            </Menu.Content>
          </Menu.Portal>
        </Menu.Root>
        {expanded && <IconButton label="切换项目侧栏" shortcut="Ctrl B" icon="left" size={20} onClick={onToggle} />}
      </div>
      {expanded ? <>
        <button className="new-project" type="button" disabled={disabled} onClick={() => onOpen()}>
          <Icon name="plus" weight="bold" size={17} />新建剪辑
        </button>
        <div className="nav-heading">
          {query === null ? <>
            <span>最近项目</span>
            <IconButton label="搜索项目" icon="search" size={17} onClick={() => setQuery("")} />
          </> : <>
            <input className="project-search" autoFocus aria-label="搜索项目" placeholder="搜索项目"
              value={query} onChange={(event) => setQuery(event.target.value)}
              onKeyDown={(event) => {
                if (event.nativeEvent.isComposing) return;
                if (event.key === "Enter" && results[0]) onOpen(results[0].id);
                if (event.key === "Escape") {
                  event.stopPropagation();
                  setQuery(null);
                }
              }} />
            <IconButton label="关闭搜索" icon="close" size={17} onClick={() => setQuery(null)} />
          </>}
        </div>
        <ul className="project-list">
          {results.map((entry) => <li key={entry.id}>
            <button className="project-row" type="button" aria-current={entry.id === current ? "page" : undefined}
              aria-label={entry.name} title={entry.name} disabled={disabled} onClick={() => onOpen(entry.id)}>
              {entry.cover_id || entry.cover_asset
                ? <img src={entry.cover_id ? coverPath(entry.id, entry.cover_id) : `${assetPath(entry.id, entry.cover_asset!)}/poster`} loading="lazy" alt="" />
                : <span className="empty-cover"><Icon name="file" size={19} /></span>}
              <span className="project-copy">
                <strong>{entry.name}</strong>
                <small>{[
                  entry.workspace_dir ? folderBasename(entry.workspace_dir) : "",
                  entry.asset_count ? `${entry.asset_count} 个素材 · ${entry.version_count} 个版本` : "空项目",
                ].filter(Boolean).join(" · ")}</small>
              </span>
              {entry.id === current && busy && <span className="status-dot working" />}
            </button>
          </li>)}
          {!results.length && !!query && <li className="no-results">没有匹配的项目</li>}
        </ul>
      </> : <div className="rail-actions">
        <IconButton label="新建剪辑" icon="plus" size={21} disabled={disabled} onClick={() => onOpen()} />
        <IconButton label="切换项目侧栏" shortcut="Ctrl B" icon="left" size={21} onClick={onToggle} />
      </div>}
      <div className="nav-footer">
        {expanded ? <>
          <button type="button" disabled={!current} onClick={() => onPanel("keys")}><Icon name="keys" size={19} />键盘快捷键</button>
          <button type="button" disabled={!current} onClick={() => onPanel("settings")}><Icon name="settings" size={19} />模型设置</button>
        </> : <>
          <IconButton icon="keys" size={20} label="键盘快捷键" disabled={!current} onClick={() => onPanel("keys")} />
          <IconButton icon="settings" size={20} label="设置模型" disabled={!current} onClick={() => onPanel("settings")} />
        </>}
      </div>
    </nav>
    {expanded && <ResizeHandle side="nav" />}
  </>;
}
