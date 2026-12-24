#!/bin/sh
# StockWise installer — downloads a prebuilt binary from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
#
# Environment overrides:
#   STOCKWISE_VERSION   release tag to install (default: latest), e.g. v0.8.2
#   STOCKWISE_INSTALL   install directory (default: $HOME/.local/bin; $PREFIX/bin on Termux)
#   STOCKWISE_SKIP_CHECKSUM=1  install even when the .sha256 file can't be
#                              fetched or no sha256sum/shasum is installed
#
# The whole script is one function, called on the last line, so a download
# cut off part-way runs nothing.
set -eu

main() {
  REPO="iamsaquib8/stockwise"
  BIN="stockwise"
  VERSION="${STOCKWISE_VERSION:-latest}"
  INSTALL_DIR="${STOCKWISE_INSTALL:-$HOME/.local/bin}"

  say() { printf '  %s\n' "$*"; }
  die() { printf '  error: %s\n' "$*" >&2; exit 1; }

  need() { command -v "$1" >/dev/null 2>&1 || die "'$1' is required but not installed"; }
  need uname
  need tar
  if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL "$1" -o "$2"; }
  elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -qO "$2" "$1"; }
  else
    die "curl or wget is required"
  fi

  os=$(uname -s)
  arch=$(uname -m)
  case "$os" in
    Linux)
      # Termux on Android reports Linux too, but needs the Android build.
      if [ "$(uname -o 2>/dev/null)" = "Android" ]; then
        os_part="linux-android"
        [ -n "${STOCKWISE_INSTALL:-}" ] || INSTALL_DIR="${PREFIX:-$HOME/.local}/bin"
      else
        os_part="unknown-linux-gnu"
      fi
      ;;
    Darwin) os_part="apple-darwin" ;;
    *) die "unsupported OS '$os' — on Windows, download the .zip from https://github.com/$REPO/releases" ;;
  esac
  case "$arch" in
    x86_64 | amd64) arch_part="x86_64" ;;
    arm64 | aarch64) arch_part="aarch64" ;;
    *) die "unsupported architecture '$arch' — try: cargo install --git https://github.com/$REPO $BIN --locked" ;;
  esac
  if [ "$os_part" = "linux-android" ] && [ "$arch_part" != "aarch64" ]; then
    die "no prebuilt Android build for '$arch' — try: pkg install rust && cargo install --git https://github.com/$REPO $BIN --locked"
  fi
  target="${arch_part}-${os_part}"
  asset="${BIN}-${target}.tar.gz"

  if [ "$VERSION" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
  else
    base="https://github.com/$REPO/releases/download/$VERSION"
  fi

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT INT TERM

  say "Downloading $asset ($VERSION)..."
  fetch "$base/$asset" "$tmp/$asset" || die "download failed: $base/$asset"

  # Every release publishes a .sha256 next to each archive, so a missing one
  # means a wrong tag, a partial release or an interrupted download.
  if fetch "$base/$asset.sha256" "$tmp/$asset.sha256" 2>/dev/null; then
    expected=$(cut -d ' ' -f 1 < "$tmp/$asset.sha256")
    if command -v sha256sum >/dev/null 2>&1; then
      actual=$(sha256sum "$tmp/$asset" | cut -d ' ' -f 1)
    elif command -v shasum >/dev/null 2>&1; then
      actual=$(shasum -a 256 "$tmp/$asset" | cut -d ' ' -f 1)
    elif [ "${STOCKWISE_SKIP_CHECKSUM:-}" = "1" ]; then
      actual=""
    else
      die "sha256sum or shasum is required to verify $asset; install one (coreutils or perl), or set STOCKWISE_SKIP_CHECKSUM=1 to install unverified"
    fi
    if [ -z "$actual" ]; then
      say "warning: no sha256sum or shasum; installing $asset unverified (STOCKWISE_SKIP_CHECKSUM=1)"
    else
      [ -n "$expected" ] && [ "$expected" = "$actual" ] || die "checksum mismatch for $asset"
      say "Checksum verified."
    fi
  elif [ "${STOCKWISE_SKIP_CHECKSUM:-}" = "1" ]; then
    say "warning: checksum file not found for $asset; installing unverified (STOCKWISE_SKIP_CHECKSUM=1)"
  else
    die "checksum file not found for $asset ($base/$asset.sha256); set STOCKWISE_SKIP_CHECKSUM=1 to install without it"
  fi

  # Optional: check the GitHub build provenance when the gh CLI is signed in.
  if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
    if gh attestation verify "$tmp/$asset" --repo "$REPO" >/dev/null 2>&1; then
      say "Build provenance verified."
    else
      # Releases before attestations were added have none to check.
      say "warning: no build provenance verified for $asset (gh attestation verify --repo $REPO)"
    fi
  fi

  tar xzf "$tmp/$asset" -C "$tmp"
  mkdir -p "$INSTALL_DIR"
  mv "$tmp/${BIN}-${target}/$BIN" "$INSTALL_DIR/$BIN"
  chmod +x "$INSTALL_DIR/$BIN"

  say "Installed $("$INSTALL_DIR/$BIN" --version) to $INSTALL_DIR/$BIN"
  case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *) say "Add $INSTALL_DIR to your PATH, e.g.:  export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
  esac
  say "Get started:  $BIN --help"
}

main "$@"
