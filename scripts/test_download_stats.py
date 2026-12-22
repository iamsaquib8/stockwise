import contextlib
import csv
import datetime as dt
import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import launch_log as ll  # noqa: E402

spec = importlib.util.spec_from_file_location("download_stats", HERE / "download-stats.py")
ds = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ds)

TODAY = dt.date(2026, 3, 31)


def rows(metric, values):
    """values: {day of March 2026: value}"""
    return [{"date": f"2026-03-{d:02}", "metric": metric, "value": str(v)} for d, v in values.items()]


def launch(day, channel="HN", **extra):
    return {"date": f"2026-03-{day:02}", "channel": channel, "url": "https://example.com/p", "note": "", **extra}


def line(out, metric):
    return " ".join(next(l for l in out.splitlines() if l.strip().startswith(metric)).split())


STEADY = {d: d for d in range(1, 16)}  # +1 a day


class Report(unittest.TestCase):
    def report(self, totals, launches=None, daily=()):
        return ll.report(launches or [launch(8)], totals, list(daily))

    def test_before_and_after(self):
        values = {d: d if d <= 8 else 8 + 3 * (d - 8) for d in range(1, 16)}
        out = self.report(rows("x.downloads", values))
        self.assertEqual(line(out, "x.downloads"), "x.downloads +7 +21")
        self.assertNotIn("so far", out)

    def test_missing_days_are_not_zero(self):
        values = {d: 100 + d for d in range(1, 16) if d not in (1, 4, 15)}
        out = self.report(rows("x.downloads", values))
        self.assertEqual(line(out, "x.downloads"), "x.downloads +6 (6/7d) +6 (6/7d)")
        out = self.report(rows("x.downloads", {d: v for d, v in STEADY.items() if d != 8}))
        self.assertIn("no snapshot on 2026-03-08", out)

    def test_metric_that_starts_after_the_launch(self):
        out = self.report(rows("a", STEADY) + rows("new.asset", {11: 5, 12: 9}))
        self.assertEqual(line(out, "new.asset"), "new.asset no data +4 (1/7d)")

    def test_reset_and_star_decrease(self):
        values = {1: 10, 8: 20, 10: 25, 11: 2, 15: 6}
        out = self.report(rows("x.downloads", values) + rows("github.stars", {1: 9, 8: 9, 15: 7})
                          + rows("crates.recent_downloads_90d", {1: 50, 8: 40, 15: 45}))
        self.assertEqual(line(out, "x.downloads"), "x.downloads +10 +9 (reset)")
        self.assertEqual(line(out, "github.stars"), "github.stars +0 -2")
        self.assertEqual(line(out, "crates.recent"), "crates.recent_downloads_90d ~ -10 +5")

    def test_so_far_and_today(self):
        totals = rows("a", {d: d for d in range(1, 12)})
        out = self.report(totals)
        self.assertIn("after: 3 of 7 days so far", out)
        self.assertEqual(line(out, "a "), "a +7 +3 (3/7d)")
        out = self.report(totals, [launch(11)])
        self.assertIn("after: no data yet", out)
        self.assertEqual(line(out, "a "), "a +7 no data")

    def test_per_day_counts(self):
        # Day 9 is absent from the source; day 11 is the collection day, still partial.
        daily = rows("x.daily", {7: 2, 8: 3, 10: 4, 11: 99})
        out = self.report(rows("a", {1: 1, 11: 2}), daily=daily)
        self.assertEqual(line(out, "x.daily"), "x.daily 2 (1/7d) 7 (2/3d)")

    def test_overlap(self):
        totals = rows("a", {d: d for d in range(1, 32)})
        out = self.report(totals, [launch(1, "old"), launch(14, "new")])
        self.assertIn("overlaps old on 2026-03-01", out)  # its after week is new's before week
        self.assertNotIn("overlaps new", out)
        out = self.report(totals, [launch(5, "HN"), launch(5, "Reddit")])
        self.assertIn("overlaps Reddit", out)
        self.assertIn("overlaps HN", out)
        self.assertNotIn("overlaps", self.report(totals, [launch(1, "a"), launch(15, "b")]))

    def test_hand_edited_rows(self):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            out = self.report(rows("a", STEADY), [launch(8, note="``` \x1b[31m"), {"date": "8 March"}])
        self.assertIn("skipped row 3", err.getvalue())
        self.assertNotIn("`", out)
        self.assertNotIn("\x1b", out)


class Add(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = pathlib.Path(tmp.name)

    def add(self, date="2026-03-31", channel="HN", url="https://example.com/a?x=1,2", note=""):
        return ll.add(self.dir, date, channel, url, note, today=TODAY)

    def read(self):
        with (self.dir / ll.FILE).open(newline="") as f:
            return list(csv.DictReader(f))

    def test_quoting_and_formulas(self):
        self.add(channel='=HYPERLINK("x")', note='said "hi", twice')
        self.add(url="https://example.com/b", note=" @SUM(A1)")
        first, second = self.read()
        self.assertEqual(first["channel"], '\'=HYPERLINK("x")')
        self.assertEqual(first["note"], 'said "hi", twice')
        self.assertEqual(first["url"], "https://example.com/a?x=1,2")
        self.assertEqual(second["note"], "'@SUM(A1)")

    def test_rejects_bad_input(self):
        for bad in (
            {"date": "2026-3-1"}, {"date": "20260301"}, {"date": "2026-02-30"}, {"date": "2026-04-01"},
            {"url": "ftp://example.com"}, {"url": "example.com"}, {"url": "https://"},
            {"url": "https://a b.com"}, {"url": "https://u:p@example.com"}, {"url": "https://[x"},
            {"url": "https://example.com:x"}, {"channel": "  "}, {"note": "two\nlines"},
        ):
            with self.subTest(bad), self.assertRaises(ValueError):
                self.add(**bad)
        self.assertFalse((self.dir / ll.FILE).exists())

    def test_duplicate_and_missing_newline(self):
        (self.dir / ll.FILE).write_text("date,channel,url,note\n2026-03-01,HN,https://example.com/old,")
        self.add()
        with self.assertRaises(ValueError):
            self.add()
        self.assertEqual([r["date"] for r in self.read()], ["2026-03-01", "2026-03-31"])

    def test_summary_shows_the_log(self):
        (self.dir / "totals.csv").write_text(
            "date,metric,value\n2026-03-01,a,1\n2026-03-08,a,3\n2026-03-15,a,9\n")

        def summary():
            with contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(ds.summary(str(self.dir)), 0)
            return out.getvalue()

        self.assertNotIn("Launches", summary())
        self.add(date="2026-03-08", note="café")
        out = summary()
        self.assertIn("note: café", out)
        self.assertIn("+2                +6", out)


if __name__ == "__main__":
    unittest.main()
