#!/usr/bin/env python3
"""Build the npm packages from the release archives.

    packaging/npm/build.py VERSION ARCHIVES OUT [--only PLATFORM]

ARCHIVES holds the release's `stockwise-<target>.tar.gz` / `.zip` files and their `.sha256`.
OUT (new or empty) gets `platform/<os>-<cpu>/` with one binary each and `stockwise/`, the main
package that depends on all of them. Publish the platform packages first.
"""

import argparse
import hashlib
import io
import json
import pathlib
import re
import stat
import sys
import tarfile
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
NOTICES = ("LICENSE", "DISCLAIMER.md", "THIRD-PARTY-LICENSES.txt")
# npm's os-cpu name -> the Rust target of the release archive.
PLATFORMS = {
    "darwin-arm64": "aarch64-apple-darwin",
    "darwin-x64": "x86_64-apple-darwin",
    "linux-arm64": "aarch64-unknown-linux-gnu",
    "linux-x64": "x86_64-unknown-linux-gnu",
    "win32-x64": "x86_64-pc-windows-msvc",
    "android-arm64": "aarch64-linux-android",
}
COMMON = {
    "license": "MIT",
    "homepage": "https://github.com/iamsaquib8/stockwise",
    # npm provenance is rejected unless this names the repository that built the package.
    "repository": {"type": "git", "url": "git+https://github.com/iamsaquib8/stockwise.git"},
}


def fail(message):
    sys.exit(f"build.py: {message}")


def verified(archive):
    """The archive's bytes, once they match its .sha256 file."""
    checksum = archive.with_name(archive.name + ".sha256")
    for path in (archive, checksum):
        if not path.is_file():
            fail(f"missing {path.name}")
    data = archive.read_bytes()
    fields = checksum.read_text(encoding="utf-8").split()
    # `sha256sum` writes "<hex>  name", or "<hex> *name" in binary mode.
    if len(fields) != 2 or fields[1].lstrip("*") != archive.name:
        fail(f"{checksum.name} does not name {archive.name}")
    if fields[0].lower() != hashlib.sha256(data).hexdigest():
        fail(f"checksum mismatch for {archive.name}")
    return data


def check_name(archive, name):
    if name.startswith("/") or "\\" in name or re.match(r"[A-Za-z]:", name) or ".." in name.split("/"):
        fail(f"{archive}: unsafe path {name!r}")


def members(archive, data):
    """(name, reader) for every regular file; any unsafe path or link fails the build."""
    if archive.endswith(".zip"):
        bundle = zipfile.ZipFile(io.BytesIO(data))
        for info in bundle.infolist():
            check_name(archive, info.filename)
            if stat.S_IFMT(info.external_attr >> 16) not in (0, stat.S_IFREG, stat.S_IFDIR):
                fail(f"{archive}: {info.filename!r} is a link or special file")
            if not info.is_dir():
                yield info.filename, lambda info=info: bundle.read(info)
    else:
        bundle = tarfile.open(fileobj=io.BytesIO(data), mode="r:gz")
        for info in bundle.getmembers():
            check_name(archive, info.name)
            if not (info.isreg() or info.isdir()):
                fail(f"{archive}: {info.name!r} is a link or special file")
            if info.isreg():
                yield info.name, lambda info=info: bundle.extractfile(info).read()


def extract(archives, target, binary):
    """The binary and the notices from one verified release archive, by file name."""
    archive = archives / f"stockwise-{target}{'.zip' if 'windows' in target else '.tar.gz'}"
    data = verified(archive)
    wanted = {f"stockwise-{target}/{name}": name for name in (binary, *NOTICES)}
    files = {}
    for name, read in members(archive.name, data):
        if name in wanted:
            if wanted[name] in files:
                fail(f"{archive.name}: {name} appears twice")
            files[wanted[name]] = read()
    missing = sorted(set(wanted.values()) - set(files))
    if missing:
        fail(f"{archive.name}: missing {', '.join(missing)}")
    return files


def write_package(folder, manifest, files):
    for name, content in files.items():
        path = folder / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        path.chmod(0o755 if name.startswith("bin/") else 0o644)
    (folder / "package.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")


def main():
    args = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    args.add_argument("version")
    args.add_argument("archives", type=pathlib.Path)
    args.add_argument("out", type=pathlib.Path)
    args.add_argument("--only", choices=PLATFORMS, help="one platform, for a local or pull request try")
    a = args.parse_args()
    if not re.fullmatch(r"\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?", a.version):
        fail(f"not a version: {a.version!r}")
    if a.out.exists() and any(a.out.iterdir()):
        fail(f"{a.out} is not empty")

    # Everything is verified and read before the first file is written.
    packages = {}
    for key in [a.only] if a.only else PLATFORMS:
        binary = "stockwise.exe" if key.startswith("win32") else "stockwise"
        files = extract(a.archives, PLATFORMS[key], binary)
        files[f"bin/{binary}"] = files.pop(binary)
        packages[key] = files

    for key, files in packages.items():
        system, cpu = key.split("-")
        manifest = {"name": f"@stockwise/{key}", "version": a.version,
                    "description": f"The StockWise binary for {key}. Install `stockwise` instead.",
                    **COMMON, "os": [system], "cpu": [cpu]}
        if system == "linux":
            manifest["libc"] = ["glibc"]
        # Yarn must not keep the binary zipped: it could not be run.
        manifest["preferUnplugged"] = True
        write_package(a.out / "platform" / key, manifest, files)

    shared = next(iter(packages.values()))
    main_files = {name: shared[name] for name in NOTICES[:2]}
    main_files["bin/stockwise.js"] = (HERE / "bin/stockwise.js").read_bytes()
    main_files["README.md"] = (HERE / "README.md").read_bytes()
    cargo = (HERE.parent.parent / "Cargo.toml").read_text(encoding="utf-8")
    write_package(a.out / "stockwise", {
        "name": "stockwise", "version": a.version,
        "description": re.search(r'^description = "(.*)"$', cargo, re.M)[1],
        **COMMON,
        "mcpName": "io.github.iamsaquib8/stockwise",
        "bin": {"stockwise": "bin/stockwise.js"},
        "engines": {"node": ">=18"},
        "optionalDependencies": {f"@stockwise/{key}": a.version for key in PLATFORMS},
    }, main_files)
    print(f"{len(packages)} platform package(s) and stockwise {a.version} in {a.out}")


if __name__ == "__main__":
    main()
