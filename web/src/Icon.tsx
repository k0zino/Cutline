import {
  ArrowDownIcon, ArrowUpIcon, ArrowUpRightIcon, ArrowUDownLeftIcon, ArrowUDownRightIcon,
  ArticleIcon, BracketsSquareIcon, CaretDownIcon, CaretRightIcon, CaretUpIcon, ChatCircleIcon, CheckIcon,
  ClockCounterClockwiseIcon, CornersOutIcon, ExportIcon, FilmSlateIcon, FilmStripIcon,
  FolderSimpleIcon, GearSixIcon, ImagesSquareIcon, KeyboardIcon, LightbulbIcon, ListBulletsIcon,
  ImageSquareIcon, MagnifyingGlassIcon, MonitorPlayIcon, NotePencilIcon, PauseIcon, PencilSimpleIcon, WaveformIcon,
  PlayIcon, PlusIcon, ScissorsIcon, SelectionIcon, SidebarSimpleIcon,
  SkipBackIcon, SkipForwardIcon, SpeakerHighIcon, SpeakerSlashIcon, SplitHorizontalIcon, StopIcon,
  SubtitlesIcon, TrashIcon, UploadSimpleIcon, XIcon, type IconWeight,
} from "@phosphor-icons/react";
import * as Tooltip from "@radix-ui/react-tooltip";
import type { ButtonHTMLAttributes } from "react";

const icons = {
  back: SkipBackIcon, forward: SkipForwardIcon, settings: GearSixIcon, edit: PencilSimpleIcon,
  redo: ArrowUDownRightIcon, cut: ScissorsIcon, chat: ChatCircleIcon, keys: KeyboardIcon,
  keep: BracketsSquareIcon, close: XIcon, done: CheckIcon, down: CaretDownIcon, download: ExportIcon,
  file: FilmSlateIcon, folder: FolderSimpleIcon, fullscreen: CornersOutIcon, left: SidebarSimpleIcon,
  mute: SpeakerSlashIcon, panel: SidebarSimpleIcon, pause: PauseIcon, play: PlayIcon, plus: PlusIcon,
  range: SelectionIcon, right: CaretRightIcon, send: ArrowUpIcon, stop: StopIcon, timeline: ListBulletsIcon,
  undo: ArrowUDownLeftIcon, upload: UploadSimpleIcon, video: FilmStripIcon, volume: SpeakerHighIcon,
  search: MagnifyingGlassIcon, open: ArrowUpRightIcon, new: NotePencilIcon,
  preview: MonitorPlayIcon, media: ImagesSquareIcon, versions: ClockCounterClockwiseIcon,
  latest: ArrowDownIcon, cover: ImageSquareIcon, audio: WaveformIcon,
  transcript: ArticleIcon, captions: SubtitlesIcon, split: SplitHorizontalIcon,
  up: CaretUpIcon, trash: TrashIcon, idea: LightbulbIcon, article: ArticleIcon,
};

type Name = keyof typeof icons;

const markUrl = document.querySelector<HTMLLinkElement>('link[rel="icon"]')?.href ?? "/favicon.svg";

export function Mark({ size = 24 }: { size?: number }) {
  return <img width={size} height={size} className="mark" src={markUrl} alt="" draggable={false} />;
}

export const modifier = /Mac/.test(navigator.platform) ? "⌘" : "Ctrl";

export function Icon({ name, size = 18, weight = "regular" }: { name: Name; size?: number; weight?: IconWeight }) {
  const Glyph = icons[name];
  return <Glyph className={`icon-${name}`} size={size} weight={weight} aria-hidden="true" />;
}

export function IconButton({ label, icon, size, weight, shortcut, className = "", ...props }: ButtonHTMLAttributes<HTMLButtonElement> & {
  label: string;
  icon: Name;
  size?: number;
  weight?: IconWeight;
  shortcut?: string;
}) {
  const button = <button type="button" className={`icon-button ${className}`} aria-label={label} {...props}>
    <Icon name={icon} size={size} weight={weight} />
  </button>;
  if (props.disabled) return button;
  return <Tooltip.Root>
    <Tooltip.Trigger asChild>{button}</Tooltip.Trigger>
    <Tooltip.Portal><Tooltip.Content className="tooltip" sideOffset={7}>{label}{shortcut && <kbd>{shortcut.replace(/^Ctrl/, modifier)}</kbd>}</Tooltip.Content></Tooltip.Portal>
  </Tooltip.Root>;
}
