#!/usr/bin/env python3
"""Draw the picture at the top of the README and of the documentation site from a real backtest report.

    stockwise backtest sma-cross --symbols AAPL --size 25% --from 2021-12-06 --report aapl.html
    python3 assets/banner.py aapl.html

Writes banner-light.svg and banner-dark.svg (README) and chart.svg (site, coloured by site/theme.css).
The lines and the percentages are those of the report. Standard library only.
"""

import re
import sys
from pathlib import Path

ASSETS = Path(__file__).resolve().parent
WIDTH, HEIGHT = 880, 400
# The colours of `stockwise dashboard`.
LIGHT = {"ink": "#1b1c26", "soft": "#5b5e70", "line": "#c9ccd8", "idea": "#257de0", "hold": "#d9541a", "index": "#747789"}
DARK = {"ink": "#eceef6", "soft": "#a5a9bf", "line": "#3c4056", "idea": "#4a9be8", "hold": "#f2774f", "index": "#8d91a8"}
FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', 'Helvetica Neue', Arial, 'Liberation Sans', sans-serif"


def read(report: str) -> tuple[dict[str, list[tuple[float, float]]], dict[str, float]]:
    """The three lines of the report's first chart, and their returns in percent."""
    chart = report.split("Return in percent since the start", 1)[1].split("</svg>", 1)[0]
    lines = {}
    for name, number in (("idea", 0), ("hold", 1), ("index", 2)):
        points = re.search(rf'class="c c{number}" points="([^"]+)"', chart)
        if not points:
            sys.exit(f"no line c{number} in the report: is it from `backtest --report` on one US or Indian share?")
        lines[name] = [tuple(map(float, p.split(","))) for p in points[1].split()]
    text = re.sub(r"<[^>]+>", " ", report)
    returns = {}
    for name, label in (("idea", "This strategy"), ("hold", "Buy and hold"), ("index", r"S&amp;P 500 with dividends")):
        returns[name] = float(re.search(rf"{label}\s+(-?[\d,.]+)%", text)[1].replace(",", ""))
    return lines, returns


def paths(lines, left, right, top, bottom):
    """An SVG path for each line, thinned to one point for every 3 units, and where each one ends."""
    points = [p for line in lines.values() for p in line]
    x0, x1 = min(p[0] for p in points), max(p[0] for p in points)
    y0, y1 = min(p[1] for p in points), max(p[1] for p in points)
    out, ends = {}, {}
    for name, line in lines.items():
        drawn, last = [], None
        for x, y in line:
            px = left + (x - x0) / (x1 - x0) * (right - left)
            py = top + (y - y0) / (y1 - y0) * (bottom - top)
            if last is None or px - last >= 3 or (x, y) == line[-1]:
                drawn.append(f"{px:.0f} {py:.1f}")
                last = px
        out[name], ends[name] = "M" + "L".join(drawn), py
    return out, ends


def label(name, returns):
    return {"hold": "Doing nothing", "index": "S&amp;P 500", "idea": "The idea"}[name], f"{returns[name]:+.0f}%"


def banner(lines, returns, c) -> str:
    drawn, ends = paths(lines, 0, 700, 92, 366)
    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {HEIGHT}" role="img" '
        'aria-label="StockWise: know if your trading idea beats doing nothing">',
        f'<g font-family="{FONT}">',
        # The prompt and the rising dots of logo.svg.
        f'<path d="M3 14l13 11-13 11" fill="none" stroke="{c["idea"]}" stroke-width="6" stroke-linecap="round" stroke-linejoin="round"/>',
        f'<path d="M24 37h18" stroke="{c["hold"]}" stroke-width="6" stroke-linecap="round"/>',
        f'<text x="56" y="36" font-size="30" font-weight="650" fill="{c["ink"]}">StockWise</text>',
        f'<g font-size="50" font-weight="750" letter-spacing="-1.4" fill="{c["ink"]}">'
        '<text x="0" y="112">Know if your trading</text><text x="0" y="168">idea beats doing</text><text x="0" y="224">nothing.</text></g>',
    ]
    for name, width in (("index", 2), ("hold", 3.5), ("idea", 3.5)):
        parts.append(f'<path d="{drawn[name]}" fill="none" stroke="{c[name]}" stroke-width="{width}" stroke-linejoin="round"/>')
    for name in ("hold", "index", "idea"):
        words, number = label(name, returns)
        y = ends[name]
        parts.append(f'<text x="712" y="{y + 2:.0f}" font-size="24" font-weight="700" fill="{c[name]}">{number}</text>')
        parts.append(f'<text x="712" y="{y + 25:.0f}" font-size="21" fill="{c["soft"]}">{words}</text>')
    return "\n".join(parts + ["</g>", "</svg>"]) + "\n"


def chart(lines, returns) -> str:
    """Without colours: the page that includes it has the classes."""
    drawn, ends = paths(lines, 0, 560, 24, 300)
    parts = [
        '<svg class="sw-chart" viewBox="0 0 720 320" role="img" aria-label="'
        f'A real backtest: the idea returned {returns["idea"]:.0f}%, doing nothing {returns["hold"]:.0f}%, '
        f'the S&amp;P 500 {returns["index"]:.0f}%">'
    ]
    for name in ("index", "hold", "idea"):
        parts.append(f'<path class="sw-{name}" d="{drawn[name]}"/>')
    for name in ("hold", "index", "idea"):
        words, number = label(name, returns)
        parts.append(f'<text class="sw-{name}" x="572" y="{ends[name] + 2:.0f}">{number}</text>')
        parts.append(f'<text class="sw-name" x="572" y="{ends[name] + 24:.0f}">{words}</text>')
    return "\n".join(parts + ["</svg>"]) + "\n"


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    lines, returns = read(Path(sys.argv[1]).read_text())
    (ASSETS / "banner-light.svg").write_text(banner(lines, returns, LIGHT))
    (ASSETS / "banner-dark.svg").write_text(banner(lines, returns, DARK))
    (ASSETS / "chart.svg").write_text(chart(lines, returns))


if __name__ == "__main__":
    main()
