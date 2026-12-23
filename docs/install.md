# Install

StockWise 0.9 is the trading engine described in these docs. It is built from source for now.

```bash
git clone https://github.com/iamsaquib8/stockwise
cd stockwise
cargo install --path . --locked
stockwise --version
```

You need Rust 1.97 or newer.

## Released packages

The [latest release](https://github.com/iamsaquib8/stockwise/releases/latest) may still be
0.8.2. That is the older finance and tax app, not this one. Check the version before you follow
these docs.

The install script, `.deb`, `.rpm`, Scoop, Nix and Docker all install a released build:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
```

The script installs to `~/.local/bin` (`$PREFIX/bin` on Termux). `STOCKWISE_INSTALL` changes the
directory and `STOCKWISE_VERSION` pins a version. It checks the download against its `.sha256`
file and stops if it cannot; `STOCKWISE_SKIP_CHECKSUM=1` overrides that. With the GitHub CLI
signed in, it also checks build provenance where the release has it.

## Verify a download

This applies to releases from 0.9.0. With the GitHub CLI signed in, check that a file was built by
this repository's release workflow:

```bash
gh attestation verify stockwise-aarch64-apple-darwin.tar.gz --repo iamsaquib8/stockwise
gh attestation verify oci://ghcr.io/iamsaquib8/stockwise:0.9.0 --repo iamsaquib8/stockwise
```

The first form also works for `.zip`, `.deb`, `.rpm` and `.mcpb` files. Each file's `.sha256` catches
a corrupted download. Each platform lists its bundled crates in `stockwise-<target>.cdx.json`, and
their licences are in `THIRD-PARTY-LICENSES.txt` inside the download.

## Next

[Quickstart](quickstart.md). StockWise sends no telemetry and does not update itself.
