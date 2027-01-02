#!/usr/bin/env python3
"""Tests for the pure helpers in site/build.py. Run: python3 site/test_build.py"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build  # noqa: E402

CHANGELOG = """# Changelog

## [Unreleased]

### Added
- Something new.

## [0.8.0] - 2026-11-03

## [0.7.0] - 2026-11-01
"""


class LatestRelease(unittest.TestCase):
    def test_skips_unreleased(self):
        self.assertEqual(build.latest_release(CHANGELOG), "0.8.0")

    def test_none_without_a_release(self):
        self.assertIsNone(build.latest_release("# Changelog\n\n## [Unreleased]\n"))

    def test_the_real_changelog_has_a_release(self):
        text = (build.ROOT / "CHANGELOG.md").read_text()
        self.assertRegex(build.latest_release(text) or "", r"^\d+\.\d+\.\d+$")


class ToolCount(unittest.TestCase):
    def test_read_from_the_ai_page(self):
        self.assertRegex(build.mcp_tool_count(), r"^\d+$")


class Banner(unittest.TestCase):
    PAGE = "<body><nav>menu</nav><main><h1>Install</h1></main></body>"

    def test_goes_first_in_main_and_names_the_release(self):
        out = build.add_banner(self.PAGE, "0.8.0")
        self.assertIn("<main><div class=\"docs-version-banner\">", out)
        self.assertIn("The latest release is", out)
        self.assertIn(">v0.8.0</a>", out)
        self.assertIn("releases/tag/v0.8.0", out)
        self.assertTrue(out.endswith("<h1>Install</h1></main></body>"))

    def test_added_once(self):
        once = build.add_banner(self.PAGE, "0.8.0")
        self.assertEqual(build.add_banner(once, "0.8.0"), once)

    def test_page_without_main_is_unchanged(self):
        self.assertEqual(build.add_banner("<p>x</p>", "0.8.0"), "<p>x</p>")

    def test_a_page_in_a_folder_finds_the_changelog(self):
        self.assertIn('href="../changelog.html#unreleased"', build.add_banner(self.PAGE, "0.8.0", "../"))


class Links(unittest.TestCase):
    def test_pages_pictures_and_source_files(self):
        text = "[a](paper.md#run) [b](../DISCLAIMER.md) ![c](../assets/demo.gif) [d](../src/main.rs) [e](#here)"
        self.assertEqual(
            build.rewrite(text, "docs"),
            "[a](paper.md#run) [b](disclaimer.md) ![c](assets/demo.gif) "
            f"[d]({build.REPO}/blob/main/src/main.rs) [e](#here)",
        )

    def test_from_a_page_in_a_folder(self):
        self.assertEqual(
            build.rewrite("[a](../paper.md) [b](other.md) [c](../../DISCLAIMER.md)", "docs/personal"),
            f"[a](../paper.md) [b]({build.REPO}/blob/v0.8.2/docs/personal/other.md) [c](../disclaimer.md)",
        )

    def test_internal_plans_are_on_github(self):
        out = build.rewrite("[a](docs/superpowers/specs/x.md)", "")
        self.assertEqual(out, f"[a]({build.REPO}/blob/main/docs/superpowers/specs/x.md)")

    def test_a_heading_that_is_gone_leads_an_old_entry_to_its_version(self):
        self.assertIn("/v0.8.2/", build.rewrite("[a](docs/paper.md#no-such-heading)", "", old=True))
        self.assertEqual(build.rewrite("[a](docs/paper.md#run)", "", old=True), "[a](paper.md#run)")


class Menu(unittest.TestCase):
    def test_a_page_that_is_not_named_goes_to_the_end(self):
        pages = {"a.md": "# A", "personal/b.md": "# The `b` page"}
        menu = build.complete_menu("# Summary\n\n- [A](a.md)\n", pages)
        self.assertTrue(menu.endswith("- [A](a.md)\n\n# More\n\n- [The b page](personal/b.md)\n"))


class Changelog(unittest.TestCase):
    def test_entries_of_the_next_version(self):
        out = build.with_fragments(CHANGELOG, "### Fixed\n- A \\d fault.\n")
        self.assertIn("## [Unreleased]\n\n### Fixed\n- A \\d fault.\n\n## [0.8.0]", out)
        self.assertNotIn("Something new", out)


if __name__ == "__main__":
    unittest.main()
