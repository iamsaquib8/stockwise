#!/usr/bin/env python3
"""Packaging recipes must only use what the CLI and the release archives have."""

import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
FILES = [ROOT / "install.sh", ROOT / "docs/install.md", ROOT / "packaging/linux/build-packages.sh"]
FILES += sorted(p for p in (ROOT / "packaging").rglob("*") if p.is_file() and "mcpb" not in p.parts)

# Commands the CLI does not have, however the binary is spelled, and the
# man/ directory release archives do not carry.
REMOVED = re.compile(
    r"""(?:stockwise|\$BIN|\$_name|bin/"stockwise")["')}]*[ ,]+["']?"""
    r"""(?:man|completions|quote|doctor|update)\b(?![-/.])"""
    r"""|\bman/|man1\.install"""
)


class PackagingTest(unittest.TestCase):
    def test_no_removed_commands_or_files(self):
        hits = [
            f"{path.relative_to(ROOT)}:{number}: {line.strip()}"
            for path in FILES
            for number, line in enumerate(path.read_text().splitlines(), 1)
            if REMOVED.search(line)
        ]
        self.assertEqual(hits, [])

    def test_aur_descriptions_match(self):
        aur = ROOT / "packaging/aur/stockwise-bin"
        pkgbuild = re.search(r'^pkgdesc="(.*)"$', (aur / "PKGBUILD").read_text(), re.M)
        srcinfo = re.search(r"^\tpkgdesc = (.*)$", (aur / ".SRCINFO").read_text(), re.M)
        self.assertEqual(pkgbuild[1], srcinfo[1])


if __name__ == "__main__":
    unittest.main()
