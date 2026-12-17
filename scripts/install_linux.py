#!/usr/bin/python3
"""Install a release build for the current GNOME user."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")
gi.require_version("WebKit", "6.0")
from gi.repository import GLib

ROOT = Path(__file__).resolve().parents[1]
DESKTOP = ROOT / "desktop/linux"
APP = Path.home() / ".local/opt/Cutline"
SHARE = Path(GLib.get_user_data_dir())
APP_ID = "local.cutline.Cutline"


def install(source, destination, executable=False):
    # Replacing instead of truncating also works while an older version is running.
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as tmp:
        staged = Path(tmp) / destination.name
        if isinstance(source, Path):
            shutil.copyfile(source, staged)
        else:
            staged.write_text(source)
        staged.chmod(0o755 if executable else 0o644)
        staged.replace(destination)


def main():
    core = ROOT / "target/release/cutline"
    if not core.is_file():
        raise SystemExit("请先运行 cargo build --release --locked")
    filmcraft = Path(os.environ.get("FILMCRAFT_CLI") or shutil.which("filmcraft-cli")
                     or shutil.which("filmcraft.cli")
                     or SHARE / "flatpak/app/ai.storyteller.filmcraft/current/active/files/bin/filmcraft-cli")
    if not os.access(filmcraft, os.X_OK):
        raise SystemExit("找不到 FilmCraft，请指定 FILMCRAFT_CLI")
    subprocess.run([filmcraft, "--version"], check=True)
    if not all(shutil.which(name) for name in ("ffmpeg", "ffprobe")):
        raise SystemExit("请先安装 FFmpeg 和 FFprobe")

    install(core, APP / "cutline-core", executable=True)
    install(filmcraft, APP / "filmcraft-cli", executable=True)
    install(ROOT / "LICENSE", APP / "LICENSE")
    install(DESKTOP / "window.js", APP / "window.js")
    launcher = APP / "Cutline"
    install(DESKTOP / "cutline.py", launcher, executable=True)
    icons = SHARE / "icons/hicolor"
    install(DESKTOP / "Cutline.svg", icons / f"scalable/apps/{APP_ID}.svg")
    apps = SHARE / "applications"
    entry = f"{APP_ID}.desktop"
    template = (DESKTOP / entry).read_text()
    command = str(launcher).replace("%", "%%")
    for char in ('\\', '"', '`', '$'):
        command = command.replace(char, "\\" + char)
    install(template.replace("@EXEC@", command.replace("\\", "\\\\")), apps / entry)
    if shutil.which("desktop-file-validate"):
        subprocess.run(["desktop-file-validate", apps / entry], check=True)
    if shutil.which("gtk-update-icon-cache"):
        subprocess.run(["gtk-update-icon-cache", "-qtf", icons], check=True)
    if shutil.which("update-desktop-database"):
        subprocess.run(["update-desktop-database", apps], check=True)
    print(f"已安装 Cutline · {apps / entry}")


if __name__ == "__main__":
    main()
