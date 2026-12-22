TERMUX_PKG_HOMEPAGE=https://github.com/iamsaquib8/stockwise
TERMUX_PKG_DESCRIPTION="Trading engine with live quotes, backtests, paper trading and MCP server"
TERMUX_PKG_LICENSE="MIT"
TERMUX_PKG_MAINTAINER="@iamsaquib8"
TERMUX_PKG_VERSION="0.8.2"
TERMUX_PKG_SRCURL=https://github.com/iamsaquib8/stockwise/archive/refs/tags/v${TERMUX_PKG_VERSION}.tar.gz
TERMUX_PKG_SHA256=edd5fc6ab3ab61fad5d60af03689aa30b0ea94cbb3c69e6fa24d8da10fba0b6e
TERMUX_PKG_AUTO_UPDATE=true
TERMUX_PKG_BUILD_IN_SRC=true

# Explicit make and install steps: the v0.8.2 source tree also has a
# pyproject.toml, which the default install step would pick up.
termux_step_make() {
	termux_setup_rust
	cargo build --jobs "$TERMUX_PKG_MAKE_PROCESSES" --target "$CARGO_TARGET_NAME" --release --locked
}

termux_step_make_install() {
	install -Dm700 -t "$TERMUX_PREFIX/bin" "target/${CARGO_TARGET_NAME}/release/stockwise"
}
