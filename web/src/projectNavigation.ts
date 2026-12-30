import type { Entry } from "./api";

export function folderBasename(raw?: string | null): string {
  if (!raw) return "";
  const trimmed = raw.replace(/[\\/]+$/, "");
  return trimmed.slice(Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\")) + 1);
}

export function sidebarLayout(desktop: boolean, roomForThree: boolean, preview: boolean,
  preference: string | null, drawerOpen: boolean) {
  // A narrow window can borrow space for a drawer, but never changes the
  // layout the user picked when the panels fit side by side.
  const drawer = !desktop || (preview && !roomForThree);
  const pinned = preference === "open" || (preference !== "closed" && !preview);
  return { drawer, open: drawer ? drawerOpen : pinned };
}

export function findProjects(entries: Entry[], query: string) {
  const words = query.toLowerCase().trim().split(/\s+/);
  if (!words[0]) return entries;
  return entries.filter(entry => {
    const text = `${entry.name} ${folderBasename(entry.workspace_dir)}`.toLowerCase();
    return words.every(word => text.includes(word));
  });
}
