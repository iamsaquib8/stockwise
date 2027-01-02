# StockWise OpenAlgo-Parity & Gateway Master Plan (Approach A)

> **For agentic workers:** This is a multi-phase program spanning 12 independent deliverable issues. Execute one issue at a time in its own worktree (`superpowers:using-git-worktrees`) using `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans`. Before implementing any large issue (`size/L` or `size/XL`), break that issue into a dedicated task-level plan under `docs/superpowers/plans/` if needed.

**Goal:** Turn StockWise into a single-binary, Rust-native, safer and faster drop-in replacement for OpenAlgo — with full `/api/v1` + WebSocket gateway compatibility, direct Indian/US broker streaming, authenticated webhooks, server-side RMS, deeply integrated TUI (`#733`) + Web Command Center (`serve --ui`), Options Analytics, Shadow-Live verification, and SEBI April 2026 compliance.

**Architecture:** Introduce a new `crates/stockwise-gateway` crate (`axum` 0.8 + `tokio` + `tokio-tungstenite`) behind the `server` feature, sharing one in-process event bus (`stockwise-bus`), one `Decimal` risk/ledger engine (`stockwise-engine`), one CRC32 vault (`stockwise-vault`), and upgraded direct broker feeds (`stockwise-venues`). Both `stockwise tui` and `stockwise serve --ui` subscribe to this gateway bus, while `stockwise dashboard` retains its strict read-only privacy contract.

**Tech Stack:** Rust 1.89+ (edition 2024), `axum` 0.8, `tokio`, `tokio-tungstenite` 0.30, `rust_decimal` 1.36, `rusqlite` 0.43, `ratatui` 0.30, `keyring` 4, `wasmi` 2, zero-CDN bundled HTML5/Canvas/JS.

**Spec:** [docs/superpowers/specs/2027-01-02-openalgo-parity-and-gateway-design.md](../specs/2027-01-02-openalgo-parity-and-gateway-design.md)

## Global Constraints

- Rust 1.89 or newer, edition 2024 (`cargo +stable fmt --all -- --check`, `clippy --workspace --all-targets --all-features --locked -- -D warnings`, `test --workspace --all-features --locked`, `python3 scripts/changelog.py check`).
- Exact `rust_decimal::Decimal` for all prices, quantities, balances, margins, fees, breakevens, and P&L (`f64` only for indicators, charts, Greeks, and statistical ratios).
- All file paths resolved exclusively through `stockwise_types::folders` so `STOCKWISE_DATA_DIR` isolates every file (`tests/one_folder.rs`).
- All secrets stored exclusively in `stockwise_venues::secrets` (OS keyring); never printed, logged, or returned in JSON/error messages.
- All unit and integration tests run 100% offline against local mock HTTP/WS servers.
- Paper/Analyzer mode is the default everywhere; real-money broker forwarding stays refused until `#515` + `#269` are satisfied; MCP never confirms or sends live orders.
- Clean-room MIT Rust implementation — never copy AGPL code from OpenAlgo.
- Every user-visible CLI/API/UI change updates `docs/commands.md` (checked by `tests/docs_commands.rs`) and adds a `changelog.d/` fragment.

## Review Focus

Seven high-risk failure modes that must be pinned by tests in their owning phases:

