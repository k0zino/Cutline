import {
  ArrowDownIcon, ArrowUpIcon, ArrowUpRightIcon, ArrowUDownLeftIcon, ArrowUDownRightIcon,
  ArticleIcon, BracketsSquareIcon, CaretDownIcon, CaretRightIcon, CaretUpIcon, ChatCircleIcon, CheckIcon,
  ClockCounterClockwiseIcon, CornersOutIcon, ExportIcon, FilmSlateIcon, FilmStripIcon,
  FolderSimpleIcon, GearSixIcon, ImagesSquareIcon, KeyboardIcon, ListBulletsIcon,
  ImageSquareIcon, MagnifyingGlassIcon, MonitorPlayIcon, PauseIcon, PencilSimpleIcon, PencilSimpleLineIcon, WaveformIcon,
  PlayIcon, PlusIcon, PlusCircleIcon, ScissorsIcon, SelectionIcon, SidebarSimpleIcon,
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
  search: MagnifyingGlassIcon, compose: PencilSimpleLineIcon, add: PlusCircleIcon, open: ArrowUpRightIcon,
  preview: MonitorPlayIcon, media: ImagesSquareIcon, versions: ClockCounterClockwiseIcon,
  latest: ArrowDownIcon, cover: ImageSquareIcon, audio: WaveformIcon,
  transcript: ArticleIcon, captions: SubtitlesIcon, split: SplitHorizontalIcon,
  up: CaretUpIcon, trash: TrashIcon,
};

type Name = keyof typeof icons;

export function Mark({ size = 24 }: { size?: number }) {
  return <svg width={size} height={size} className="mark" viewBox="0 0 32 32" fill="currentColor" aria-hidden="true">
    <path d="M17 3H30L24 10H15a6 6 0 0 0-3.6 10.8l-4.5 5.3A13 13 0 0 1 15 3Z" />
    <path d="M18 12.5h8L12.5 28.4a13 13 0 0 1-3.8-1.3L18 12.5Z" />
    <path d="M21.5 22H30l-6 7H15.5Z" />
  </svg>;
}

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
    <Tooltip.Portal><Tooltip.Content className="tooltip" sideOffset={7}>{label}{shortcut && <kbd>{shortcut}</kbd>}</Tooltip.Content></Tooltip.Portal>
  </Tooltip.Root>;
}
