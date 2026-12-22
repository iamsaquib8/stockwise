#!/usr/bin/env python3
"""Packaging recipes must only use what the CLI and the release archives have."""

import pathlib
import json
import re
import subprocess
import sys
import tempfile
import unittest
import zipfile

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

    def test_notices_and_sbom_cover_the_linked_crates(self):
        with tempfile.TemporaryDirectory() as tmp:
            notices, sbom = pathlib.Path(tmp, "notices.txt"), pathlib.Path(tmp, "sbom.json")
            subprocess.run([sys.executable, str(ROOT / "packaging/notices.py"), str(notices),
                            "--sbom", str(sbom)], check=True, stdout=subprocess.DEVNULL)
            names = {c["name"] for c in json.loads(sbom.read_text())["components"]}
            text = notices.read_text(encoding="utf-8")
        self.assertIn("tokio", names)
        self.assertNotIn("serde_derive", names)  # proc macro: not in the binary
        self.assertIn("\ntokio 1.", text)

    def test_binary_packages_ship_the_notices(self):
        for name in [".github/workflows/release.yml", "Cargo.toml", "Dockerfile",
                     "packaging/mcpb/build.sh", "packaging/homebrew/stockwise.rb",
                     "packaging/aur/stockwise-bin/PKGBUILD"]:
            self.assertIn("THIRD-PARTY-LICENSES.txt", (ROOT / name).read_text(), name)

    def test_rust_version_is_stated_once(self):
        msrv = re.search(r'^rust-version = "(.*)"$', (ROOT / "Cargo.toml").read_text(), re.M)[1]
        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertNotRegex(ci, r'toolchain: "?\d|cargo \+\d')
        for name in ["CONTRIBUTING.md", "docs/install.md"]:
            self.assertRegex((ROOT / name).read_text(), rf"Rust \**{re.escape(msrv)}", name)

    @unittest.skipIf(sys.platform == "win32", "build.sh needs a Unix shell")
    def test_mcpb_manifest_points_at_the_bundled_binary(self):
        for target, name in [("x86_64-pc-windows-msvc", "stockwise.exe"),
                             ("aarch64-apple-darwin", "stockwise")]:
            with tempfile.TemporaryDirectory() as tmp:
                binary = pathlib.Path(tmp, name)
                binary.write_text("stub")
                pathlib.Path(tmp, "THIRD-PARTY-LICENSES.txt").write_text("stub")
                subprocess.run(["sh", str(ROOT / "packaging/mcpb/build.sh"), str(binary), target, tmp],
                               check=True, stdout=subprocess.DEVNULL)
                with zipfile.ZipFile(pathlib.Path(tmp, f"stockwise-{target}.mcpb")) as bundle:
                    server = json.loads(bundle.read("manifest.json"))["server"]
                    files = bundle.namelist()
            command = server["mcp_config"]["command"].replace("${__dirname}/", "")
            self.assertIn(server["entry_point"], files, target)
            self.assertIn(command, files, target)


if __name__ == "__main__":
    unittest.main()