1. **Duplicate webhook retries (TradingView / ChartInk):** Network timeouts often cause TradingView to re-POST the same alert within seconds. Without an idempotency key + time-window deduplication store in Phase 3 (Issue A5), a single signal double-buys.
2. **Stale broker quotes or silent WebSocket drops during active orders:** If an upstream broker socket stalls without closing TCP, feeding a 90-second-old cached tick into `placesmartorder`, `GTT/OCO`, or `MTM RMS` triggers false fills or stops. Phase 1 (A2) and Phase 2 (A3) must enforce per-tick freshness timestamps and refuse execution on stale prices.
3. **Analyzer ↔ Live mode confusion across surfaces:** Toggling Analyzer mode from API, TUI, or Web UI must be atomic, broadcast immediately to every connected client, and **never** allow HTTP/Web/MCP to arm real-money `Live` mode (remote toggles may only switch between `Analyze`/`Propose`/`ShadowLive`/`Sandbox` or down-shift `Live → Analyze`) (Issues A1, A9, A10).
4. **Reverse-proxy / Docker IP misidentification:** OpenAlgo suffered total lockouts when behind Docker/Nginx (`172.x.x.x`). Phase 1 (A1) must bind `127.0.0.1` by default, require explicit `--trust-proxy` CIDR allowlists before reading `X-Forwarded-For`, and never lock out localhost recovery.
5. **Broker WS symbol-budget starvation:** Indian brokers cap WebSocket subscriptions (e.g. 500–3,000 tokens). Heavy option-chain or scanner views must never evict active execution/SL-monitoring symbols — Phase 1 (A2) and Phase 5 (A11) must enforce priority tiers (Execution > Active Watchlist > Analytics Poll).
6. **Concurrent out-of-process writes while `stockwise serve` is active:** Direct CLI/MCP mutations to `paper.db` while the gateway holds in-memory `RiskGate`/MTM/GTT state would desync limits. Phase 1 (A1) must enforce `gateway.lock` single-writer coordination (auto-proxy or explicit refusal).
7. **OpenAlgo `/api/v1` JSON number compatibility vs. internal `Decimal` precision:** Because `rust_decimal` uses `serde-with-str`, Phase 1 (A1) must serialize `/api/v1/*` via dedicated numeric DTOs for drop-in Python `openalgo` SDK compatibility while preserving exact `Decimal` strings internally and on `/api/v2/*`.

---

## Workspace & Crate Layout Additions

- **New crate:** `crates/stockwise-gateway/`
  - `src/lib.rs` — `GatewayConfig`, `GatewayState`, `GatewayServer::bind_and_serve`
  - `src/auth.rs` — OS-keyring scoped API keys, constant-time verification, IP allowlist, per-key token-bucket rate limiter
  - `src/openalgo_v1.rs` — Drop-in OpenAlgo `/api/v1/*` handlers (`ping`, `funds`, `holdings`, `positionbook`, `orderbook`, `tradebook`, `quotes`, `multiquotes`, `depth`, `history`, `intervals`, `symbol`, `search`, `analyzer/*`, `placeorder`, `placesmartorder`, `splitorder`, `basketorder`, `modifyorder`, `cancelorder`, `cancelallorder`, `closeposition`)
  - `src/v2.rs` — Native StockWise `/api/v2/*` endpoints (`orders/preview`, `strategies/{name}/drift`, `tested`, `proposals`, `health/latency`, `brokers/sessions`, `vault/sync`)
  - `src/ws.rs` — Unified WebSocket multiplexer (`ws://127.0.0.1:8765`) + priority subscription manager + stream-vs-poll router
  - `src/webhooks.rs` — TradingView, ChartInk, AmiBroker, generic HMAC-verified webhook router + idempotency SQLite store
  - `src/audit.rs` — Structured request/decision/latency SQLite audit log under `stockwise_types::folders`
  - `src/ui/` — Interactive Web Command Center (`serve --ui`) assets & handlers (strictly separate from read-only `src/cli/dashboard/`)
- **Modified crates:**
  - `crates/stockwise-venues/src/` — `BrokerDataFeed` + `BrokerStream` traits, shared SQLite `instrument_master.rs`, `oauth.rs` loopback login helper, failover router, Dhan Sandbox adapter, direct quote/depth/history/WS support in `zerodha.rs`, `dhan.rs`, `upstox.rs`, `angel.rs`, `fyers.rs`, `alpaca.rs`
  - `crates/stockwise-engine/src/` — `smart_orders.rs` (GTT/OCO/TSL, position-delta, freeze-qty slicer), `mtm_rms.rs` (portfolio/strategy MTM stop/target/auto-square-off), `options.rs` (Black-Scholes, Greeks, payoff, Max Pain, GEX), `shadow.rs` (Shadow-Live dual-run tracker), `sebi.rs` (algo_id, rate caps, compliance log)
  - `crates/stockwise-vault/src/` — `historify.rs` (bulk multi-interval sync scheduler, data quality audit, Parquet/CSV export)
  - `crates/stockwise-tui/src/` — Gateway WS client + remote mode (`--remote`), Analyzer HUD, Webhook Inspector pane, Keyboard Scalping Pad, Approval Queue pane, Bar-Replay Paper Trainer, Options Chain/Payoff pane (built directly on `#733` multi-pane layout)
  - `src/cli/` — `serve.rs`, `webhook.rs`, `stream.rs`, `venue.rs` (OAuth login + `ip-check`), `options.rs`, `vault.rs` (`sync`, `audit`, `export`)

