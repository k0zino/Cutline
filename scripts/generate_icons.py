"""Regenerate the checked-in desktop icons from the web mark (PyGObject, librsvg, Pillow)."""

from io import BytesIO
from pathlib import Path
from textwrap import indent

import cairo
import gi
from PIL import Image

gi.require_version("Rsvg", "2.0")
from gi.repository import Rsvg

ROOT = Path(__file__).resolve().parents[1]
ICONS = ROOT / "src-tauri/icons"


def main():
    mark = (ROOT / "web/public/favicon.svg").read_text(encoding="utf-8")
    assert 'viewBox="0 0 32 32"' in mark
    paths = mark.split(">", 1)[1].rsplit("</svg>", 1)[0].strip("\n")
    svg = f"""<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
  <defs>
    <linearGradient id="tile" x1=".22" y1="0" x2=".74" y2="1">
      <stop stop-color="#353539"/>
      <stop offset=".55" stop-color="#1c1c20"/>
      <stop offset="1" stop-color="#101014"/>
    </linearGradient>
    <linearGradient id="rim" x2="0" y2="1">
      <stop stop-color="#59585b"/>
      <stop offset="1" stop-color="#252529"/>
    </linearGradient>
  </defs>
  <rect x="8" y="9" width="112" height="112" rx="27" fill="#0c0c0e"/>
  <rect x="8.5" y="7.5" width="111" height="111" rx="26.5" fill="url(#tile)" stroke="url(#rim)"/>
  <g transform="translate(28 21) scale(2.625)">
{indent(paths, '  ')}
  </g>
</svg>
"""
    for path in ["desktop/linux/Cutline.svg", "integrations/workbuddy/connector/icon.svg"]:
        (ROOT / path).write_text(svg, encoding="utf-8")

    source = Rsvg.Handle.new_from_data(svg.encode())
    surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, 1024, 1024)
    box = Rsvg.Rectangle()
    box.width = box.height = 1024
    source.render_document(cairo.Context(surface), box)
    buffer = BytesIO()
    surface.write_to_png(buffer)
    image = Image.open(buffer).convert("RGBA")
    for size, name in [(32, "32x32"), (128, "128x128"), (256, "128x128@2x"), (512, "icon")]:
        image.resize((size, size), Image.Resampling.LANCZOS).save(ICONS / f"{name}.png")
    image.save(ICONS / "icon.ico", sizes=[(n, n) for n in (16, 32, 48, 64, 128, 256)])
    image.save(ICONS / "icon.icns")


if __name__ == "__main__":
    main()
