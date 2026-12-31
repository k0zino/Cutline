import * as Menu from "@radix-ui/react-dropdown-menu";
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { assetPath, coverPath, type Entry } from "./api";
import { Icon, IconButton, Mark, modifier } from "./Icon";
import { findProjects, folderBasename } from "./projectNavigation";
import { ResizeHandle } from "./Workspace";

const themes = { system: "跟随系统", light: "浅色", dark: "深色" } as const;
export type Theme = keyof typeof themes;
export type Panel = "settings" | "rename" | "keys" | "workspace";

interface Props {
  entries: Entry[];
  current?: string;
  drawer: boolean;
  busy: boolean;
  disabled: boolean;
  theme: Theme;
  onTheme: (theme: Theme) => void;
  autoHide: boolean;
  onAutoHide: (enabled: boolean) => void;
  onToggle: () => void;
  onSearch: () => void;
  onOpen: (id?: string) => void;
  onPanel: (panel: Panel) => void;
}

export function ProjectToggle({ expanded, onToggle }: { expanded: boolean; onToggle: () => void }) {
  return <IconButton className="sidebar-toggle" icon="left" size={21} shortcut="Ctrl B"
    label={expanded ? "隐藏项目侧栏" : "展开项目侧栏"} aria-label="切换项目侧栏"
    aria-expanded={expanded} aria-controls={expanded ? "projects" : undefined}
    aria-keyshortcuts="Control+b Meta+b" onClick={onToggle} />;
}

function projectInfo(entry: Entry) {
  return [
    folderBasename(entry.workspace_dir),
    entry.asset_count ? `${entry.asset_count} 个素材` : "空项目",
    entry.version_count ? `${entry.version_count} 个版本` : "",
  ].filter(Boolean).join(" · ");
}

function ProjectCover({ entry }: { entry: Entry }) {
  const src = entry.cover_id ? coverPath(entry.id, entry.cover_id)
    : entry.cover_asset ? `${assetPath(entry.id, entry.cover_asset)}/poster` : null;
  const [failed, setFailed] = useState<string>();
  return src && src !== failed
    ? <img src={src} loading="lazy" decoding="async" fetchPriority="low" alt="" onError={() => setFailed(src)} />
    : <span className="empty-cover"><Icon name="file" size={17} /></span>;
}

function ProjectSummary({ entry }: { entry: Entry }) {
  const info = projectInfo(entry);
  return <>
    <ProjectCover entry={entry} />
    <span className="project-copy">
      <strong>{entry.name}</strong>
      <small title={info}>{info}</small>
    </span>
  </>;
}

function ProjectDialog({ className, label, onClose, children }: {
  className: string; label: string; onClose: () => void; children: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const dialog = ref.current!;
    dialog.showModal();
    return () => dialog.close();
  }, []);
  return <dialog className={className} aria-label={label} ref={ref}
    onCancel={event => { event.preventDefault(); onClose(); }}
    onClick={event => { if (event.target === event.currentTarget) onClose(); }}>
    {children}
  </dialog>;
}

