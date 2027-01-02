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
import tomllib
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


def shows_line(markdown, line):
    """Whether `line` stands on its own in the text, outside HTML comments."""
    return line in re.sub(r"<!--.*?(?:-->|\Z)", "", markdown, flags=re.S).splitlines()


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

    def test_mcp_name_is_visible_in_the_readme(self):
        # The MCP registry looks for this line on crates.io, which drops comments.
        line = "mcp-name: " + json.loads((ROOT / "server.json").read_text())["name"]
        readme = (ROOT / "README.md").read_text()
        self.assertTrue(shows_line(readme, line), f"README.md does not show '{line}'")
        for hidden in ["", f"<!-- {line} -->", f"<!--\n{line}\n-->", f"<!--\n{line}", f"[//]: # ({line})"]:
            self.assertFalse(shows_line(readme.replace(line, hidden), line), hidden)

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


def run_with_stand_ins(tmp, command, stand_ins, **env):
    """Runs `command` in `tmp` with shell scripts in place of the named programs."""
    tools = pathlib.Path(tmp, "tools")
    tools.mkdir()
    for name, script in stand_ins.items():
        (tools / name).write_text(f"#!/bin/sh\n{script}\n")
        (tools / name).chmod(0o755)
    env = {**os.environ, "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}", **env}
    return subprocess.run(command, cwd=tmp, env=env, capture_output=True, text=True)


@unittest.skipIf(sys.platform == "win32", "needs a Unix shell")
class CratesPublishTest(unittest.TestCase):
    CRATES = [f"stockwise-{name}" for name in ["types", "bus", "vault", "engine", "venues", "tui", "mcp", "personal"]] + ["stockwise"]
    # crates.io as two files: `there` has the published paths, `limit` the number of refusals to come.
    CURL = 'for url; do :; done\ngrep -qx "${url#*/crates/}" there && printf 200 || printf "${MISSING:-404}"'
    CARGO = '''echo "publish $3" >> log
left=$(cat limit)
if [ "$left" -gt 0 ]; then
  echo $((left - 1)) > limit
  echo "  the remote server responded with an error (status ${ERROR:-429 Too Many Requests}): no" >&2
  exit 101
fi
printf '%s\\n%s/1.2.3\\n' "$3" "$3" >> there'''
    # The script's own pauses, without the second before each request.
    SLEEP = '[ "$1" = 1 ] || echo "sleep $1" >> log'

    def publish(self, there, limit=0, **env):
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, "there").write_text("".join(f"{path}\n" for path in there))
            pathlib.Path(tmp, "limit").write_text(str(limit))
            pathlib.Path(tmp, "log").touch()
            result = run_with_stand_ins(tmp, ["sh", str(ROOT / "packaging/crates/publish.sh"), "1.2.3"],
                                        {"curl": self.CURL, "cargo": self.CARGO, "sleep": self.SLEEP}, **env)
            return result.returncode, pathlib.Path(tmp, "log").read_text().splitlines()

    def test_every_crate_comes_after_the_ones_it_needs(self):
        members = [ROOT / "Cargo.toml", *(ROOT / "crates").glob("*/Cargo.toml")]
        manifests = [tomllib.loads(path.read_text()) for path in members]
        self.assertEqual({m["package"]["name"] for m in manifests}, set(self.CRATES))
        for manifest in manifests:
            before = self.CRATES[: self.CRATES.index(manifest["package"]["name"])]
            needs = [name for table in ["dependencies", "build-dependencies", "dev-dependencies"]
                     for name in manifest.get(table, {})]
            self.assertEqual([n for n in needs if n in self.CRATES and n not in before], [])

    def test_the_first_release_waits_after_five_new_names(self):
        code, log = self.publish(["stockwise", "stockwise/0.8.2"])
        steps = [f"publish {name}" for name in self.CRATES]
        self.assertEqual((code, log), (0, [*steps[:5], "sleep 620", steps[5], "sleep 620", steps[6], "sleep 620", *steps[7:]]))

    def test_known_names_need_no_wait(self):
        self.assertEqual(self.publish(self.CRATES), (0, [f"publish {name}" for name in self.CRATES]))

    def test_published_versions_are_skipped(self):
        done = [path for name in self.CRATES[:-2] for path in (name, f"{name}/1.2.3")]
        self.assertEqual(self.publish([*done, "stockwise"]),
                         (0, [f"publish {name}" for name in self.CRATES[-2:]]))
        self.assertEqual(self.publish([f"{name}/1.2.3" for name in self.CRATES]), (0, []))

    def test_a_used_up_limit_is_waited_for_and_other_errors_stop(self):
        there = [f"{name}/1.2.3" for name in self.CRATES[:-1]] + ["stockwise"]
        again = ["publish stockwise", "sleep 620"]
        self.assertEqual(self.publish(there, limit=2), (0, [*again, *again, "publish stockwise"]))
        self.assertEqual(self.publish(there, limit=9), (1, [*again, *again, "publish stockwise"]))
        self.assertEqual(self.publish(there, limit=1, ERROR="403 Forbidden"), (1, ["publish stockwise"]))
        self.assertEqual(self.publish([], MISSING="503"), (1, []))


