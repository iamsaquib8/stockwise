# StockWise

A trading engine, local market-data vault, live terminal and MCP server for US and Indian
shares, ETFs and indices, and crypto.

```bash
npx stockwise --help
npm install -g stockwise
```

As an MCP server in Claude Desktop, Cursor and other clients:

```json
{ "mcpServers": { "stockwise": { "command": "npx", "args": ["-y", "stockwise", "mcp"] } } }
```

The binary comes from one of the `@stockwise/<os>-<cpu>` packages, built from the same GitHub
release archives. Nothing is downloaded by an install script. Supported: macOS (arm64, x64),
Linux with glibc (arm64, x64), Windows x64 and Android/Termux (arm64).

Documentation, source and other ways to install: <https://github.com/iamsaquib8/stockwise>.
Read `DISCLAIMER.md`: StockWise is not investment advice and you can lose money.
