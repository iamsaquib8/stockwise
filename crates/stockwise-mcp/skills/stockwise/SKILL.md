---
name: stockwise
description: Operate the StockWise pure-Rust algorithmic trading engine, local market-data vault (`stockwise-vault`), paper/live execution backplane, terminal desk, and MCP server across crypto, US, and Indian markets.
license: MIT
---

# StockWise

StockWise is a pure-Rust, local-first algorithmic trading engine, binary
time-series market-data vault, live terminal desk, and MCP server.

## Configuration & Storage

- Primary config: `~/.config/stockwise/config.toml` or local `./stockwise.toml`.
- Local market-data vault (`stockwise-vault`): `~/.stockwise/vault/`
  - `catalog.db` (SQLite WAL) for registered instruments, resolutions, and checksums.
  - `segments/<venue>/<symbol>/<kind>/<YYYY-MM>.swv` little-endian binary segments with 32-byte `SWV1` headers and CRC32 integrity.
- Venue credentials are stored in the OS keyring (`service = "stockwise"`), never in plaintext config files.

## 9-Command CLI

1. `stockwise` (`stockwise tui` / `stockwise -w AAPL,BTC-USD`) — live interactive terminal desk.
2. `stockwise watch [SYMBOLS...]` — one-shot or streaming quotes table (`--json`, `--csv`, `--stream`).
3. `stockwise statusbar` — cached low-latency quote/P&L snippet for status bars.
4. `stockwise vault <pull|record|ls|verify|export>` — manage local `.swv` historical and recorded datasets.
5. `stockwise backtest <STRATEGY> [flags]` — deterministic replay from `stockwise-vault` with `--walkforward`, `--cpcv`, and `--monte-carlo`.
6. `stockwise run <STRATEGY> [--paper | --live] [--headless]` — execute strategies against live streaming venue feeds (`--paper` is always default).
7. `stockwise order <buy|sell|cancel|status|positions>` — guarded order preview and execution gated by `RiskGate`.
8. `stockwise venue <ls|login|status|test>` — manage OS keyring sessions and test venue connectivity.
9. `stockwise mcp` & `stockwise connect [CLIENT]` — run the MCP server and register it across supported AI hosts.

## Safety & Non-Advisory Policy

- Execution defaults to `PaperBackplane`; live execution is always opt-in and gated by `RiskGate` limits and kill-switch checks.
- Backtest metrics (Sharpe, PSR, DSR) describe historical samples only and are not forecasts or guarantees.
- StockWise is open-source trading infrastructure for education, research, and engineering workflows. It is not financial advice and does not provide registered investment advisory or research analyst services.