@unittest.skipIf(sys.platform == "win32", "needs a Unix shell")
class AurPushTest(unittest.TestCase):
    def test_the_first_push_creates_master_and_the_same_recipe_is_not_pushed_twice(self):
        with tempfile.TemporaryDirectory() as tmp:
            recipe = pathlib.Path(tmp, "dist/aur/stockwise-bin")
            shutil.copytree(ROOT / "packaging/aur/stockwise-bin", recipe)
            git = ["git", "--git-dir", f"{tmp}/remote"]
            subprocess.run(["git", "init", "--quiet", "--bare", f"{tmp}/remote"], check=True)
            push = lambda version: subprocess.run(
                ["sh", str(ROOT / "packaging/aur/push.sh"), "dist", version, f"{tmp}/remote"],
                cwd=tmp, check=True, capture_output=True, text=True).stdout
            history = lambda: subprocess.check_output([*git, "log", "--format=%s", "master"], text=True).split("\n")[:-1]
            self.assertIn("Pushed", push("1.2.3"))
            self.assertIn("up to date", push("1.2.3"))
            (recipe / "PKGBUILD").write_text("pkgver=1.2.4\n")
            self.assertIn("Pushed", push("1.2.4"))
            self.assertEqual(history(), ["stockwise-bin 1.2.4", "stockwise-bin 1.2.3"])
            files = subprocess.check_output([*git, "ls-tree", "--name-only", "master"], text=True).split()
            self.assertEqual(files, [".SRCINFO", "PKGBUILD"])


@unittest.skipIf(sys.platform == "win32" or not shutil.which("sha256sum"), "needs sha256sum and a Unix shell")
class CheckReleaseTest(unittest.TestCase):
    def check(self, spoil=lambda folder: None, **env):
        with tempfile.TemporaryDirectory() as tmp:
            folder = pathlib.Path(tmp, "release")
            folder.mkdir()
            for key, target in TARGETS.items():
                release_archive(folder, target)
                (folder / f"stockwise-{target}.cdx.json").write_text("{}")
                if key != "android-arm64":
                    with zipfile.ZipFile(folder / f"stockwise-{target}.mcpb", "w") as bundle:
                        bundle.writestr("THIRD-PARTY-LICENSES.txt", "t")
            for name in ["stockwise_amd64.deb", "stockwise_arm64.deb", "stockwise-x86_64.rpm", "stockwise-aarch64.rpm"]:
                (folder / name).write_text("stub")
                digest = hashlib.sha256(b"stub").hexdigest()
                (folder / f"{name}.sha256").write_text(f"{digest}  {name}\n")
            (folder / "stockwise.json").write_text("{}")
            spoil(folder)
            listing = "echo /usr/share/doc/stockwise/THIRD-PARTY-LICENSES.txt"
            result = run_with_stand_ins(
                tmp, ["sh", str(ROOT / "packaging/check-release.sh"), "release", "-R", "a/b"],
                {"gh": '[ "$1 $2 $4 $5" = "attestation verify -R a/b" ] && [ "$3" != "$UNSIGNED" ]',
                 "dpkg-deb": listing, "rpm": listing}, **env)
            return result.returncode, [line for line in result.stderr.splitlines() if line.startswith("FAILED")]

    def test_a_complete_release_passes(self):
        self.assertEqual(self.check(), (0, []))

    def test_each_fault_is_named(self):
        linux = "stockwise-x86_64-unknown-linux-gnu"
        def no_licence(folder):
            with zipfile.ZipFile(folder / f"{linux}.mcpb", "w") as bundle:
                bundle.writestr("manifest.json", "{}")
        for spoil, message in [
            (lambda f: (f / "stockwise.json").unlink(), "stockwise.json: not in the release"),
            (lambda f: (f / f"{linux}.cdx.json").unlink(), f"{linux}.cdx.json: not in the release"),
            (lambda f: (f / "stockwise_amd64.deb").write_text("other"), "stockwise_amd64.deb: checksum"),
            (lambda f: shutil.copy(f / "stockwise_arm64.deb.sha256", f / "stockwise_amd64.deb.sha256"),
             "stockwise_amd64.deb: checksum"),
            (no_licence, f"{linux}.mcpb: no licence file"),
        ]:
            self.assertEqual(self.check(spoil), (1, [f"FAILED {message}"]))
        for name in [f"{linux}.tar.gz", f"{linux}.cdx.json"]:
            self.assertEqual(self.check(UNSIGNED=name), (1, [f"FAILED {name}: no valid build record"]))


if __name__ == "__main__":
    unittest.main()
