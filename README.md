<p align="center">
  <img src="assets/banner.svg" alt="StockWise — pure-Rust algorithmic trading engine, market vault & live terminal" width="820">
</p>

<p align="center">
  <a href="https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml"><img src="https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/stockwise"><img src="https://img.shields.io/crates/v/stockwise.svg" alt="crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
</p>

**StockWise is a 100% pure-Rust algorithmic trading engine, local binary market-data vault, live terminal desk, and MCP server** across crypto, US, and Indian (NSE/BSE) markets.

Zero Python runtime. Zero Docker/Postgres/Redis setup. Zero API keys required to start streaming live prices, pulling historical bars, running deterministic backtests, or paper trading.

> **Educational & research software — not financial advice.** StockWise is not a SEBI-registered investment adviser or research analyst. Trading carries risk of loss. See [DISCLAIMER.md](DISCLAIMER.md).

---

## 5-Second Quickstart

```bash
# Install from source
cargo install --path . --locked

# 1. Launch the live tabbed trading desk immediately (no config, no API keys)
stockwise -w BINANCE:BTCUSDT,COINBASE:ETH-USD,AAPL,RELIANCE.NS

# 2. One-shot or streaming CLI quotes (--json / --csv ready)
stockwise watch BINANCE:BTCUSDT COINBASE:ETH-USD AAPL RELIANCE.NS
stockwise statusbar -w BTC-USD,AAPL,NVDA

# 3. Pull historical bars into your local .swv binary vault & verify CRC32
stockwise vault pull AAPL --resolution 1d
stockwise vault ls
stockwise vault verify

# 4. Run a deterministic backtest with Walk-Forward & Monte Carlo
stockwise backtest sma-cross --symbols AAPL --walkforward --monte-carlo 200

# 5. Paper-trade through the persistent SQLite WAL ledger & RiskGate
stockwise order buy AAPL 1 --limit 250
stockwise order positions
stockwise order status

# 6. Connect all 15 trading MCP tools to Claude / Cursor / Codex / Antigravity
stockwise connect --list
stockwise connect cursor
```

---

## Why StockWise?

| Surface | What You Get |
| :--- | :--- |
| **Live Terminal Desk (`stockwise-tui`)** | Tabbed `ratatui` desk: **`1` Watchlist & Multi-Lot P&L**, **`2` OHLC Candlestick Chart + Streaming SMA/EMA/RSI**, **`3` Live L2 Depth-of-Market**, **`4` Paper Execution Monitor**, **`o` Guarded Order Ticket**, **`!` Kill-Switch**. |
| **Local Market Vault (`stockwise-vault`)** | Partitioned little-endian `.swv` binary segments (`Bars1m`, `Bars1d`, `Ticks`, `BookL2`) with pure-Rust IEEE CRC32 integrity checks, injective path encoding, SQLite WAL `catalog.db`, k-way merge, gap detection, and CSV/JSON export. |
| **Write-Once Strategy Engine (`stockwise-engine`)** | Exact `Decimal` / minor-unit accounting across signed long/short FIFO lots, streaming O(1) indicators (`SMA`, `EMA`, `RSI`, `ATR`, `VWAP`, `Bollinger`, `MACD`), built-ins (`sma-cross`, `rsi-reversion`, `breakout`), strict TOML v2 strategies, per-currency `RiskGate`, deterministic `ReplayBackplane` (Walk-Forward, CPCV/PBO, Monte Carlo), SQLite WAL `PaperBackplane`, and dual-confirmed `LiveBackplane`. |
| **10 Open Retail Venues (`stockwise-venues`)** | Keyless **Binance**, **Coinbase**, and **Yahoo** feeds out of the box, plus authenticated **Alpaca**, **Interactive Brokers** (pure-Rust native TWS TCP framing), **Zerodha**, **Angel One**, **Upstox**, **Dhan**, and **Fyers** connectors backed by OS `keyring`. |
| **15-Tool MCP Server (`stockwise-mcp`)** | `stdio` and loopback-only (`127.0.0.1`) Streamable HTTP MCP server exposing quotes, bars, order books, vault ops, deterministic backtests, risk-checked previews, and paper-only order routing (never live execution over MCP), plus 14-client `stockwise connect`. |

---

## Workspace Architecture (Pure Rust 1.97, 2024 Edition)

```text
stockwise/                  # Thin 9-command CLI binary
└── crates/
    ├── stockwise-types/    # Exact Decimal Money/Price/Qty, InstrumentId, MarketEvent, FIFO Position, RiskLimits
    ├── stockwise-bus/      # Clock (Simulated/Wall), EventEnvelope, ReplayQueue, LiveBus
    ├── stockwise-vault/    # .swv binary segments, IEEE CRC32, SQLite WAL catalog.db, Vault API
    ├── stockwise-venues/   # Keyless Binance/Coinbase/Yahoo + Alpaca/IBKR/Zerodha/Angel/Upstox/Dhan/Fyers
    ├── stockwise-engine/   # Indicators, Strategy, TOML v2, CostModel, PortfolioLedger, RiskGate, Replay/Paper/Live
    ├── stockwise-tui/      # Live tabbed ratatui trading desk + RestoreGuard
    └── stockwise-mcp/      # 15-tool rmcp server (stdio & loopback HTTP) + 14-client installer
```

