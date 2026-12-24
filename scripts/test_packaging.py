#!/usr/bin/env python3
"""Packaging recipes must only use what the CLI and the release archives have."""

import hashlib
import io
import os
import pathlib
import json
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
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
                     "packaging/mcpb/build.sh", "packaging/npm/build.py",
                     "packaging/homebrew/stockwise.rb",
                     "packaging/aur/stockwise-bin/PKGBUILD"]:
            self.assertIn("THIRD-PARTY-LICENSES.txt", (ROOT / name).read_text(), name)

    def test_rust_version_is_stated_once(self):
        msrv = re.search(r'^rust-version = "(.*)"$', (ROOT / "Cargo.toml").read_text(), re.M)[1]
        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertNotRegex(ci, r'toolchain: "?\d|cargo \+\d')
        for name in ["CONTRIBUTING.md", "docs/install.md", "README.md", "AGENTS.md",
                     "docs/architecture.md"]:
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


NPM = ROOT / "packaging/npm"
TARGETS = {
    "darwin-arm64": "aarch64-apple-darwin", "darwin-x64": "x86_64-apple-darwin",
    "linux-arm64": "aarch64-unknown-linux-gnu", "linux-x64": "x86_64-unknown-linux-gnu",
    "win32-x64": "x86_64-pc-windows-msvc", "android-arm64": "aarch64-linux-android",
}


def release_archive(folder, target, binary=b"stub", extra=(), checksum=None):
    """A release archive and its .sha256, laid out as release.yml writes them."""
    root, windows = f"stockwise-{target}", "windows" in target
    files = {"stockwise.exe" if windows else "stockwise": binary, "README.md": b"r", "LICENSE": b"l",
             "DISCLAIMER.md": b"d", "THIRD-PARTY-LICENSES.txt": b"t"}
    entries = [(f"{root}/{name}", data, None) for name, data in files.items()] + list(extra)
    archive = pathlib.Path(folder, root + (".zip" if windows else ".tar.gz"))
    if windows:
        with zipfile.ZipFile(archive, "w") as bundle:
            for name, data, link in entries:
                info = zipfile.ZipInfo(name)
                info.external_attr = ((stat.S_IFLNK if link else stat.S_IFREG) | 0o755) << 16
                bundle.writestr(info, link or data)
    else:
        with tarfile.open(archive, "w:gz") as bundle:
            for name, data, link in entries:
                info = tarfile.TarInfo(name)
                if link:
                    info.type, info.linkname = tarfile.SYMTYPE, link
                info.size = 0 if link else len(data)
                bundle.addfile(info, None if link else io.BytesIO(data))
    digest = checksum or hashlib.sha256(archive.read_bytes()).hexdigest()
    pathlib.Path(f"{archive}.sha256").write_text(f"{digest}  {archive.name}\n")
    return archive


def build(tmp, *options, version="1.2.3"):
    return subprocess.run([sys.executable, str(NPM / "build.py"), version, str(tmp), str(pathlib.Path(tmp, "out")),
                           *options], capture_output=True, text=True)


class NpmPackagesTest(unittest.TestCase):
    def test_all_platforms_with_one_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            for target in TARGETS.values():
                release_archive(tmp, target)
            result = build(tmp)
            self.assertEqual(result.returncode, 0, result.stderr)
            out = pathlib.Path(tmp, "out")
            main = json.loads((out / "stockwise/package.json").read_text())
            self.assertEqual(main["version"], "1.2.3")
            self.assertEqual(main["mcpName"], json.loads((ROOT / "server.json").read_text())["name"])
            self.assertEqual(main["optionalDependencies"], {f"@stockwise/{k}": "1.2.3" for k in TARGETS})
            for key in TARGETS:
                folder = out / "platform" / key
                package = json.loads((folder / "package.json").read_text())
                self.assertEqual((package["name"], package["version"]), (f"@stockwise/{key}", "1.2.3"))
                self.assertEqual(package["os"] + package["cpu"], key.split("-"))
                self.assertEqual("libc" in package, key.startswith("linux"), key)
                binary = folder / "bin" / ("stockwise.exe" if key.startswith("win32") else "stockwise")
                if sys.platform != "win32":
                    self.assertTrue(binary.stat().st_mode & stat.S_IXUSR, key)
                self.assertEqual(sorted(p.name for p in folder.iterdir()),
                                 ["DISCLAIMER.md", "LICENSE", "THIRD-PARTY-LICENSES.txt", "bin", "package.json"])

    def refused(self, message, key="linux-x64", spoil=None, **archive):
        with tempfile.TemporaryDirectory() as tmp:
            path = release_archive(tmp, TARGETS[key], **archive)
            if spoil:
                spoil(path)
            result = build(tmp, "--only", key)
            self.assertNotEqual(result.returncode, 0, message)
            self.assertIn(message, result.stderr)
            self.assertFalse(pathlib.Path(tmp, "out").exists(), message)

    def test_bad_checksums_and_missing_files_are_refused(self):
        sums = lambda path: pathlib.Path(f"{path}.sha256")
        self.refused("checksum mismatch", spoil=lambda p: p.write_bytes(p.read_bytes() + b"x"))
        self.refused("missing stockwise-x86_64-unknown-linux-gnu.tar.gz.sha256", spoil=lambda p: sums(p).unlink())
        self.refused("does not name", spoil=lambda p: sums(p).write_text(sums(p).read_text().replace("linux", "l")))
        self.refused("missing stockwise-x86_64-unknown-linux-gnu.tar.gz", spoil=lambda p: p.unlink())

    def test_unsafe_archive_members_are_refused(self):
        for key in ["linux-x64", "win32-x64"]:
            for name in ["../escape", "/etc/escape", "a/../../escape"]:
                self.refused("unsafe path", key, extra=[(name, b"x", None)])
            self.refused("is a link", key, extra=[("stockwise/link", b"", "/etc/hosts")])

    def test_a_partial_set_needs_the_option(self):
        with tempfile.TemporaryDirectory() as tmp:
            release_archive(tmp, TARGETS["darwin-arm64"])
            self.assertIn("missing", build(tmp).stderr)