---

## Phased Delivery Roadmap & Dependency Graph

```text
Phase 1 (Foundation)          Phase 2 (Broker Independence)     Phase 3 (Automation & Data)
  A1: Local HTTP Gateway ───┬──▶ A3: Direct Broker Feeds/WS ───▶ A5: Webhooks + RiskGate
  A2: WS Multiplexer     ───┘    A4: OAuth Login + Profiles      A6: Smart Orders + MTM RMS
                                                                 A7: Historify Vault Sync
                                                                 A8: Python SDK + Runner
                                           │
                                           ▼
                    Phase 4 (Best-in-Class UI & TUI)
                      A9:  TUI Command Desk (#733+ Scalping, Inspector, Replay)
                      A10: Web Command Center (`serve --ui`: Charts, Replay, Flow→TOML)
                                           │
                                           ▼
                    Phase 5 (Derivatives & Production Readiness)
                      A11: Options Analytics & Multi-Leg Sandbox (builds on #734)
                      A12: Shadow-Live, SEBI 2026 Compliance & Headless VPS + Remote TUI
```

---

## Detailed Phase & Issue Breakdown

### Phase 1 — Core Local Gateway & Live Event Bus

#### Issue A1: Local HTTP Gateway (`stockwise serve`) with OpenAlgo `/api/v1` Compatibility & Analyzer Routing
- **Labels:** `enhancement`, `security`, `size/L`
- **Core deliverables:**
  - Create `crates/stockwise-gateway` and wire `stockwise serve [--host 127.0.0.1] [--port 5000] [--ws-port 8765] [--mode analyze] [--trust-proxy CIDR]`.
  - Implement OS-keyring scoped API key management (`stockwise serve key create|list|revoke`) with constant-time compare, per-key scopes (`read`, `paper`, `webhook`), rate limiting, and zero secret echo.
  - Implement full OpenAlgo `/api/v1` contract (`ping`, `funds`, `holdings`, `positionbook`, `orderbook`, `tradebook`, `quotes`, `multiquotes`, `depth`, `history`, `intervals`, `symbol`, `search`, `analyzer/status`, `analyzer/toggle`, `placeorder`, `placesmartorder`, `splitorder`, `basketorder`, `modifyorder`, `cancelorder`, `cancelallorder`, `closeposition`) backed by StockWise's `PaperAccount` + `RiskGate` + `CostModel`.
  - Implement native `/api/v2` endpoints: `/api/v2/orders/preview` (exact charges + breakeven + RiskGate dry-run), `/api/v2/strategies/{name}/drift`, `/api/v2/tested`, `/api/v2/proposals`, `/api/v2/health/latency`.
  - Record every request/response latency and RiskGate verdict to SQLite under `stockwise_types::folders`.
- **Verification:** Offline `axum` router tests covering every `/api/v1` and `/api/v2` route, auth failure, rate limit, reverse-proxy CIDR guard, Analyzer-mode default refusal of live forwarding, and localhost p99 latency check.

#### Issue A2: Unified WebSocket Multiplexer (`ws://127.0.0.1:8765`) & Smart Stream-vs-Poll Budget
- **Labels:** `enhancement`, `performance`, `size/L`
- **Core deliverables:**
  - In-process WebSocket server supporting OpenAlgo-compatible subscribe/unsubscribe JSON envelopes (`LTP`, `QUOTE`, `DEPTH`, `ORDER_UPDATE`) plus native StockWise system channels (`risk`, `webhooks`, `proposals`, `sync`, `workspace`).
  - Reference-counted upstream subscription manager: 1 upstream broker stream shared by N local subscribers (TUI, Web UI, Python SDK, MCP, strategies).
  - Priority-tiered stream-vs-poll budgeter: `P0 Execution/RMS` > `P1 Active Watchlist/Scalp` > `P2 Background Analytics (REST poll)`.
  - Staleness watchdog (tags age on every tick; emits `feed_stale` and trips RiskGate refusal if silent beyond threshold) + optional direct `.swv` tick recording hook.
