#!/usr/bin/env python3
"""Generate pause-on-mic's Quiet Wave icon assets.

    python assets/icon.py

Writes icon.svg, icon-small.svg, app.png (256px), and multi-resolution app.ico
using ImageMagick (`magick`).
"""

import math
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).parent
SMALL, LARGE = (16, 24, 32, 48), (64, 128, 256)

TILE = ("#2A2D32", "#17191D")
BARS = ("#F0ECE4", "#D4CEC2")
TICKS = ("#E57A54", "#C85835")


def squircle(x: float, y: float, s: float, n: float = 5, steps: int = 240) -> str:
    """Superellipse tile with continuous corner curvature."""
    pts = []
    for i in range(steps):
        t = 2 * math.pi * i / steps
        c, d = math.cos(t), math.sin(t)
        px = abs(c) ** (2 / n) * math.copysign(1, c)
        py = abs(d) ** (2 / n) * math.copysign(1, d)
        pts.append((x + s / 2 + px * s / 2, y + s / 2 + py * s / 2))
    return "M" + " L".join(f"{a:.1f},{b:.1f}" for a, b in pts) + "Z"


def quiet_wave_svg(*, small: bool = False) -> str:
    if small:
        # Slightly bolder geometry so all four pills stay crisp at 16-32px inside app.ico.
        bars_geom = (
            '<rect x="358" y="232" width="122" height="560" rx="61" fill="url(#bars)"/>'
            '<rect x="544" y="232" width="122" height="560" rx="61" fill="url(#bars)"/>'
        )
        ticks_geom = (
            '<rect x="166" y="396" width="112" height="232" rx="56" fill="url(#ticks)"/>'
            '<rect x="746" y="396" width="112" height="232" rx="56" fill="url(#ticks)"/>'
        )
    else:
        bars_geom = (
            '<rect x="372" y="280" width="112" height="464" rx="56" fill="url(#bars)"/>'
            '<rect x="540" y="280" width="112" height="464" rx="56" fill="url(#bars)"/>'
        )
        ticks_geom = (
            '<rect x="196" y="424" width="96" height="176" rx="48" fill="url(#ticks)"/>'
            '<rect x="732" y="424" width="96" height="176" rx="48" fill="url(#ticks)"/>'
        )

    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024"><defs>'
        '<linearGradient id="tile" x1="0" y1="0" x2="0" y2="1">'
        f'<stop offset="0" stop-color="{TILE[0]}"/><stop offset="1" stop-color="{TILE[1]}"/>'
        "</linearGradient>"
        '<linearGradient id="rim" x1="0" y1="0" x2="0" y2="1">'
        '<stop offset="0" stop-color="#FFFFFF" stop-opacity=".16"/>'
        '<stop offset=".45" stop-color="#FFFFFF" stop-opacity="0"/>'
        "</linearGradient>"
        '<linearGradient id="bars" x1="0" y1="0" x2="0" y2="1">'
        f'<stop offset="0" stop-color="{BARS[0]}"/><stop offset="1" stop-color="{BARS[1]}"/>'
        "</linearGradient>"
        '<linearGradient id="ticks" x1="0" y1="0" x2="0" y2="1">'
        f'<stop offset="0" stop-color="{TICKS[0]}"/><stop offset="1" stop-color="{TICKS[1]}"/>'
        "</linearGradient>"
        '<filter id="lift" x="-12%" y="-12%" width="124%" height="134%">'
        '<feGaussianBlur in="SourceAlpha" stdDeviation="10"/><feOffset dy="12" result="b"/>'
        '<feFlood flood-color="#05080F" flood-opacity=".55"/><feComposite in2="b" operator="in"/>'
        '<feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge>'
        "</filter></defs>"
        f'<path fill="url(#tile)" d="{squircle(32, 32, 960)}"/>'
        f'<path fill="none" stroke="url(#rim)" stroke-width="10" d="{squircle(37, 37, 950)}"/>'
        f'<g filter="url(#lift)">{ticks_geom}{bars_geom}</g>'
        "</svg>\n"
    )


def render(svg: Path, size: int, out: Path) -> None:
    subprocess.run(
        ["magick", "-background", "none", "-density", "96", str(svg), "-resize", f"{size}x{size}", str(out)],
        check=True,
    )


def build(dst: Path = HERE) -> None:
    dst.mkdir(parents=True, exist_ok=True)
    icon_svg = dst / "icon.svg"
    small_svg = dst / "icon-small.svg"
    icon_svg.write_text(quiet_wave_svg(small=False), encoding="utf-8", newline="\n")
    small_svg.write_text(quiet_wave_svg(small=True), encoding="utf-8", newline="\n")

    tmp = dst / ".icon-build"
    tmp.mkdir(exist_ok=True)
    jobs = [
        (small_svg if size in SMALL else icon_svg, size, tmp / f"{size}.png")
        for size in SMALL + LARGE
    ]
    jobs.append((icon_svg, 256, dst / "app.png"))
    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(lambda job: render(*job), jobs))

    layers = [str(tmp / f"{size}.png") for size in SMALL + LARGE]
    subprocess.run(["magick", *layers, str(dst / "app.ico")], check=True)

    for f in tmp.iterdir():
        f.unlink()
    tmp.rmdir()
    print("wrote icon.svg, icon-small.svg, app.png, app.ico")


if __name__ == "__main__":
    build()
