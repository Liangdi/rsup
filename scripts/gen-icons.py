#!/usr/bin/env python3
"""Builds assets/icon.icns (macOS) and assets/icon.ico (Windows) from the SVGs in assets/.

Needs macOS with Google Chrome, Pillow and iconutil:  python3 scripts/gen-icons.py
"""
import subprocess
import tempfile
from pathlib import Path

from PIL import Image

ASSETS = Path(__file__).resolve().parent.parent / "assets"
CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
MAC_FILL = 0.824  # how much of the canvas the plate takes in the SVGs
WINDOWS_FILL = 0.9  # Windows draws an icon as it is, so the plate comes closer to the edge
SMALL_UNTIL = 48  # up to this many pixels icon-small.svg is drawn instead of icon.svg


def master(name):
    """An SVG rendered at 2048 px; every size is cut from such a master."""
    with tempfile.TemporaryDirectory() as profile, tempfile.TemporaryDirectory() as out:
        subprocess.run(
            [CHROME, "--headless=new", "--disable-gpu", "--hide-scrollbars", f"--user-data-dir={profile}",
             "--default-background-color=00000000", "--window-size=1024,1024", "--force-device-scale-factor=2",
             f"--screenshot={out}/master.png", (ASSETS / name).as_uri()],
            capture_output=True,
        )
        return Image.open(f"{out}/master.png").convert("RGBA")


def cut(masters, pixels, fill):
    image = masters["icon-small.svg" if pixels <= SMALL_UNTIL else "icon.svg"]
    margin = image.width * (1 - MAC_FILL / fill) / 2
    return image.crop((margin, margin, image.width - margin, image.height - margin)).resize(
        (pixels, pixels), Image.Resampling.LANCZOS
    )


def icns(masters):
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "icon.iconset"
        iconset.mkdir()
        for points in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                name = f"icon_{points}x{points}{'@2x' if scale == 2 else ''}.png"
                cut(masters, points * scale, MAC_FILL).save(iconset / name)
        subprocess.run(["iconutil", "-c", "icns", iconset, "-o", ASSETS / "icon.icns"], check=True)


def ico(masters):
    frames = [cut(masters, s, WINDOWS_FILL) for s in (16, 24, 32, 48, 64, 128, 256)]
    frames[-1].save(ASSETS / "icon.ico", format="ICO", sizes=[f.size for f in frames], append_images=frames)


if __name__ == "__main__":
    masters = {name: master(name) for name in ("icon.svg", "icon-small.svg")}
    icns(masters)
    ico(masters)