- **Verification:** Offline mock upstream WS server tests verifying fan-out to multiple clients, reference-count cleanup on disconnect, priority eviction protection, reconnect with backoff, and staleness rejection.

---

### Phase 2 — Direct Broker Independence (Drop External OpenAlgo)

#### Issue A3: Direct Broker Quotes, L2 Depth, Historical Bars & WebSocket Feeds
- **Labels:** `enhancement`, `rust`, `size/L`
- **Dependencies:** A2; generalizes `#735` (NSE/BSE L2 book) beyond OpenAlgo; aligns with `#269`.
- **Core deliverables:**
  - Define `BrokerDataFeed` and `BrokerStream` traits in `crates/stockwise-venues/src/traits.rs`.
  - Shared daily SQLite **Instrument Master** (`crates/stockwise-venues/src/instrument_master.rs`) normalizing NSE, BSE, NFO, US, and Crypto symbols + lot size, tick size, and freeze qty across brokers.
  - Implement direct quotes, batch `multiquotes`, L2 market depth, historical intraday/daily candle backfill, and live WebSocket streaming for `zerodha`, `dhan` (+ **Dhan Sandbox**), `upstox`, `angel`, `fyers`, and `alpaca`.
  - Ordered multi-source failover chain in `stockwise.toml` (e.g. `quotes_chain = ["dhan", "zerodha", "yahoo"]`) with per-broker circuit breaker and source+age tagging.
- **Verification:** Offline mock HTTP + binary/JSON WS server tests for each broker adapter + failover + instrument-master caching under `STOCKWISE_DATA_DIR`.

#### Issue A4: Loopback OAuth Daily Session Login, Expiry Alerts & Multi-Account Broker Profiles
- **Labels:** `enhancement`, `ux`, `security`, `size/M`
- **Core deliverables:**
  - Ephemeral `127.0.0.1` OAuth redirect callback (`stockwise venue login <broker> --browser`) so Indian broker daily login takes one click in the browser and writes the token straight to the OS keyring (zero manual JSON pasting, zero remote callback server).
  - Exact broker session expiry tracker (`venue status --live`) with pre-market expiry alerts (desktop, Telegram/Slack/Discord, TUI HUD badge, Web UI banner).
  - Named multi-broker profiles in `stockwise.toml` (`[brokers.zerodha_main]`, `[brokers.dhan_swing]`, `[brokers.alpaca_paper]`) allowing concurrent multi-broker routing in one StockWise instance.
- **Verification:** Offline loopback OAuth redirect tests (including state/CSRF mismatch rejection), expiry warning boundary tests, and multi-profile isolation tests.

---

### Phase 3 — Webhooks, Smart Execution, Historify Vault & SDK Ecosystem

#### Issue A5: Authenticated Inbound Webhooks (TradingView, ChartInk, AmiBroker, Generic) with RiskGate & Simulator
- **Labels:** `enhancement`, `security`, `size/M`
- **Dependencies:** A1
- **Core deliverables:**
  - Routes `/webhooks/tradingview`, `/webhooks/chartink`, `/webhooks/amibroker`, `/webhooks/generic` with per-webhook HMAC/bearer tokens in OS keyring.
  - Persistent SQLite idempotency deduplication window (configurable, default 60s) to block double-fires on platform retries.
  - Per-webhook routing mode: `analyze` (Paper — default), `propose` (stages into `#700` human-approval queue with exact charge & breakeven preview), or `alert-only`.
  - Mandatory `RiskGate` pass on every webhook order + `stockwise webhook test <file.json>` offline dry-run simulator.
- **Verification:** Offline tests for each payload format, HMAC rejection, duplicate retry suppression, RiskGate block, and proposal-queue handoff.

#### Issue A6: Server-Side Smart Orders (GTT/OCO/TSL), Position-Delta, Order Slicer & Portfolio MTM RMS
- **Labels:** `enhancement`, `security`, `size/L`
- **Dependencies:** A1, A2
- **Core deliverables:**
  - Persistent server-side **GTT** (Good Till Triggered), **OCO** (bracket SL + Target), and **Trailing Stop-Loss (TSL)** engine surviving UI disconnects and restarts.
  - **Smart position-delta calculator** (`placesmartorder`: compares desired net position to live position and computes exact buy/sell/flip quantity).
  - **Freeze-qty / market-impact order slicer** (`splitorder`: splits large orders using instrument-master freeze quantities and configurable slice delay).
  - **Portfolio & Strategy MTM Risk Management System (RMS)**: intraday MTM stop-loss, MTM profit target + trailing profit lock, exchange-calendar-aware MIS auto square-off (before NSE closing auction), and instant **Panic Flatten** (`closeposition` + cancel all open orders + arm kill switch).
