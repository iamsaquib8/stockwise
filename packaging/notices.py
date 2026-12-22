#!/usr/bin/env python3
"""Write the third-party notices, and optionally a CycloneDX SBOM, for one target.

    packaging/notices.py OUT.txt [--target TRIPLE] [--sbom OUT.cdx.json]

The crate list is what `cargo tree` says is linked into the release binary (default features,
no build, dev or proc-macro dependencies). The licence texts are the files each crate ships.
A crate that ships none fails the run, so nothing is left out unnoticed.
"""

import argparse
import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
MANIFEST = str(ROOT / "Cargo.toml")
PREFIXES = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")


def run(*args):
    return subprocess.check_output(args, encoding="utf-8")


def host_target():
    return next(l.split()[1] for l in run("rustc", "-vV").splitlines() if l.startswith("host:"))


def linked_crates(target):
    """Third-party packages linked into the binary for `target`, sorted by name."""
    tree = run("cargo", "tree", "--locked", "--manifest-path", MANIFEST, "--package", "stockwise",
               "--target", target, "--edges", "normal,no-proc-macro", "--prefix", "none",
               "--format", "{p}")
    linked = {(l.split()[0], l.split()[1].lstrip("v")) for l in tree.splitlines() if l.strip()}
    metadata = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked",
                              "--manifest-path", MANIFEST, "--filter-platform", target))
    # Workspace crates have no source; they are covered by the project's own LICENSE.
    return sorted((p for p in metadata["packages"]
                   if p["source"] and (p["name"], p["version"]) in linked),
                  key=lambda p: (p["name"], p["version"]))


def license_files(package):
    crate = pathlib.Path(package["manifest_path"]).parent
    found = {f for f in crate.iterdir() if f.is_file() and f.name.upper().startswith(PREFIXES)}
    if package.get("license_file"):
        found.add(crate / package["license_file"])
    return sorted(found)


def notices(packages):
    parts = ["StockWise includes the following third-party software.\n"]
    missing = []
    for p in packages:
        files = license_files(p)
        if not files:
            missing.append(f"{p['name']} {p['version']}")
        parts.append(f"\n{'=' * 78}\n{p['name']} {p['version']}\n"
                     f"License: {p['license'] or 'see the text below'}\n"
                     f"Source: {p['repository'] or 'https://crates.io/crates/' + p['name']}\n")
        for f in files:
            parts.append(f"\n--- {f.name} ---\n\n{f.read_text(encoding='utf-8', errors='replace')}")
    if missing:
        sys.exit("notices.py: no licence file in: " + ", ".join(missing))
    return "".join(parts)


def sbom(packages, target):
    version = next(l.split('"')[1] for l in pathlib.Path(MANIFEST).read_text(
        encoding="utf-8").splitlines() if l.startswith("version = "))

    def component(p):
        entry = {"type": "library", "name": p["name"], "version": p["version"],
                 "purl": f"pkg:cargo/{p['name']}@{p['version']}"}
        if p["license"]:
            # Old crates write "MIT/Apache-2.0"; SPDX spells that with OR.
            entry["licenses"] = [{"expression": p["license"].replace("/", " OR ")}]
        return entry

    return {"bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1,
            "metadata": {"component": {"type": "application", "name": "stockwise",
                                       "version": version},
                         "properties": [{"name": "rust:target", "value": target}]},
            "components": [component(p) for p in packages]}


def main():
    args = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    args.add_argument("out", type=pathlib.Path)
    args.add_argument("--target", default=None)
    args.add_argument("--sbom", type=pathlib.Path)
    a = args.parse_args()
    target = a.target or host_target()
    packages = linked_crates(target)
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.out.write_text(notices(packages), encoding="utf-8")
    if a.sbom:
        a.sbom.parent.mkdir(parents=True, exist_ok=True)
        a.sbom.write_text(json.dumps(sbom(packages, target), indent=2) + "\n", encoding="utf-8")
    print(f"{len(packages)} crates for {target}: {a.out}")


if __name__ == "__main__":
    main()
