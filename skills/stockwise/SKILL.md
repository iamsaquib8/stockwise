---
name: stockwise
description: Operate the StockWise pure-Rust algorithmic trading engine, local market-data vault (`stockwise-vault`), paper/live execution backplane, terminal desk, and 15-tool MCP server across Indian (NSE/BSE), US, and crypto markets.
license: MIT
---

# StockWise

StockWise is a 100% pure-Rust, local-first algorithmic trading engine, binary
time-series market-data vault (`stockwise-vault`), live terminal desk, and MCP
server. It uses exact `Decimal` arithmetic for prices, quantities, fills, cash,
and statutory fees, and ships zero-setup keyless quotes for crypto, US, and
Indian (NSE/BSE) markets.

## Pick the Interface

1. **MCP server (15 tools, paper-only):** When tools such as `get_quote`,
   `run_backtest`, or `place_paper_order` are available, prefer them. Run
   `stockwise mcp` (`--transport stdio` or loopback `--transport http --port 8787`),
   or register across AI hosts with `stockwise connect [CLIENT]` (`--list` shows
   all 14 supported hosts).
2. **CLI:** Run `stockwise <command>` with `--json` or `--csv` for structured
   output. If missing, instruct the user to install it rather than installing it
   yourself.

## Markets & Symbol Conventions

Canonical IDs use uppercase `VENUE:SYMBOL` (bare symbols normalize to `AUTO:SYMBOL`).

| Market | Examples | Feed | Default Currency & Cost Model |
| :--- | :--- | :--- | :--- |
| India (NSE/BSE) | `RELIANCE.NS`, `NSE:RELIANCE`, `TCS.NS`, `500325.BO`, `BSE:INFY`, `M&M.NS` | Yahoo Finance (keyless, ~15m delayed) | `INR` · `in-delivery` (brokerage, STT, exchange, SEBI, stamp, GST, DP sell charge) |
| India Indices | `^NSEI` (NIFTY 50), `^NSEBANK`, `^BSESN` (SENSEX), `^CNXIT`, `^INDIAVIX` | Yahoo Finance (keyless) | `INR` · `in-delivery` |
| US Equities/ETFs | `AAPL`, `NVDA`, `NASDAQ:MSFT` | Yahoo Finance (keyless) | `USD` · `us-zero` (5 bps default slippage) |
| Crypto | `BINANCE:BTCUSDT`, `COINBASE:ETH-USD`, `BTC-USD`, `ETHUSDT` | Binance / Coinbase (keyless) | `USDT` / `USD` · `crypto-bps` (10 bps) |

Currency and cost model are inferred automatically per instrument across the
CLI, TUI, and MCP server. Do not mix instruments with different inferred
currencies or cost models in a single `stockwise backtest` replay; run separate
backtests per market (e.g., `--symbols RELIANCE.NS,TCS.NS` together works cleanly in `INR`).

## Configuration & Storage

- Primary config: `stockwise.toml`, `~/.config/stockwise/config.toml` (Linux),
  or `~/Library/Application Support/stockwise/config.toml` (macOS). Use
  `--config /dev/null` for clean defaults without touching user config.
  Legacy `v0.8.2` keys (such as `market = "in"`) are rejected by strict TOML
  validation.
- Local market-data vault (`stockwise-vault`): `~/.stockwise/vault/`
  - `catalog.db` (SQLite WAL) tracks registered instruments, scales, resolutions, and checksums.
  - `segments/<venue>/<symbol>/<kind>/<YYYY-MM>.swv` little-endian binary segments with 32-byte `SWV1` headers and CRC32 integrity.
- Paper ledger: `paper.db` under the OS local-data directory (`stockwise/paper.db`),
  initialized per currency (`INR`, `USD`, `USDT`) on first use.
- Venue credentials live in the OS keyring (`service = "stockwise"`), never in
  plaintext config files.

## 9-Command CLI

