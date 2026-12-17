# StockWise Next-Gen Architecture: Homegrown Rust Algorithmic Trading & Market-Data Engine

- **Date:** 2026-12-17
- **Status:** Finalized Draft — Ready for Approval to Enter Implementation Planning
- **Scope:** Public `iamsaquib8/stockwise` (MIT, Milestone 1 full build) + Private Ecosystem (`stockwise-harness`, `stockwise-pool`, `stockwise-pro`, `stockwise-slm`, `stockwise-hub` aligned on 100% pure Rust)

---

## 1. Intent & Why Now

StockWise (`v0.8.2`) grew into a 115-module, 57-command monolith (`src/main.rs` alone is 10,730 lines) trying to serve two incompatible audiences at once:
1. **Personal-finance & statutory tax accounting** (IRS, HMRC, CRA, and India ITR capital-gains tax, RSU/ESPP equity compensation, mutual funds, bonds, IPO boards, net-worth checkups, and FIRE goals).
2. **Active market monitoring & quantitative trading** (live terminal quotes, backtesting, WASM strategy plugins, paper trading, Indian broker orders, and an AI MCP server).

Because those two missions pulled in opposite directions, StockWise lost out on both ends of open-source adoption:
- Lightweight terminal watchers win stars through **zero-friction instant utility** (one command opens a live, color-coded watchlist and multi-lot P&L grid in milliseconds with one declarative config file).
- Quantitative trading frameworks win stars through **real streaming & execution infrastructure** (one unified event-driven engine where a single strategy runs unchanged across historical replay, live paper order-book matching, and live exchange/broker execution, backed by fast local tick/bar storage and open retail connectors).

Meanwhile, StockWise's existing trading paths are split across three incompatible codepaths:
- `src/backtest/` operates on batch daily Yahoo arrays (`Bars` of `Vec<f64>`),
- `src/simulator.rs` + `src/daemon.rs` polls a separate paper loop, and
- `src/brokers/` performs one-shot REST order placement with no shared event loop or strategy attachment.

**The Pivot:** Strip all ~70 personal-finance, tax, equity-comp, bond, mutual-fund, IPO, and game modules, and rebuild StockWise from scratch as a **100% homegrown, clean-room pure-Rust 1.97 algorithmic trading, market-data vault, live terminal, and MCP platform**—keeping all retail crypto, US, and Indian live broker connectors free and public (MIT) to maximize GitHub star velocity, while refocusing the five private repositories cleanly around quantitative data, institutional add-ons, and strategy AI.

### 1.1 Functional Workflow Parity (100% Clean-Room Homegrown Rust)

Without copying a single line of code, type name, wire format, or UI layout from external projects, StockWise delivers end-to-end functional parity across both layers of the user workflow in **100% pure Rust across all six repositories**:

1. **Instant Terminal Watcher & Position Grid Layer (Zero-Friction Surface):**
   - One-command instant launch (`stockwise` or `stockwise -w AAPL,NVDA,BTC-USD,RELIANCE.NS`) with zero API keys or setup.
   - Declarative watchlists, `Tab` / `Shift+Tab` group cycling, and multi-lot cost-basis positions (`qty` supporting both positive long and negative short/borrowed lots, `unit_cost`, and fixed commission `fee`) computing position value, weight %, average unit cost, day P&L, and total P&L.
   - Automatic pre-market and post-market extended-hours pricing, venue/feed routing tags (e.g., Binance, Coinbase, Alpaca, NSE/Zerodha), live target-currency conversion, four sort modes (`change%` with closed markets pushed last, `alpha`, `value`, `custom` user order), and modular display toggles (`summary`, `tags`, `fundamentals_strip`, `separators`, `holdings`).
2. **Full Quantitative Data, Strategy & Live Execution Layer (Deep Engine):**
   - **Normalized Message & Adapter Bus (`stockwise-bus`):** Every market subscription, tick, L1 quote, L2 order-book delta, candle, order command, and execution fill flows as a strongly typed Rust message decoupled from venue protocols.
   - **Automated Local Market-Data Vault (`stockwise-vault`):** Scheduled and on-demand historical downloading, live WebSocket tick/L2/candle stream recording, high-compression `.swv` binary storage, integrity verification, and CSV/SQLite export.
   - **Pluggable Multi-Venue Drivers (`stockwise-venues`):** Live WebSocket market feeds and authenticated order routing across crypto exchanges (Binance, Coinbase), US/global brokers (Alpaca, Interactive Brokers TWS TCP), and Indian brokers (Zerodha, Angel One, Upstox, Dhan, Fyers).
   - **Write-Once Strategy & Trading Terminal (`stockwise-engine` + `stockwise-tui`):** Identical strategy execution across Historical Vault Replay (Backtest + Walk-Forward/CPCV), Live Feed + Simulated Order-Book Matching (Paper Emulation), and Guarded Live Broker Routing, paired with interactive terminal candle charts, streaming indicators, L2 depth-of-market (DOM), and guarded order tickets.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