---

## Declarative Configuration (`stockwise.toml`)

Optional — StockWise starts with safe paper defaults when no config file exists. Lookups check `./stockwise.toml`, then your OS config directory (`~/.config/stockwise/config.toml` or `~/Library/Application Support/stockwise/config.toml`).

```toml
refresh_ms = 1000
currency = "USD"
default_mode = "paper" # implicit "live" is rejected

[display]
summary = true
holdings = true
fundamentals_strip = true
orderbook = true

[[groups]]
name = "core"
watch = ["AAPL", "NVDA", "BTC-USD", "RELIANCE.NS"]

[[groups]]
name = "crypto-arb"
watch = ["BINANCE:BTCUSDT", "COINBASE:BTC-USD", "BINANCE:SOLUSDT"]

[[lots]]
symbol = "NVDA"
qty = "25"
unit_cost = "118.40"
fee = "1.00"

[risk]
max_order_notional = "5000.00"
max_position_weight_pct = "20.0"
max_daily_loss = "500.00"
```

---

## The 9 Commands

| Command | Purpose |
| :--- | :--- |
| `stockwise` / `stockwise tui` | Launch the interactive tabbed live trading desk (`--size COLSxROWS`) |
| `stockwise watch [SYMBOLS...]` | One-shot quotes, or `--stream` for live Binance and Coinbase prices over WebSocket with other symbols polled (`--json`, `--csv`) |
| `stockwise statusbar` | Cached quotes and change since the previous close, with `--format tmux\|waybar\|sketchybar\|starship`; `--pct-only` hides prices |
| `stockwise vault <pull\|record\|ls\|verify\|export>` | Manage local `.swv` market-data segments and CRC32 checks |
| `stockwise backtest <STRATEGY>` | Deterministic replay with `--walkforward`, `--monte-carlo N`, `--cpcv` (overfitting check), `--json`, `--csv` |
| `stockwise run <STRATEGY>` | Live streaming paper runner (or dual-confirmed `--live --yes-live`) |
| `stockwise order <buy\|sell\|cancel\|status\|positions>` | Risk-gated paper execution against persistent `paper.db`; `--dry-run` shows charges and the breakeven price, `--intraday` uses intraday charges for NSE/BSE orders that fill at once |
| `stockwise venue <ls\|login\|status\|test>` | OS keyring credential storage and connectivity probes |
| `stockwise mcp` / `stockwise connect [CLIENT]` | Run the MCP server (15 tools, plus read-only risk and paper-position resources) and register it across 14 AI hosts |

**Symbols.** A bare ticker is a US listing; use `RELIANCE.NS` or `NSE:RELIANCE` for India. Exchange prefixes such as `LON:VWRL` and `HKEX:700` work for `watch`, `vault` and `backtest`, and unknown prefixes are refused. Orders are booked only for US, NSE/BSE, Binance and Coinbase instruments.

**Exits.** Any strategy file can add `trailing_stop_pct = "5"` (sell when a close is 5% below the highest close since entry) or `atr_stop_mult = 3.0` with `atr_period`. With both, the tighter stop wins. Long positions only. The highest close is kept in memory, so restarting `run` starts it again from the current price.

**CSV.** `order` and `run` events share one header: `event,client_order_id,venue_order_id,instrument,side,fill_price,fill_qty,fee,fee_currency,ts_ns,reason`.

With `--json`, a failed command prints one line such as `{"error":{"code":"not_found","message":"..."}}` on stderr and exits non-zero (`2` for bad arguments, else `1`). Codes: `usage`, `invalid_input`, `not_found`, `rejected`, `auth`, `network`, `rate_limited`, `venue`, `io`, and `error` for anything else.

---

## Safety & Design Principles

- **Exact Financial Math**: Prices, quantities, fills, cash balances, FIFO lot cost bases, and statutory fees use `rust_decimal::Decimal` or integer minor units with remainder conservation. `f64` is used strictly for indicators, chart coordinates, and statistical ratios (`Sharpe`, `Sortino`, `PSR`, `DSR`).
- **Paper-First & Guarded Live Routing**: Paper mode is always default. Live execution requires `--live`, `--yes-live`, valid `RiskLimits`, and passes through `RiskGate`.
- **No Secret Leakage**: Credentials live strictly in your OS keyring (`venue:<id>`) wrapped in redacted `Secret` types — never printed in logs, errors, URLs, or MCP responses.
- **Private by Default**: On Linux and macOS, new data folders are created 0700 and data files 0600; files left readable by an earlier build are tightened when next opened.
- **Deterministic Offline Tests**: All workspace tests run offline without touching live exchanges or mutating your OS keyring.

## Verification

```bash
cargo +stable fmt --all -- --check
cargo +stable clippy --workspace --all-targets --all-features -- -D warnings
cargo +stable test --workspace --all-features
```

## License

MIT — see [LICENSE](LICENSE).

MCP registry ID, checked when publishing:

mcp-name: io.github.iamsaquib8/stockwise
