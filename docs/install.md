# Install

StockWise is one binary with no runtime dependencies. Pick whichever way
you already use to install tools; they all give you the same `stockwise`.

## Quick install

macOS, Linux and Termux on Android:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
```

The installer picks the right build for your system, checks its SHA-256
against the release, and installs to `~/.local/bin` (`$PREFIX/bin` on
Termux). `STOCKWISE_INSTALL=/usr/local/bin` changes the directory and
`STOCKWISE_VERSION=v0.8.2` pins a version.

If the `.sha256` file can't be downloaded, the installer stops and installs
nothing. `STOCKWISE_SKIP_CHECKSUM=1` installs without it (or without
`sha256sum`/`shasum`, if neither is installed). The script runs
only after it has been read to the end, so a download cut off part-way does
nothing. When the [GitHub CLI](https://cli.github.com/) is installed and
signed in, the installer also checks the build provenance (see below).

### Verify a download

The checksum comes from the same release as the binary, so it only catches a
broken download. From the release after 0.8.2, the archives (`.tar.gz`,
`.zip`), the `.deb` and `.rpm` packages and their `.sha256` files also carry a
signed build provenance attestation from GitHub Actions. It shows that the
file was built by this repository's release workflow. (The Scoop manifest
`stockwise.json` is generated later and has none.) Check a file you
downloaded with:

```bash
gh attestation verify stockwise-x86_64-unknown-linux-gnu.tar.gz --repo iamsaquib8/stockwise
```

## Every option

These work today with the [latest release](https://github.com/iamsaquib8/stockwise/releases/latest):

| Platform | Command | Updates |
|----------|---------|---------|
| macOS, Linux, Termux | the quick install above | run it again |
| Debian 12+, Ubuntu 22.04+ | `curl -fsSLO https://github.com/iamsaquib8/stockwise/releases/latest/download/stockwise_amd64.deb && sudo apt install ./stockwise_amd64.deb` | download the new `.deb` |
| Fedora, RHEL 9+ | `sudo dnf install https://github.com/iamsaquib8/stockwise/releases/latest/download/stockwise-x86_64.rpm` | run the same command again |
| Nix | `nix profile install github:iamsaquib8/stockwise` | `nix profile upgrade stockwise` |
| Windows | `scoop install https://github.com/iamsaquib8/stockwise/releases/latest/download/stockwise.json` | `scoop update stockwise` |
| Docker | `docker run --rm ghcr.io/iamsaquib8/stockwise --version` | `docker pull` |
| Rust | `cargo binstall stockwise` (prebuilt) or `cargo install --locked stockwise` | run it again |
| Any | archives from the [latest release](https://github.com/iamsaquib8/stockwise/releases/latest) | download the new archive |

### Coming soon

Prepared, each waiting on a one-time publishing step by the maintainer (see
[packaging](https://github.com/iamsaquib8/stockwise/blob/main/packaging/README.md)):

| Platform | Command |
|----------|---------|
| macOS, Linux | `brew install iamsaquib8/tap/stockwise` |
| Windows | `winget install iamsaquib8.StockWise` |
| Arch Linux | `yay -S stockwise-bin` |
| Docker Hub | `docker run --rm iamsaquib8/stockwise --version` |
| NixOS / nixpkgs | `nix profile install nixpkgs#stockwise` |
| Android (Termux) | `pkg install stockwise` |

On ARM Linux, use `stockwise_arm64.deb` or `stockwise-aarch64.rpm`. The Linux
binaries (archives, quick install, `.deb`/`.rpm`) need glibc 2.34 or newer:
Ubuntu 22.04, Debian 12, RHEL 9 and later.

## Update

Run the installer again, or use the package manager you installed with (see
the table above). StockWise does not update itself.

## Check it

```bash
stockwise --version
stockwise --help
```

If a command fails, [Troubleshooting](troubleshooting.md) lists the common
messages and what to do about each.

## Next steps

- Run the [five-minute quickstart](quickstart.md).
- Pick a goal on [What do you want to do?](guides.md).
- Something wrong? See [Troubleshooting](troubleshooting.md).

## Privacy

StockWise sends no telemetry and does not check for updates. The project counts
downloads only from the public numbers each registry already shows (crates.io,
GitHub releases, Homebrew, Docker); see
[download stats](https://github.com/iamsaquib8/stockwise/blob/main/packaging/README.md#download-stats).