1. **Zero-Friction First Launch:** Running `stockwise` or `stockwise -w AAPL,BTC-USD,RELIANCE.NS` opens a live `ratatui` trading desk in `<50ms` with zero API keys, zero accounts, and zero mandatory config files (using keyless public crypto WebSockets + keyless equity quote feeds out of the box).
2. **Write-Once Strategy Parity:** One deterministic `Strategy` contract (authorable in **Native Rust**, **Declarative TOML**, or **Fuel-Metered WASM**) executes identically across three interchangeable backplanes:
   - **Historical Replay (`ReplayBackplane`)** over local ticks, L2 books, or OHLCV bars,
   - **Live Paper Matching (`PaperBackplane`)** matching simulated orders against live streaming exchange/broker bid-ask depth, and
   - **Live Venue Execution (`LiveBackplane`)** routing real orders through pre-trade risk guards to connected brokers and exchanges.
3. **Homegrown Local Time-Series Vault (`sw-vault`):** Record live tick/L2/candle streams and download historical series into compact local chunked binary segments (`~/.stockwise/vault/`) indexed by bundled SQLite WAL—no external Postgres, Redis, or Python setup required (`redis` dependency is removed from `Cargo.toml`).
4. **Open Public Retail Venue Drivers (`sw-venues`):** Ship real WebSocket market-data + authenticated REST/WS execution drivers in public MIT `stockwise` for:
   - **Crypto:** Binance, Coinbase (keyless live L1/L2/trade WebSockets + authenticated spot/perp execution).
   - **Global / US Equities:** Alpaca (live/paper WS + REST), Interactive Brokers (TWS / Client Portal Gateway), plus keyless Yahoo/Stooq fallback feed for instant watchlists and historical bars.
   - **India (NSE/BSE/NFO):** Zerodha Kite, Angel One SmartAPI, Upstox, Dhan, Fyers (upgraded from one-shot REST to unified `MarketFeed` + `ExecutionVenue` drivers with OS `keyring` credential storage and morning session health checks).
5. **Radical CLI & Codebase Simplification:** Cut 57 subcommands down to **9 cohesive commands** (`tui` [default], `watch`, `statusbar`, `vault`, `backtest`, `run`, `order`, `venue`, `mcp`/`connect`) and delete ~70 non-trading modules.
6. **Cohesive 6-Repository Ecosystem:** Align `stockwise`, `stockwise-pool`, `stockwise-pro`, `stockwise-slm`, `stockwise-hub`, and `stockwise-harness` so every repository serves algorithmic trading and quantitative research (zero statutory tax scope).