@unittest.skipIf(sys.platform == "win32" or not shutil.which("node"), "needs node and a Unix shell")
class NpmLauncherTest(unittest.TestCase):
    """The built launcher, installed next to a platform package whose binary is a shell script."""

    def install(self, tmp, script):
        key = subprocess.check_output(["node", "-p", "process.platform+'-'+process.arch"], text=True).strip()
        if key not in TARGETS:
            self.skipTest(f"no package for {key}")
        release_archive(tmp, TARGETS[key], binary=b"#!/bin/sh\n" + script.encode())
        self.assertEqual(build(tmp, "--only", key).returncode, 0)
        modules = pathlib.Path(tmp, "node_modules")
        shutil.copytree(pathlib.Path(tmp, "out/stockwise"), modules / "stockwise")
        shutil.copytree(pathlib.Path(tmp, "out/platform", key), modules / "@stockwise" / key)
        return ["node", str(modules / "stockwise/bin/stockwise.js")], modules / "@stockwise" / key

    def test_arguments_output_and_exit_code(self):
        with tempfile.TemporaryDirectory() as tmp:
            command, package = self.install(tmp, 'echo "$@"; cat; exit 7\n')
            result = subprocess.run([*command, "a b", "c"], input="in\n", capture_output=True, text=True)
            self.assertEqual((result.returncode, result.stdout), (7, "a b c\nin\n"))
            shutil.rmtree(package)
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual((result.returncode, result.stdout), (1, ""))
            self.assertIn("is not installed", result.stderr)

    def test_signals_pass_both_ways(self):
        with tempfile.TemporaryDirectory() as tmp:
            command, _ = self.install(tmp, "kill -TERM $$\n")
            self.assertEqual(subprocess.run(command).returncode, -signal.SIGTERM)
        for number in [signal.SIGINT, signal.SIGTERM, signal.SIGHUP]:
            with tempfile.TemporaryDirectory() as tmp:
                command, _ = self.install(tmp, "trap 'exit 5' INT TERM HUP\necho ready\n"
                                               "i=0; while [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\n")
                with subprocess.Popen(command, stdout=subprocess.PIPE, text=True) as process:
                    self.assertEqual(process.stdout.readline(), "ready\n")
                    process.send_signal(number)
                    self.assertEqual(process.wait(timeout=30), 5, number)


@unittest.skipIf(sys.platform == "win32" or not shutil.which("node"), "needs node and a Unix shell")
class NpmPublishTest(unittest.TestCase):
    def publish(self, version, published):
        """publish.sh with a stand-in `npm` that knows the names in `published`."""
        with tempfile.TemporaryDirectory() as tmp:
            for folder, name in [("platform/a", "@stockwise/a"), ("platform/b", "@stockwise/b"),
                                 ("stockwise", "stockwise")]:
                package = pathlib.Path(tmp, "out", folder)
                package.mkdir(parents=True)
                (package / "package.json").write_text(json.dumps({"name": name}))
            fake = pathlib.Path(tmp, "npm")
            fake.write_text('#!/bin/sh\nif [ "$1" = view ]; then\n  case " $PUBLISHED " in *" ${2%@*} "*) '
                            'echo "${2##*@}" ;; *) exit 1 ;; esac\nelse echo "$@" >> log; fi\n')
            fake.chmod(0o755)
            env = {**os.environ, "PATH": f"{tmp}{os.pathsep}{os.environ['PATH']}", "PUBLISHED": published}
            subprocess.run(["sh", str(NPM / "publish.sh"), "out", version], cwd=tmp, env=env, check=True,
                           stdout=subprocess.DEVNULL)
            return pathlib.Path(tmp, "log").read_text().splitlines()

    def test_platforms_first_and_published_versions_skipped(self):
        flags = "--provenance --access public --tag"
        self.assertEqual(self.publish("1.2.3", "@stockwise/a"),
                         [f"publish ./out/platform/b {flags} latest", f"publish ./out/stockwise {flags} latest"])
        self.assertEqual(self.publish("1.2.3-rc.1", "")[0], f"publish ./out/platform/a {flags} next")


if __name__ == "__main__":
    unittest.main()
