"""Launch log for download-stats.py: what a launch post did to the counters.

`totals.csv` is collected a little after midnight UTC, so the value dated L is
where a counter stood before a launch posted on L. "Before" is the change from
L-7 to L, "after" from L to L+7. Per-day counts use L-7..L-1 and L..L+6. A
missing day is never read as zero.
"""

import csv
import datetime as dt
import re
import sys
from urllib.parse import urlsplit

FILE = "launches.csv"
FIELDS = ["date", "channel", "url", "note"]
DAYS = 7
# A leading one of these makes a spreadsheet run the cell.
FORMULA = ("=", "+", "-", "@", "＝", "＋", "－", "＠")


def day(text):
    """A strict YYYY-MM-DD date."""
    if not re.fullmatch(r"\d{4}-\d{2}-\d{2}", text or ""):
        raise ValueError(f"date must be YYYY-MM-DD, got {text!r}")
    return dt.date.fromisoformat(text)


def check_url(url):
    ok = url.isprintable() and not any(c.isspace() or c == "`" for c in url)
    if ok:
        parts = urlsplit(url)
        parts.port  # raises ValueError on a bad port
        # No user:password@: the stats branch is public.
        ok = parts.scheme in ("http", "https") and bool(parts.hostname) and "@" not in parts.netloc
    if not ok:
        raise ValueError(f"url must be a plain http(s) address, got {url!r}")
    return url


def cell(name, text):
    text = text.strip(" ")
    if not text.isprintable():
        raise ValueError(f"{name} must be a single line without control characters")
    return "'" + text if text.startswith(FORMULA) else text


def add(directory, date, channel, url, note="", today=None):
    """Append one launch to DIR/launches.csv."""
    today = today or dt.datetime.now(dt.timezone.utc).date()
    if day(date) > today:
        raise ValueError(f"date {date} is in the future (dates are UTC)")
    row = [date, cell("channel", channel), check_url(url), cell("note", note)]
    if not row[1]:
        raise ValueError("channel must not be empty")
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / FILE
    old = path.read_text(encoding="utf-8") if path.exists() else ""
    if any(r.get("date") == date and r.get("url") == url for r in csv.DictReader(old.splitlines())):
        raise ValueError(f"{url} is already logged on {date}")
    with path.open("a", encoding="utf-8", newline="") as f:
        writer = csv.writer(f, lineterminator="\n")
        if not old:
            writer.writerow(FIELDS)
        elif not old.endswith("\n"):
            f.write("\n")
        writer.writerow(row)
    return path


def shown(text):
    # The nightly job prints this inside a ``` fence.
    return "".join(c for c in text or "" if c.isprintable() and c != "`")


def kind(metric):
    if metric.endswith(("stars", "forks", "watchers", "votes")):
        return "level"
    if "recent_downloads" in metric or ".installs_" in metric or metric.startswith("pypi.last_") \
            or metric == "aur.popularity":
        return "rolling"
    return "counter"


def change(points, metric):
    """Change across date-sorted (date, value) points, with what it covers."""
    if len(points) < 2:
        return "no data"
    notes = []
    if kind(metric) == "counter":
        steps = [b[1] - a[1] for a, b in zip(points, points[1:])]
        delta = sum(s for s in steps if s > 0)
        if any(s < 0 for s in steps):
            notes.append("reset")
    else:
        delta = points[-1][1] - points[0][1]
    span = (points[-1][0] - points[0][0]).days
    if span < DAYS:
        notes.append(f"{span}/{DAYS}d")
    delta = round(delta, 2)
    text = f"{int(delta) if delta == int(delta) else delta:+}"
    return f"{text} ({', '.join(notes)})" if notes else text


def per_day(points, start, days):
    """Sum of the reported days in start..start+days-1."""
    found = [v for d, v in points if 0 <= (d - start).days < days]
    if not found:
        return "no data"
    total = sum(found)
    return f"{int(total) if total == int(total) else round(total, 2)} ({len(found)}/{days}d)"


def series(rows):
    out = {}
    for row in rows:
        out.setdefault(row["metric"], []).append((day(row["date"]), float(row["value"])))
    for points in out.values():
        points.sort()
    return out


def launches(rows):
    out = []
    for number, row in enumerate(rows, 2):
        try:
            date = day(row.get("date"))
            if not shown(row.get("channel")):
                raise ValueError("no channel")
        except ValueError as e:
            print(f"{FILE}: skipped row {number}: {shown(str(e))}", file=sys.stderr)
            continue
        out.append((date, shown(row["channel"]), shown(row.get("url")), shown(row.get("note"))))
    return sorted(out)


def report(launch_rows, total_rows, daily_rows):
    """The before/after section of the summary, or "" with nothing logged."""
    logged = launches(launch_rows)
    if not logged:
        return ""
    totals, daily = series(total_rows), series(daily_rows)
    latest = max(points[-1][0] for points in totals.values())
    snapshots = {d for points in totals.values() for d, _ in points}
    week = dt.timedelta(days=DAYS)
    lines = [
        "",
        f"Launches: change in the {DAYS} days before and after (data to {latest}).",
        "(k/7d) = the data covers only k days; reset = a counter shrank, so only its rises are added;",
        "~ = a rolling figure, so this is how it moved, not downloads in the window.",
    ]
    for index, (date, channel, url, note) in enumerate(logged):
        lines += ["", f"{date}  {channel}  {url}"]
        if note:
            lines.append(f"  note: {note}")
        for other, (when, name, _, _) in enumerate(logged):
            gap = (when - date).days
            if other != index and -2 * DAYS < gap < DAYS:
                lines.append(f"  overlaps {name} on {when}: the two effects cannot be told apart")
        # The latest snapshot's own day is not over yet.
        elapsed = max(0, min(DAYS, (latest - date).days))
        if elapsed == 0:
            lines.append("  after: no data yet")
        elif elapsed < DAYS:
            lines.append(f"  after: {elapsed} of {DAYS} days so far")
        if date < latest and date not in snapshots:
            lines.append(f"  no snapshot on {date}: what changed around that day is in neither column")
        lines.append(f"  {'metric':<56}{'before':>18}{'after':>18}")
        for metric, points in sorted(totals.items()):
            before = change([p for p in points if date - week <= p[0] <= date], metric)
            after = change([p for p in points if date <= p[0] <= date + week], metric)
            if before == after == "no data":
                continue
            label = metric + (" ~" if kind(metric) == "rolling" else "")
            lines.append(f"  {shown(label):<56}{before:>18}{after:>18}")
        counts = []
        for metric, points in sorted(daily.items()):
            done = [p for p in points if p[0] < latest]
            before = per_day(done, date - week, DAYS)
            after = per_day(done, date, elapsed) if elapsed else "no data"
            if before != "no data" or after != "no data":
                counts.append(f"  {shown(metric):<56}{before:>18}{after:>18}")
        if counts:
            lines.append("  per-day counts, summed over the days the source reported (k/n):")
            lines += counts
    return "\n".join(lines)