### Non-Goals
- Statutory tax filing, wash-sale / Section 104 / Canadian ACB / Schedule FA tax engines, or CPA audit workpapers.
- RSU/ESPP equity-compensation parsers, FIRE retirement planners, sovereign bond yield calculators, mutual fund screeners, IPO allotment trackers, scheduled email/Telegram news digests, or trading challenge games.
- Hosted multi-tenant SaaS custody of user broker secrets (all keys remain strictly local in the user's OS keyring or encrypted local files).
- Visual drag-and-drop GUI flowchart builders in v1.0 (TOML rules, WASM plugins, Native Rust traits, and MCP natural-language strategy authoring replace heavyweight desktop GUI builders cleanly for a terminal-native tool).

### Anti-Goals (Failure Conditions)
- **Borrowed DNA:** Any copied code, struct/trait names, file formats, or UI clones from `StockSharp`, `ticker`, or other trading repos. StockWise must have its own idiomatic Rust vocabulary, clean-room binary vault layout, and distinct visual identity.
- **Setup Gatekeeping:** Requiring a daemon, database server, config file, or API key before a new GitHub visitor can run `stockwise -w BTC-USD,NVDA` and see live streaming ticks.
- **Backtest-to-Live Skew:** Maintaining separate indicator math or order lifecycle rules between backtesting, paper trading, and live execution.
- **Floating-Point Accounting Drift:** Using `f64` for prices, order quantities, fills, cash balances, lot cost basis, or fee deductions.

---

## 3. Constraints & Engineering Invariants

1. **100% Pure Rust 1.97 (`edition = "2024"`) Across All 6 Repositories:** Zero Python, Go, or C# runtime scripts, training glue, or FFI wrappers anywhere in `stockwise`, `stockwise-pool`, `stockwise-pro`, `stockwise-slm`, `stockwise-hub`, or `stockwise-harness` (remove `pyproject.toml` and any legacy Python tooling; all ingestion, vault storage, ONNX/Candle inference, licensing, and execution run natively in Rust).
2. **Exact Financial Arithmetic:**
   - All prices, quantities, notional values, cash balances, lot cost bases, commissions, and statutory exchange fees use `rust_decimal::Decimal` (or fixed-scale `i64` minor units with explicit currency/instrument scale metadata) and deterministic integer remainder distribution.
   - `f64` is permitted strictly for analytical indicators and performance ratios (Sharpe, Sortino, Deflated Sharpe, PBO, volatility, drawdown %) with explicit `.clamp()` bounds and `Option<f64>` for warmup/insufficient-data windows.
3. **Deterministic Rule-Based Signals & Non-Advisory Policy:**
   - Any built-in signal or risk rule is deterministic, published in `docs/methodology.md`, returns `NO CALL` / inactive below data-coverage thresholds, and carries `DISCLAIMER.md` educational framing.
   - AI layers (`sw-mcp` and `stockwise-slm`) inspect data, author/backtest explicit user-requested strategies, and explain metrics—they **never** invent discretionary buy/sell recommendations or fabricate price targets/stops.
4. **Mandatory Live Execution Safety (`RiskGate`):**
   - `PaperBackplane` is always the default execution mode (`stockwise run`).
   - Switching to `LiveBackplane` requires explicit `--live`, passes every order command through `RiskGate` (max single-order notional, max position weight, max daily loss circuit-breaker, symbol allowlist, duplicate-order throttle, and instant `kill-switch`), and requires interactive TTY confirmation (or explicit `--yes-live` automation token capped by hard `RiskLimits` in config).
5. **Machine-Readable Parity:** Every non-TUI command supports `--json` and `--csv` with stable, versioned schemas.
6. **Verification Gate:** Every phase must pass:
   ```bash
   cargo +stable fmt --all -- --check
   cargo +stable clippy --all-targets --all-features -- -D warnings
   cargo +stable test --workspace
   ```

---

## 4. Approaches Considered

| Approach | Summary | Trade-offs | Decision |
| :--- | :--- | :--- | :--- |
| **1. Modular Cargo Workspace + Unified Async Event Engine (Open Retail Connectors)** | Split `stockwise` into focused workspace crates (`sw-types`, `sw-bus`, `sw-vault`, `sw-venues`, `sw-engine`, `sw-tui`, `sw-mcp`) compiled into one `stockwise` binary. Prune ~70 non-trading modules while salvaging battle-tested CPCV/walk-forward math, WASM plugin runner, OS keyring auth, broker charge models, and MCP installer. Keep all retail crypto/US/India connectors MIT-open. | Requires workspace extraction refactor upfront, but enforces strict compile-time boundaries, guarantees zero backtest/live skew, preserves single-binary zero-config UX, and maximizes open-source GitHub star appeal. | **Selected** |
| **2. Greenfield Single-Crate Rewrite** | Delete all files in `src/` and rewrite everything inside one crate from zero. | Avoids multi-crate Cargo wiring initially, but throws away working, heavily tested CPCV/Deflated-Sharpe stats, keyring integration, WASM fuel sandbox, and 14-client MCP installer, and allows cross-module coupling to creep back in. | Rejected |
| **3. Mandatory Background Daemon + Thin Clients** | Build a local socket daemon first (`stockwised`) and make TUI, CLI, and MCP pure thin RPC clients. | Great for 24/7 headless recording, but adds daemon lifecycle/port/socket friction on first launch, hurting the 5-second `stockwise -w AAPL,BTC-USD` trial experience. (Headless `stockwise run --headless` and `stockwise vault record` give 24/7 capability without forcing a daemon on casual TUI users.) | Rejected as default (supported optionally via headless subcommands) |

---

## 5. System Architecture (`iamsaquib8/stockwise`)

### 5.1 Cargo Workspace Layout

```text
stockwise/
├── Cargo.toml                  # Workspace root + final `stockwise` binary crate
├── src/
│   ├── main.rs                 # Thin clap entrypoint (<400 lines) dispatching 9 commands
│   └── cli/                    # Thin command handlers (--json / --csv / TUI launch)
└── crates/
    ├── stockwise-types/        # Decimal/minor-unit Money, Price, Qty, InstrumentId, InstrumentSpec
    │                           # (SpotEquity, SpotCrypto, LinearPerp, Future, OptionContract), Tick, Bar,
    │                           # OrderBookL2, Order, Fill, Lot, Position, RiskLimits, Error enums
    ├── stockwise-bus/          # Deterministic EventEnvelope, MonotonicSeq, Clock (Simulated vs Wall),
    │                           # typed pub/sub channels (MarketEvent, OrderIntent, ExecutionEvent)
    ├── stockwise-vault/        # Local time-series vault: chunked binary `.swv` tick/L2/bar files
    │                           # + SQLite WAL catalog (`catalog.db`), k-way merge cursor, stream recorder
    ├── stockwise-venues/       # `MarketFeed` + `ExecutionVenue` traits, reconnect/rate-limit supervisor,
    │                           # OS keyring credentials, symbol mapper, and open venue drivers:
    │                           #   crypto: binance, coinbase
    │                           #   global: alpaca, ibkr (TWS/IB Gateway TCP 7497/7496), keyless_quotes
    │                           #   india:  zerodha, angel, upstox, dhan, fyers
    ├── stockwise-engine/       # Multi-instrument `Strategy` trait (Native Rust, TOML v2, WASM ABI v2),
    │                           # streaming incremental indicators, PortfolioLedger (signed delta-1 lots),
    │                           # per-currency `RiskGate`, CostModel, Replay/Paper/Live Backplanes,
    │                           # Walk-Forward / CPCV / PBO / Deflated Sharpe / Monte Carlo evaluator
    ├── stockwise-tui/          # Zero-friction `ratatui` live trading terminal + `<5ms` statusbar renderer
    └── stockwise-mcp/          # `rmcp` stdio/HTTP MCP server (~15 trading tools) + 14-client `connect`
```

### 5.2 Unified Event Loop & Environment Parity

```text
  ┌─────────────────────────────────────────────────────────────────────┐
  │                   Strategy Instance (Write Once)                    │
  │     Native Rust `trait Strategy`  │  TOML Rules  │  WASM (`wasmi`)  │
  └───────────────────▲─────────────────────────────────┬───────────────┘
                      │ MarketEvent / ExecutionEvent    │ OrderIntent
  ┌───────────────────┴─────────────────────────────────▼───────────────┐
  │              sw-engine Runtime + PortfolioLedger + RiskGate         │
  │                 (sw-bus deterministic sequenced loop)               │
  └───────────────────▲─────────────────────────────────┬───────────────┘
                      │                                 │
        ┌─────────────┴─────────────┬───────────────────┴─────────────┐
        ▼                           ▼                                 ▼
 [ ReplayBackplane ]         [ PaperBackplane ]                [ LiveBackplane ]
 • Simulated Clock           • Wall Clock                      • Wall Clock
 • Reads `sw-vault`          • Live `sw-venues` WS feed        • Live `sw-venues` WS feed
   ticks / L2 / bars         • Local L1/L2 matching engine     • Real `ExecutionVenue` orders
 • Local fill + CostModel    • Live slippage + CostModel       • Reconciles broker fills/cancels
```

Because `Strategy` only sees `EventEnvelope<MarketEvent>` and `EventEnvelope<ExecutionEvent>` alongside `Clock::now_utc()` and `PortfolioSnapshot`, and only emits `OrderIntent` (`Market`, `Limit`, `Stop`, `StopLimit`, `Cancel`, `Amend`), **zero lines of strategy or indicator code change** when moving from 5-year tick/bar replay to live paper matching to live broker execution.

### 5.3 Homegrown Local Market Vault (`sw-vault`)

- **Directory layout:** `~/.stockwise/vault/`
  - `catalog.db` (SQLite WAL): registered instruments, recorded date ranges, bar resolutions, corporate-action split/dividend factors, and checksum manifests.
  - `segments/<venue>/<symbol>/<kind>/<YYYY-MM>.swv`: immutable/append-only little-endian binary segment files with a compact 32-byte `SWV1` magic header, fixed-width delta-timestamped records (`TickRecord`, `BookLevelDelta`, `BarRecord` using fixed-scale `i64` price/qty mantissas), and CRC32 frame integrity so historical replays stream via memory-mapped sequential reads at millions of events per second in pure Rust.
- **Commands:**
  - `stockwise vault pull NVDA,BTC-USD --from 2021-01-01 --resolution 1m,1d`
  - `stockwise vault record --venue binance --symbols BTCUSDT,ETHUSDT --depth l2`
  - `stockwise vault ls` / `stockwise vault verify` / `stockwise vault export --csv`

### 5.4 Zero-Friction Configuration & CLI Surface

Inspired by the effortless ergonomics that win developer stars—while built cleanly in TOML (`~/.config/stockwise/config.toml` or local `./stockwise.toml`, with optional `.yaml` import convenience if desired, though **builder call: standardize on `stockwise.toml` as primary Rust-idiomatic config**):

```toml
refresh_ms = 1000
currency = "USD"
default_mode = "paper" # never "live" implicitly

[display]
summary = true
holdings = true
fundamentals_strip = true # open, prev_close, day_range, 52w_range, volume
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

**The 9 Top-Level Commands (replacing 57 legacy commands):**
1. `stockwise` (or `stockwise tui` / `stockwise -w AAPL,BTC-USD`): Launch the live interactive trading terminal immediately.
   - `Tab` / `Shift+Tab`: cycle watchlist groups.
   - `1` Watchlist & Multi-Lot P&L Grid · `2` Candle Chart & Streaming Indicators · `3` Live L2 Depth-of-Market (Order Book) · `4` Strategy & Paper/Live Execution Monitor · `o` Guarded Order Ticket · `s` Cycle sort (`change%`, `value`, `alpha`, `custom`) · `!` Emergency Cancel-All / Kill-Switch.
2. `stockwise watch [SYMBOLS...]`: One-shot or streaming CLI table (`--json`, `--csv`, `--stream`) for shell pipelines.
3. `stockwise statusbar`: `<5ms` cached quote/P&L snippet for `tmux`, `waybar`, `sketchybar`, or `starship`.
4. `stockwise vault <pull|record|ls|verify|export>`: Manage local historical & recorded tick/L2/bar datasets.
5. `stockwise backtest <STRATEGY> [flags]`: Run single-instrument or universe replay from `sw-vault` (or auto-fetched bars), including `--walkforward`, `--cpcv`, and `--monte-carlo`.
6. `stockwise run <STRATEGY> [--paper | --live] [--headless]`: Run one or more strategies in real time against live streaming venue feeds.
7. `stockwise order <buy|sell|cancel|status|positions>`: Direct CLI order preview & execution against paper ledger or connected live venue (always gated by `RiskGate`).
8. `stockwise venue <ls|login|status|test>`: Manage exchange/broker sessions in OS `keyring` and verify WebSocket + REST connectivity.
9. `stockwise mcp` & `stockwise connect [CLIENT]`: Run the trading MCP server and auto-register it across Claude, Cursor, Gemini CLI, Antigravity, Codex, Windsurf, Zed, and VS Code.

---

## 6. Codebase Disposition Matrix (Salvage vs. Prune)

### Salvage & Refactor into Workspace Crates (~20% of current repo)
- **Quantitative Validation (`src/backtest/{cpcv,walkforward,stats,costs}.rs` -> `sw-engine`):** Keep Combinatorially Purged Cross-Validation, Probability of Backtest Overfitting, Probabilistic/Deflated Sharpe, Monte Carlo bands, and India/US brokerage + STT/slippage `CostModel` (upgrading ledger balances to `Decimal`).
- **WASM Sandbox & TOML Strategy Parser (`src/backtest/{plugin,rules}.rs`, `src/conditions.rs` -> `sw-engine`):** Adapt from batch-array evaluation to streaming incremental bar/tick evaluation.
- **Technical Indicators (`src/technical.rs`, `src/backtest/indicators.rs` -> `sw-engine`):** Convert/pair batch indicators with O(1) incremental streaming state machines (`SmaState`, `EmaState`, `RsiState`, `AtrState`, `VwapState`, `MacdState`, `BollingerState`).
- **Broker Auth & Charge Foundations (`src/brokers/{angel,zerodha,upstox,dhan,fyers,secrets,charges}.rs` -> `sw-venues`):** Keep OS `keyring` secret management, TOTP/checksum helpers, and statutory charge calculators; add WebSocket market streams and adapt to `ExecutionVenue`.
- **Money & Clock Primitives (`src/money.rs`, `src/clock.rs` -> `sw-types` / `sw-bus`):** Add `rust_decimal` and expand `Clock` for deterministic nanosecond/millisecond simulated replay.
- **TUI & MCP Scaffolding (`src/tui/`, `src/mcp.rs`, `src/connect.rs`, `src/commands/statusbar.rs` -> `sw-tui` / `sw-mcp`):** Keep terminal restore guards, theme engine, statusbar formatter, `rmcp` transport setup, and 14-client `stockwise connect` installer.

### Delete Completely (~80% of current repo — ~70+ modules)
- **All Tax & Equity-Comp Modules:** `tax.rs`, `tax_ca.rs`, `tax_uk.rs`, `tax_foreign.rs`, `tax_income.rs`, `tax_pool.rs`, `tax_reconcile.rs`, `tax_export.rs`, `sellpreview.rs`, `lot_method.rs` (tax-specific pooling), `equity_comp/`, `commands/{tax_season,tax_pooled,taxpreview,equity_comp}.rs`, `fixtures/tax_pnl/`.
- **Personal Wealth, Funds, Bonds & CAS Importers:** `networth.rs`, `wealth.rs`, `goals.rs`, `income.rs`, `bleed.rs`, `pta_export.rs`, `offmarket.rs`, `funds.rs`, `bonds.rs`, `gsec.rs`, `commodity.rs`, `xlsx.rs`, `commands/{networth,planning,income,funds,bonds,commodities,casbridge,imports,continuity}.rs`, `continuity.rs`.
- **IPO, Fundamental Screeners, Practice Game & Digest Bloat:** `ipo.rs`, `ipo_fallback.rs`, `ipo_log.rs`, `ipo_model.rs`, `ipo_verdict.rs`, `practice/`, `business_groups.rs`, `results.rs`, `results/`, `insider.rs`, `verdict.rs`, `picks.rs`, `picks_log.rs`, `scorecard.rs`, `screen_query.rs`, `screen_query/`, `checkup.rs`, `xray.rs`, `hot.rs`, `pulse.rs`, `digest.rs`, `notify.rs`, `i18n.rs`, `backup.rs` (legacy tax/portfolio archive), `lettre` & `redis` crate dependencies.

---

## 7. Six-Repository Ecosystem Restructuring

| Repository | Visibility | New Focused Role | Key Restructuring Actions |
| :--- | :--- | :--- | :--- |
| **`iamsaquib8/stockwise`** | **Public (MIT)** | Core Rust algorithmic trading engine, `sw-vault` local market store, all retail crypto/US/India live venue connectors, live `ratatui` trading desk, and trading MCP server. | Extract 7-crate Cargo workspace, prune ~70 non-trading modules, ship star-focused README with live VHS GIF and 1-command quickstart. |
| **`iamsaquib8/stockwise-pool`** | **Private** | Point-in-time historical tick/L2/bar data lake, survivorship-bias-free universes, `rayon` cluster CPCV sweeps, and leakage-guarded (`training_cutoff`) ONNX/GBDT alpha models & Strategy Base-Rate Atlases. | Keep existing pure-Rust PIT lake & anti-leakage pipeline; add intraday bar & L1/L2 tick `.swv` export tooling compatible with `sw-vault`. |
| **`iamsaquib8/stockwise-pro`** | **Private** | Commercial institutional quant & execution add-on packs distributed via offline Ed25519 certificates (`pro-fix` FIX 4.2/4.4 DMA adapter, `pro-options` real-time Greeks/vol-surface & auto-hedging desk, `pro-execution` TWAP/VWAP/Iceberg multi-account smart router). | Move legacy IRS/HMRC/CRA/ITR tax pack scaffold to `archive/legacy-tax-packs` branch and replace `main` with institutional trading pack workspace crates compiling against `sw-types`/`sw-venues`/`sw-engine`. |
| **`iamsaquib8/stockwise-slm`** | **Private** | Local & hosted Small Language Models fine-tuned strictly for natural-language-to-strategy compilation (TOML/WASM), deterministic `sw-mcp` tool routing, and CPCV/overfitting audit explanations. | Purge all Form 8949 / Sec. 104 / RSU tax training datasets; regenerate SFT/GRPO trajectories purely from the streamlined 9-command CLI and ~15-tool `sw-mcp` schema. |
| **`iamsaquib8/stockwise-hub`** | **Private** | Offline-first Ed25519 license signer, `dl.stockwise.dev` R2 registry for Pro alpha models & institutional packs, `ai.stockwise.dev` PoW gateway, and zero-knowledge encrypted strategy/config backup relay. | Remove statutory tax-pack perpetual-fallback logic from `cert.rs` and update entitlement IDs to quant/institutional packs (`pro-fix`, `pro-options`, `pro-execution`, `quant-atlas-pro`). |
| **`iamsaquib8/stockwise-harness`** | **Private** | Master ecosystem architecture blueprint, cross-repo `cargo-deny` & supply-chain checks, coding benchmarks, and universal AI agent rule synchronizer. | Delete `knowledge/TAX_MATH_SPEC.md`; update `REPOS_MAP.md`, `ARCHITECTURE_DEEP_DIVE.md`, and synced `AGENTS.md`/`CLAUDE.md`/`GEMINI.md` across all 6 repos to reflect the trading-only architecture. |

---

## 8. Phased Delivery Sequence (High-Level)

1. **Phase 1 — Great Pruning & Workspace Extraction (`stockwise` + `stockwise-harness`):** Delete ~70 non-trading modules, add `rust_decimal`, create `sw-types` and `sw-bus`, and get a clean, compiling 7-crate workspace with salvaged math/keyring/MCP tests passing.
2. **Phase 2 — Homegrown Market Vault (`sw-vault`) & Keyless Instant Feeds (`sw-venues` Phase A):** Implement `.swv` binary tick/bar storage + SQLite catalog, plus keyless Binance/Coinbase WebSocket feeds and Yahoo/Stooq fallback bars so `stockwise -w AAPL,BTC-USD,RELIANCE.NS` streams live immediately.
3. **Phase 3 — Unified Strategy & Execution Engine (`sw-engine`):** Build streaming incremental indicators, `Strategy` trait (Rust + TOML + WASM), `PortfolioLedger` (`Decimal` multi-lot accounting), `RiskGate`, `ReplayBackplane` (with salvaged Walk-Forward/CPCV/Deflated-Sharpe), and `PaperBackplane` (live L1/L2 simulated matching).
4. **Phase 4 — Authenticated Live Broker Connectors (`sw-venues` Phase B) & `LiveBackplane`:** Wire Alpaca, IBKR, Zerodha, Angel One, Upstox, Dhan, and Fyers into unified streaming + `LiveBackplane` order execution with session health checks and dry-run/live confirmation guards.
5. **Phase 5 — Star-Magnet Live Trading TUI (`sw-tui`), Slim MCP (`sw-mcp`), README & Private Repo Alignment:** Ship the tabbed watchlist/chart/DOM/strategy `ratatui` desk, `<5ms` statusbar, ~15-tool `sw-mcp` server, VHS demo GIF README, and align `stockwise-harness`, `stockwise-pro`, `stockwise-hub`, `stockwise-pool`, and `stockwise-slm`.

---

## 9. Confirmed Partner Decisions, Architect Calls & Builder Scope

### Confirmed Partner Decisions
1. **Open Public MIT Core & Retail Connectors:** Keep the entire 7-crate engine, `stockwise-vault`, `stockwise-tui`, `stockwise-mcp`, and all retail crypto, US, and Indian live broker connectors free and open-source in public MIT `stockwise` to maximize adoption and GitHub stars.
2. **Milestone 1 vs. Milestone 2 Repository Scope:** Milestone 1 delivers the complete public `stockwise` v1 workspace end-to-end, updates `stockwise-harness` as the master pure-Rust trading blueprint, and aligns private-repo schemas/manifests/`.swv` vault exporters (`stockwise-pool`, `stockwise-pro`, `stockwise-slm`, `stockwise-hub`). Full commercial feature build-outs inside `stockwise-pro` (`pro-fix`, `pro-options`, `pro-execution`) and pure-Rust dataset/model retraining in `stockwise-slm` follow in Milestone 2.
3. **100% Clean-Slate Local State Cutover (`v1.0.0`):** No legacy migration shims for `v0.8.2` tax or personal-finance JSON files under `~/.stockwise/`; preserve OS `keyring` broker credential compatibility.
4. **100% Pure Rust Everywhere:** Every repository, tool, data pipeline, and binary across the StockWise ecosystem is strictly native Rust.

### Settled Architect Calls (Reviewable)
1. **Unclaimed `crates.io` Workspace Crate Names & Pure-Rust Packaging (Architect Call):** Prefix internal workspace crates with `stockwise-*` (`stockwise-types`, `stockwise-bus`, `stockwise-vault`, `stockwise-venues`, `stockwise-engine`, `stockwise-tui`, `stockwise-mcp`) so `cargo publish --workspace` succeeds cleanly on `crates.io`; remove legacy `pyproject.toml` PyPI wrapper in favor of `crates.io`, `cargo-binstall`, Homebrew, Docker, and GitHub Release binaries.
2. **Delta-1 Execution Scope + Future-Proof `InstrumentSpec` (Architect Call):** `stockwise-types` models equities, spot crypto, linear perps, futures, and option contracts from Phase 1 so contract specs never force a breaking rewrite; public `stockwise` v1 executes **long/short delta-1 instruments** (cash/margin equities, spot crypto, linear perps, and NFO/equity futures with contract multipliers and signed quantities), while multi-leg Options Greeks, IV surfaces, and automated delta/vega hedging remain in `stockwise-pro` (`pro-options`).
3. **Multi-Instrument / Cross-Venue Strategies & Clean-Break WASM/TOML v2 ABI (Architect Call):** A `Strategy` instance may subscribe to multiple `InstrumentId`s across multiple venues simultaneously (replayed via a deterministic k-way timestamp min-heap over `.swv` segments). Both TOML rules and `wasmi` WASM plugins make a clean break to **ABI v2** using fixed-scale `i64` price/quantity mantissas and typed `OrderIntent`s (no `v0.8.2` `f64` bar-only compatibility shims).
4. **Separated Holdings vs. Execution Ledgers & Per-Currency `RiskGate` (Architect Call):** Declarative `[[lots]]` in `stockwise.toml` drive zero-login watch-only holdings P&L in the TUI, kept strictly separate from stateful `PaperBackplane` fills (`~/.stockwise/paper.db`) and `LiveBackplane` broker-reconciled positions. Pre-trade `RiskGate` limits (`max_order_notional`, `max_daily_loss`, `max_position_weight_pct`) are enforced natively per venue settlement currency (eliminating stale-FX failure modes in live order routing), while the TUI summary header converts totals to display `currency` via live FX quotes.
5. **Air-Gapped `stockwise-pro` Superset Binary & IBKR TWS Socket Transport (Architect Call):** `stockwise-pro` compiles a separate commercial superset binary linking public `stockwise-*` traits + `stockwise-hub` offline Ed25519 certificate verification, keeping public MIT `stockwise` 100% free of proprietary stubs or dead license checks. `stockwise-venues::ibkr` targets the native **TWS / IB Gateway TCP socket protocol (ports 7497 paper / 7496 live)** in pure Rust rather than the Java Client Portal REST wrapper.

### Delegated to the Builder
The following implementation details are intentionally delegated to the engineering plan and builder without requiring further product decisions:
- Exact byte alignment and compression block size inside `.swv` segment frames (e.g., raw fixed-width little-endian structs vs optional `flate2`/delta block framing), provided sequential replay exceeds 1M events/sec and includes magic/version/CRC headers.
- Internal channel topology in `stockwise-bus` (single-threaded deterministic priority queue for `ReplayBackplane` vs bounded `tokio::sync::mpsc` / `broadcast` channels for `PaperBackplane` and `LiveBackplane`).
- Exact keyboard bindings inside secondary TUI panels beyond `Tab`/`Shift+Tab` group cycling, `1-4` view switching, `o` order ticket, `s` sort cycling, and `!` emergency kill-switch.
- Order of rolling out the 9 individual `stockwise-venues` drivers within Phases 2 and 4 (recommended builder order: Keyless Quotes + Binance + Coinbase -> Alpaca -> Zerodha/Angel -> Upstox/Dhan/Fyers -> IBKR).
