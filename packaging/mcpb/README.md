# MCP registry entry and Claude Desktop extension

`stockwise mcp` is the MCP server: 15 tools for market data, the local vault,
backtests and paper trading. Orders placed over MCP are paper only; it has no
tool that sends a live broker order. This folder and the repository's
[`server.json`](../../server.json) make it easy to find and install.

## Claude Desktop extension (`.mcpb`)

A [`.mcpb`](https://github.com/modelcontextprotocol/mcpb) bundle is a zip of
[`manifest.json`](manifest.json) and the `stockwise` binary for one platform.
Claude Desktop installs it with a double-click (Settings → Extensions). Each
release attaches `stockwise-<target>.mcpb` bundles. To build one by hand:

```bash
# from a release archive's binary
packaging/mcpb/build.sh stockwise-aarch64-apple-darwin/stockwise aarch64-apple-darwin dist
packaging/mcpb/build.sh stockwise-x86_64-pc-windows-msvc/stockwise.exe x86_64-pc-windows-msvc dist
npx @anthropic-ai/mcpb validate packaging/mcpb/manifest.json
```

The script sets the version from `Cargo.toml`, limits `compatibility.platforms`
to the binary's platform, and prints the bundle's SHA-256. The manifest's tool
names and descriptions must match the server's; a test in `stockwise-mcp`
checks them, and the versions in `server.json`.

## Official MCP registry

[`server.json`](../../server.json) describes the server as
`io.github.iamsaquib8/stockwise` with two ways to run it: the crate
(`cargo install stockwise`) and the GHCR image. The registry checks ownership:

- crates.io: the root README of the published version shows
  `mcp-name: io.github.iamsaquib8/stockwise` as visible text (crates.io strips
  HTML comments).
- GHCR: the image's `io.modelcontextprotocol.server.name` label (in the
  [Dockerfile](../../Dockerfile)). The image must be public.

The release workflow publishes `server.json` after the crate and the image when
the repository variable `MCP_REGISTRY_PUBLISH` is `true`. By hand:

```bash
brew install mcp-publisher          # or the release binary from github.com/modelcontextprotocol/registry
mcp-publisher login github          # as the iamsaquib8 account
mcp-publisher publish               # reads server.json
```