export function Navigation({ entries, current, drawer, busy, disabled, theme, onTheme, autoHide, onAutoHide,
  onToggle, onOpen, onSearch, onPanel }: Props) {
  // Keep the menu inside the native modal layer when the sidebar floats.
  const [container, setContainer] = useState<HTMLElement | null>(null);
  const content = (
    <nav className="navigation" ref={drawer ? setContainer : undefined} id="projects" aria-label="剪辑项目">
      <div className="nav-head">
        <Menu.Root modal={false}>
          <Menu.Trigger className="brand" aria-label="Cutline">
            <Mark size={28} /><span>Cutline</span><Icon name="down" size={12} />
          </Menu.Trigger>
          <Menu.Portal container={container}>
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
              <Menu.Separator className="menu-divider" />
              <Menu.CheckboxItem className="menu-item" checked={autoHide} onCheckedChange={onAutoHide}>
                预览时自动收起侧栏<Menu.ItemIndicator><Icon name="done" size={16} /></Menu.ItemIndicator>
              </Menu.CheckboxItem>
            </Menu.Content>
          </Menu.Portal>
        </Menu.Root>
        <ProjectToggle expanded onToggle={onToggle} />
      </div>
      <button className="nav-action new-project" type="button" disabled={disabled} onClick={() => onOpen()}>
        <Icon name="new" size={18} />新建剪辑
      </button>
      <button className="nav-action" type="button" aria-label="搜索项目" aria-keyshortcuts="Control+k Meta+k"
        aria-haspopup="dialog" disabled={disabled} onClick={onSearch}>
        <Icon name="search" size={17} />搜索项目<kbd>{modifier} K</kbd>
      </button>
      <h2 className="nav-heading">最近项目</h2>
      <ul className="project-list">
        {entries.map((entry) => <li key={entry.id}>
          <button className="project-row" type="button" aria-current={entry.id === current ? "page" : undefined}
            aria-label={entry.name} title={`${entry.name} · ${projectInfo(entry)}`} disabled={disabled} onClick={() => onOpen(entry.id)}>
            <ProjectCover entry={entry} />
            <span className="project-copy"><strong>{entry.name}</strong></span>
            {entry.id === current && busy ? <span className="status-dot working" />
              : entry.version_count > 0 && <small className="nav-version">{entry.version_count} 版</small>}
          </button>
        </li>)}
      </ul>
      <div className="nav-footer">
        <button type="button" className="nav-action" disabled={!current} onClick={() => onPanel("settings")}>
          <Icon name="settings" size={17} />模型设置
        </button>
        <IconButton icon="keys" label="键盘快捷键" shortcut="Ctrl /" size={19} disabled={!current} onClick={() => onPanel("keys")} />
      </div>
    </nav>
  );
  return drawer
    ? <ProjectDialog className="nav-drawer" label="项目侧栏" onClose={onToggle}>{content}</ProjectDialog>
    : <>{content}<ResizeHandle side="nav" /></>;
}

export function ProjectSearch({ entries, current, onOpen, onClose }: Pick<Props, "entries" | "current" | "onOpen"> & {
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [index, setIndex] = useState(0);
  const results = findProjects(entries, query);
  const selected = results[index];
  const active = useRef<HTMLLIElement>(null);
  useLayoutEffect(() => {
    active.current?.scrollIntoView({ block: "nearest" });
  }, [selected?.id]);

  return <ProjectDialog className="project-switcher" label="搜索项目" onClose={onClose}>
    <div className="switcher-input">
      <Icon name="search" size={21} />
      <input role="combobox" aria-label="搜索项目" placeholder="搜索项目或工作区文件夹…" autoComplete="off"
        aria-expanded aria-controls="project-results" aria-autocomplete="list"
        aria-activedescendant={selected && `result-${selected.id}`} value={query}
        onChange={event => { setQuery(event.target.value); setIndex(0); }}
        onKeyDown={event => {
          if (event.nativeEvent.isComposing || !results.length) return;
          if (event.key === "Enter" && selected) onOpen(selected.id);
          else if (event.key === "ArrowDown") setIndex((index + 1) % results.length);
          else if (event.key === "ArrowUp") setIndex((index + results.length - 1) % results.length);
          else return;
          event.preventDefault();
        }} />
      <button type="button" aria-label="关闭搜索" onClick={onClose}><Icon name="close" /></button>
    </div>
    <ul className="project-list" id="project-results" role="listbox" aria-label="匹配的项目">
      {results.map((entry, i) => <li key={entry.id} className="project-row" id={`result-${entry.id}`}
        role="option" aria-selected={i === index} ref={i === index ? active : null}
        onMouseMove={() => setIndex(i)} onMouseDown={event => event.preventDefault()} onClick={() => onOpen(entry.id)}>
        <ProjectSummary entry={entry} />
        {entry.id === current && <span className="current-label">当前</span>}
      </li>)}
    </ul>
    {!results.length && <p role="status" className="no-results">没有匹配的项目</p>}
    <div className="switcher-hints"><kbd>↑ ↓</kbd>选择<kbd>Enter</kbd>打开<kbd>Esc</kbd>关闭</div>
  </ProjectDialog>;
}