- **Verification:** Offline tick-replay tests covering GTT/OCO/TSL triggers across simulated restarts, freeze-qty slicing, MTM profit-lock trailing, and Panic Flatten atomicity.

#### Issue A7: Historify-Class Bulk Historical Data Manager, Scheduled Sync & Data Quality Audit
- **Labels:** `enhancement`, `performance`, `size/M`
- **Dependencies:** A2, A3
- **Core deliverables:**
  - `stockwise vault sync --watchlist <name> --intervals 1m,5m,15m,1d` bulk incremental downloader using connected broker feeds or free sources, streaming live progress over the gateway WS bus.
  - Exchange-calendar-aware background scheduler (waits for Indian closing auction at 15:40 IST before finalizing daily bars).
  - `stockwise vault audit`: detects missing trading-day gaps, unadjusted split/bonus jumps, zero-volume or outlier ticks, and CRC32 segment errors.
  - `stockwise vault export --format parquet|csv` for external quant research (Polars, Pandas, VectorBT).
- **Verification:** Offline mock broker history sync tests, incremental resume tests, audit anomaly detection tests, and CSV/Parquet export round-trip tests.

#### Issue A8: OpenAlgo-Compatible Python SDK Shim, OpenAPI 3.1 Schema, NDJSON Stream & Sandboxed Strategy Runner
- **Labels:** `enhancement`, `ux`, `size/M`
- **Dependencies:** A1, A2
- **Core deliverables:**
  - Auto-generated OpenAPI 3.1 spec served at `/openapi.json` + tested Python compatibility examples verifying `openalgo` client compatibility against `stockwise serve`.
  - `stockwise stream --symbols ... --ndjson` CLI for shell pipelines, cron jobs, and script consumers.
  - Optional hosted strategy runner managing both `wasmi` WASM plugins (`--features wasm-plugins`) and isolated external Python/script workers with market-hour scheduling, live log streaming over WS, explicit memory/restart supervision (avoiding OpenAlgo's thread-limit crashes), and strict `RiskGate` sandboxing.
- **Verification:** Offline Python/HTTP contract tests against local gateway, NDJSON streaming tests, and supervised worker crash-recovery tests.

---

### Phase 4 — Deep TUI Integration (`#733+`) & Interactive Web Command Center

#### Issue A9: TUI Gateway Command Desk — Analyzer HUD, Webhook Inspector, Scalping Pad, Approval Queue & Bar-Replay Trainer
- **Labels:** `enhancement`, `ux`, `rust`, `size/L`
- **Dependencies:** A1, A2, A5, A6; builds directly on `#733` (multi-pane workspace, palette, persistent layout).
- **Core deliverables:**
  - Connect `stockwise tui` to local embedded or running `stockwise-gateway` WS bus (zero duplicate broker connections).
  - **Gateway HUD in Top Bar:** `ANALYZE / PAPER` vs `HALTED` badge, active broker + **token expiry countdown**, gateway p50/p99 latency, and global MTM P&L.
  - **Webhook & API Traffic Inspector Pane:** Live filterable table of inbound requests (source, symbol, latency, RiskGate verdict, fill/reject) with 1-key replay into Paper.
  - **Keyboard Scalping & Order Ticket Pane** (Paper/Analyzer default): rapid hotkeys (`B` buy, `S` sell, `X` flatten, qty presets, `SL/TP/TSL` bracket toggle) showing **live exact Decimal charges + breakeven + RiskGate headroom** before submission.
  - **Integrated Approval Queue Pane (`#700`):** Review staged strategy/webhook proposals alongside StockWise's backtest verdict pill (`#739`) and approve/reject with confirmation.
  - **Interactive Bar-Replay Paper Trainer (beats OpenAlgo 2027 roadmap):** Step through any historical day in the `.swv` vault right inside the TUI Chart pane (`Space` play/pause, `.` next bar, `B`/`S` simulated paper trades with full charges & fill model) + instant end-of-session scorecard vs buy-and-hold!
  - **`Ctrl-K` Palette Actions:** Toggle Analyzer mode, Panic Flatten / Kill Switch, launch browser OAuth login, trigger Historify sync, open current symbol in Web UI.
- **Verification:** Offline `ratatui` TestBackend snapshot & key-sequence tests for every new pane, scalping pre-trade math, approval flow, and bar-replay stepping.

#### Issue A10: Interactive Local Web Command Center (`stockwise serve --ui`) — Live WS, Offline Canvas Charts + Replay, Gateway Console & Flow-to-TOML Builder
- **Labels:** `enhancement`, `ux`, `size/XL`
- **Dependencies:** A1, A2, A5, A6, A7; preserves `stockwise dashboard` (`2027-01-01-interactive-dashboard-design.md`) as strictly read-only.
- **Core deliverables:**
  - Distinct opt-in interactive local UI served by `stockwise serve --ui` with session-token auth, strict CSP, origin checks, and **zero external CDNs** (100% offline bundled HTML/CSS/Canvas JS).
  - **Live WebSocket Sync (including TUI ↔ Web sync):** Real-time ticks, L2 depth ladder bars, orderbook/tradebook, MTM P&L, webhook toasts, and optional "sync active symbol" with `stockwise tui`.
  - **Offline HTML5 Canvas Charting + Bar-Replay Trainer:** Candlestick/OHLC charts, Rust-computed indicators (SMA/EMA/RSI/MACD/VWAP/Supertrend), actual trade entry/exit markers, breakeven & SL/TP/TSL lines, backtest equity vs Nifty 50 / S&P 500 overlay, and interactive Bar-Replay paper practice.
  - **Gateway Control Room:** Mode toggle (with confirmation), broker session cards + 1-click OAuth login + expiry bars, API key manager, live Webhook Debugger + JSON payload tester, Historify vault sync monitor, and RiskGate/Concentration radar.
  - **Visual No-Code Strategy Builder ("StockWise Flow" → TOML):** Drag-and-drop / block rule editor that **compiles cleanly to and loads from StockWise `.toml` strategy files**, with **1-click Backtest + Walk-Forward / Monte Carlo / CPCV luck-check report** right in the browser and 1-click promote to `run --propose` or paper `run`.
- **Verification:** Offline HTTP/WS integration tests, CSP & auth/CSRF security tests, Flow↔TOML round-trip determinism tests, and `made_up` offline visual fixture server.

---

### Phase 5 — Options Suite & Beyond-OpenAlgo Production Readiness

#### Issue A11: Pure-Rust Options Analytics & Multi-Leg Sandbox Suite (Greeks, Payoff, Max Pain, OI/GEX, ATM/OTM `optionsorder`)
- **Labels:** `enhancement`, `exploring`, `size/XL`
- **Dependencies:** A1, A3, `#734` (read-only broker F&O quotes and option chains).
- **Core deliverables:**
  - Pure-Rust Black-Scholes & implied-volatility calculator in `stockwise-engine` (`Delta`, `Gamma`, `Theta`, `Vega`, `IV`, `Max Pain`, `PCR`, `GEX`, OI profile & change).
  - OpenAlgo-compatible `/api/v1/expiry`, `/api/v1/optionchain`, `/api/v1/optiongreeks`, and `/api/v1/optionsorder` (ATM / ITM1–50 / OTM1–50 dynamic strike resolver) running in Analyzer/Paper mode with exact Indian F&O STT, lot sizes, and freeze quantities.
  - Multi-leg strategy builder & payoff engine (Straddle, Strangle, Iron Condor, Ratio Spreads) integrated into both **TUI** (F&O tab of `#733`: chain table + ASCII payoff + leg staging) and **Web UI** (`serve --ui`: interactive payoff chart, OI bars, IV smile).
- **Verification:** Offline Greeks numerical precision tests against analytical reference cases, ATM/OTM strike resolution tests, F&O charge/lot math tests, and mock option-chain TUI/UI tests.

#### Issue A12: Shadow-Live Verification Mode, SEBI April 2026 Algo Compliance & Headless VPS + Remote TUI Mode
- **Labels:** `enhancement`, `security`, `exploring`, `size/L`
- **Dependencies:** A1, A2, A3, A6, A9; feeds directly into `#515` (real-money execution readiness).
- **Core deliverables:**
  - **Shadow-Live ("Dual-Run") Mode:** Runs strategies on live broker ticks in Paper/Analyzer mode while recording real-time L2 spread, depth slippage, and latency to emit a **Production Readiness Report** (expected vs realistic live fill divergence + backtest drift + luck score).
  - **SEBI April 2026 Algo Compliance Layer:** Configurable `algo_id` order tagging, static outbound IP verification (`stockwise venue ip-check`), per-second order-rate throttling below exchange limits, immutable append-only compliance audit log (signal → risk check → order payload → broker response), and closing-auction/holiday enforcement.
  - **Headless VPS + Remote TUI/Web Mode (OpenAlgo 2027 Roadmap):** `stockwise serve --headless` designed for static-IP cloud hosts (e.g. Mumbai VPS for SEBI static-IP compliance), paired with `stockwise tui --remote wss://...` (mutually authenticated TLS or SSH tunnel) so you keep full local keyboard TUI speed while execution runs 24/7 on the static-IP server.
- **Verification:** Offline Shadow-Live divergence tests, SEBI rate-cap & `algo_id` injection tests, immutable audit-chain verification, and loopback TLS remote-TUI connection tests.

---

## Linked GitHub Issues

| Phase | ID | GitHub Issue | Focus | Size |
|---|---|---|---|---|
| Epic | — | [#757](https://github.com/iamsaquib8/stockwise/issues/757) | Master tracking epic for Approach A | XL |
| Phase 1 | A1 | [#758](https://github.com/iamsaquib8/stockwise/issues/758) | Local HTTP server (`stockwise serve`) + OpenAlgo `/api/v1` + `/api/v2` + Analyzer routing | L |
| Phase 1 | A2 | [#759](https://github.com/iamsaquib8/stockwise/issues/759) | Unified WS multiplexer (`:8765`), smart stream-vs-poll budget & event bus | L |
| Phase 2 | A3 | [#760](https://github.com/iamsaquib8/stockwise/issues/760) | Direct broker quotes, L2 depth, historical bars & WS (Zerodha, Dhan+Sandbox, Upstox, Angel, Fyers, Alpaca) | L |
| Phase 2 | A4 | [#761](https://github.com/iamsaquib8/stockwise/issues/761) | Loopback OAuth daily login helper, expiry alerts & multi-account broker profiles | M |
| Phase 3 | A5 | [#762](https://github.com/iamsaquib8/stockwise/issues/762) | Authenticated inbound webhooks (TradingView, ChartInk, AmiBroker, generic) + RiskGate + simulator | M |
| Phase 3 | A6 | [#763](https://github.com/iamsaquib8/stockwise/issues/763) | Server-side GTT/OCO/TSL, smart position-delta, freeze-qty slicer & portfolio MTM RMS | L |
| Phase 3 | A7 | [#764](https://github.com/iamsaquib8/stockwise/issues/764) | Historify-class bulk multi-interval sync, scheduler, data quality audit & Parquet/CSV export | M |
| Phase 3 | A8 | [#765](https://github.com/iamsaquib8/stockwise/issues/765) | OpenAlgo Python SDK shim, OpenAPI 3.1, NDJSON stream & supervised strategy runner | M |
| Phase 4 | A9 | [#766](https://github.com/iamsaquib8/stockwise/issues/766) | TUI gateway command desk: HUD, Webhook Inspector, Scalping Pad, Approval Queue & Bar-Replay Trainer | L |
| Phase 4 | A10 | [#767](https://github.com/iamsaquib8/stockwise/issues/767) | Interactive local Web Command Center (`serve --ui`): live WS, Canvas Charts+Replay & Flow-to-TOML Builder | XL |
| Phase 5 | A11 | [#768](https://github.com/iamsaquib8/stockwise/issues/768) | Pure-Rust Options Analytics & Multi-Leg Sandbox Suite (Greeks, Payoff, Max Pain, OI/GEX, `optionsorder`) | XL |
| Phase 5 | A12 | [#769](https://github.com/iamsaquib8/stockwise/issues/769) | Shadow-Live dual-run verification, SEBI April 2026 algo compliance & Headless VPS + Remote TUI | L |
