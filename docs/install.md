# Install

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
stockwise --version
```

The script installs the [latest release](https://github.com/iamsaquib8/stockwise/releases/latest) to
`~/.local/bin` (`$PREFIX/bin` on Termux). `STOCKWISE_INSTALL` changes the directory and
`STOCKWISE_VERSION` pins a version, such as `v0.9.0`. It checks the download against its `.sha256`
file and stops if it cannot; `STOCKWISE_SKIP_CHECKSUM=1` overrides that. With the GitHub CLI
signed in, it also checks build provenance.

## Other ways

| System | How |
|---|---|
| Windows | The `.zip` from the [latest release](https://github.com/iamsaquib8/stockwise/releases/latest), or `scoop install https://github.com/iamsaquib8/stockwise/releases/latest/download/stockwise.json` |
| Debian, Ubuntu | `stockwise_amd64.deb` or `stockwise_arm64.deb` from the latest release |
| Fedora, RHEL | `stockwise-x86_64.rpm` or `stockwise-aarch64.rpm` from the latest release |
| Docker | `docker run --rm -it -v stockwise-data:/data ghcr.io/iamsaquib8/stockwise watch AAPL` |
| Nix | `nix profile install github:iamsaquib8/stockwise` builds the development version |

From source, with Rust 1.89 or newer:

```bash
git clone https://github.com/iamsaquib8/stockwise
cd stockwise
cargo install --path . --locked
```

## Coming from 0.8

StockWise 0.9 is a different program. The portfolio, tax, mutual fund and IPO features of 0.8 are gone.

- To keep them, stay on [0.8.2](https://github.com/iamsaquib8/stockwise/releases/tag/v0.8.2) and do not
  run its `update` command: it installs 0.9. To go back:
  `curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | STOCKWISE_VERSION=v0.8.2 sh`
- Back up first, while 0.8.2 is still installed, with its `backup export` command. It asks for a passphrase, and
  without that nobody can open the file. Only 0.8 can read it.
- If you installed the background worker of 0.8, remove it before you update, with its `worker uninstall` command. 0.9 has
  no worker, and your computer would go on trying to start it.
- 0.9 leaves your 0.8 files where they are, but cannot read them. Most commands stop until you move
  the old [`config.toml`](troubleshooting.md#the-config-file-is-refused) away.
- crates.io stays at 0.8.2, so `cargo install stockwise` still gives the old program.

## Coming from a source build of 0.9

Stop `run`, close the desk and quit your AI apps before you update. The first command that opens your paper
account converts it, and saves a copy of the old one beside it first. [How to go back](paper.md#going-back-to-an-older-version).

## Verify a download

This applies to releases from 0.9.0. With the GitHub CLI signed in, check that a file was built by
this repository's release workflow:

```bash
gh attestation verify stockwise-aarch64-apple-darwin.tar.gz --repo iamsaquib8/stockwise
gh attestation verify oci://ghcr.io/iamsaquib8/stockwise:0.9.0 --repo iamsaquib8/stockwise
```

The first form also works for `.zip`, `.deb`, `.rpm` and `.mcpb` files. Archives, `.deb` and `.rpm` files also have
a `.sha256` that catches a corrupted download. Each platform lists its bundled crates in `stockwise-<target>.cdx.json`, and
their licences are in `THIRD-PARTY-LICENSES.txt` inside the download.

## Next

[Quickstart](quickstart.md). StockWise sends no telemetry and does not update itself.