1. `stockwise` (`stockwise tui` / `stockwise -w BINANCE:BTCUSDT,AAPL,RELIANCE.NS`) — live tabbed `ratatui` desk (Watchlist, OHLC + indicators, L2 depth, Execution monitor, paper order modal, `!` kill switch).
2. `stockwise watch [SYMBOLS...]` — one-shot or streaming quotes (`--stream`, `--json`, `--csv`). Default basket includes crypto, US, and India (`RELIANCE.NS`).
3. `stockwise statusbar [SYMBOLS...]` — cached 5s low-latency quote snippet for status bars.
4. `stockwise vault <pull|record|ls|verify|export>` — manage local `.swv` historical and recorded datasets.
5. `stockwise backtest <STRATEGY> [--symbols ...] [--walkforward] [--monte-carlo N] [--json|--csv]` — deterministic replay from `stockwise-vault` (auto-fetches 500 daily bars if empty). Built-in strategies: `sma-cross`, `rsi-reversion`, `breakout`, or a TOML strategy file.
6. `stockwise run <STRATEGY> [--symbols ...] [--paper | --live] [--headless]` — run strategies against live feeds (`--paper` is always default; `--live` requires `--yes-live`).
7. `stockwise order <buy|sell|cancel|status|positions>` — guarded order preview (`--dry-run`) and paper execution gated by `RiskGate` and live quote marks.
8. `stockwise venue <ls|login|status|test>` — manage OS keyring credentials and test connectivity for all 10 venues.
9. `stockwise mcp [--transport stdio|http] [--port PORT]` & `stockwise connect [CLIENT]` — run the MCP server and register it across supported AI hosts.

## 15 MCP Tools (Paper-Only)

| Group | Tools |
| :--- | :--- |
| Market Data | `get_quote`, `get_bars`, `get_orderbook`, `list_venues` |
| Vault | `vault_list`, `vault_pull`, `vault_verify`, `vault_export` |
| Research & Backtest | `list_strategies`, `run_backtest` |
| Paper Execution | `get_paper_positions`, `get_paper_fills`, `preview_order`, `place_paper_order`, `cancel_paper_order` |

Live broker order execution is intentionally never exposed over MCP or the TUI.

## Indian Broker Connectors

Supported execution connectors stored in the OS keyring: `zerodha`, `angel`,
`upstox`, `dhan`, and `fyers` (plus global `alpaca` and `ibkr`).

- Accepted exchanges: `NSE` and `BSE`.
- Supported validity (time-in-force): `Day` and `Ioc` (`Gtc`/`Fok` are rejected).
- Quantities: strictly positive whole-share integers only (fractional shares are rejected across all 5 Indian brokers).
- Paper mode: Indian broker adapters require live credentials; use `PaperBackplane` for simulated `INR` trading.

## Examples

```bash
# Multi-market quotes (India + US + Crypto)
stockwise watch RELIANCE.NS TCS.NS ^NSEI AAPL BINANCE:BTCUSDT --json

# Backtest Indian large caps in INR with NSE delivery charges
stockwise backtest sma-cross --symbols RELIANCE.NS,TCS.NS --walkforward --monte-carlo 200 --config /dev/null

# Preview and submit an INR paper order (never sends a real broker order)
stockwise order buy RELIANCE.NS 10 --dry-run --config /dev/null
stockwise order buy RELIANCE.NS 10 --limit 1250 --config /dev/null
stockwise order positions --config /dev/null
```

## Safety & Non-Advisory Policy

- Execution defaults to `PaperBackplane`; live execution is always opt-in (`--live --yes-live`) and gated by `RiskGate` limits and kill-switch checks.
- Never invent buy/sell calls, price targets, stop losses, or forecasts. Explain computed outputs and metrics exactly as returned.
- Backtest metrics (Sharpe, Sortino, PSR, DSR, Monte Carlo percentiles) describe historical samples only and are not forecasts or guarantees.
- Quotes from Yahoo Finance can be delayed (~15 minutes on NSE/BSE). Missing data stays missing.
- StockWise is open-source trading infrastructure for education, research, and engineering workflows. It is not financial advice and does not provide SEBI-registered investment advisory or research analyst services. See `DISCLAIMER.md`.
