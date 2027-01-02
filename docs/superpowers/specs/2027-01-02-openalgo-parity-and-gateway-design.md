# StockWise as a Rust-Native OpenAlgo Replacement (Approach A): Design

- **Date:** 2 January 2027
- **Status:** Draft for owner review (Approach A selected on 2 January 2027)
- **Related issues:** [#733](https://github.com/iamsaquib8/stockwise/issues/733) (multi-pane TUI & dashboard), [#734](https://github.com/iamsaquib8/stockwise/issues/734) (read-only F&O & option chains), [#735](https://github.com/iamsaquib8/stockwise/issues/735) (NSE/BSE L2 book), [#700](https://github.com/iamsaquib8/stockwise/issues/700) (`run --propose` approval queue), [#515](https://github.com/iamsaquib8/stockwise/issues/515) (live trading on one broker), [#269](https://github.com/iamsaquib8/stockwise/issues/269) (verify broker connectors), [#485](https://github.com/iamsaquib8/stockwise/issues/485) (MCP live data & practice orders)

## 1. Intent and Why

Today, StockWise treats OpenAlgo as an external self-hosted bridge (`[brokers.openalgo]`) for Indian broker quotes and read-only holdings. Meanwhile, StockWise already has a stronger core engine than OpenAlgo in several critical ways: exact `rust_decimal::Decimal` accounting, realistic brokerage/STT/stamp/GST and volume-impact fills, walk-forward/Monte Carlo/CPCV overfitting checks, US + Indian + UK + crypto multi-currency support, OS-keyring secret storage, a CRC32-checked `.swv` market-data vault, a fast `ratatui` terminal desk, and a 20-tool MCP server with strict safety boundaries.

Instead of asking users to install, maintain, and debug a separate Python/Flask/Eventlet/ZeroMQ/SQLite/DuckDB OpenAlgo stack alongside StockWise, this design turns **StockWise itself into a single-binary, Rust-native, safer and faster replacement for OpenAlgo** — covering OpenAlgo's full platform surface plus its 2027 roadmap, while surpassing it in latency, safety, UI/TUI integration, and research-to-execution parity.

## 2. Goals, Non-Goals, and Anti-Goals

### Goals
1. **Drop external OpenAlgo completely:** Connect directly to Indian and US brokers for live quotes, WebSocket streams, L2 depth, historical candles, holdings, positions, and order books.
2. **Drop-in `/api/v1` gateway compatibility:** Expose an OpenAlgo-compatible local REST API (`/api/v1/*`) and WebSocket proxy (`ws://127.0.0.1:8765`) from `stockwise serve` so existing TradingView webhooks, ChartInk alerts, AmiBroker scripts, and Python `openalgo` SDK scripts work with a one-line host change.
3. **Beat OpenAlgo where it hurts most:**
   - **Sub-millisecond Rust runtime** (`tokio` + `axum` + in-process broadcast bus) — zero Python GIL, Eventlet blocking, SQLite lock contention, or 4-second latency spikes.
   - **One unified engine for backtest, paper/analyzer, shadow-live, and live** — exact `Decimal` math, realistic charges, slippage, and live backtest-vs-paper drift checks.
   - **Mandatory `RiskGate` on every order surface** — webhooks, REST API, TUI scalping pad, Web UI, and strategies all pass through the same daily-loss, drawdown, position-cap, circuit-limit, and kill-switch checks.
   - **Multi-broker & multi-market concurrency** — run US (Alpaca/IBKR) + multiple Indian brokers (Zerodha/Dhan/Angel/Upstox/Fyers) + crypto concurrently in one binary, instead of one active broker per instance.
   - **OS-keyring security & zero-config localhost privacy** — no plaintext `.env` API keys, no Docker gateway IP lockouts.
   - **Deeply synchronized TUI + Web UI** — one live WebSocket state bus powers both `stockwise tui` (extending `#733`) and `stockwise serve --ui` (while preserving `stockwise dashboard` as strictly read-only).
   - **Flow-to-TOML visual strategy builder** — visual node/block builder that compiles cleanly to human-readable, diffable `.toml` strategy files with 1-click Walk-Forward / Monte Carlo / CPCV luck checks.
   - **SEBI April 2026 Indian algo readiness & Shadow-Live verification** — built-in `algo_id` tagging, static outbound IP verification, exchange-rate throttling, immutable compliance audit logs, and dual-run Shadow-Live validation before real money.

### Non-Goals
- Copying AGPL-3.0 code from OpenAlgo (StockWise is MIT and pure Rust; all compatibility is clean-room from public API specifications).
- Supporting 40+ unmaintained broker scrapers on day one; focus on verified, rock-solid tier-1 connectors (`zerodha`, `dhan` + Dhan Sandbox, `upstox`, `angel`, `fyers`, `alpaca`, `ibkr`) plus a clean adapter trait so community connectors can be added cleanly.
- Weakening StockWise's safety invariants: **AI/MCP never sends or confirms live real-money orders**, and **Analyzer/Paper mode is always the default**.
- Holding multi-tenant user credentials or offering a hosted SaaS; StockWise remains single-owner, self-hosted software.

### Anti-Goals (Failure even if code compiles)
- Duplicating price, P&L, fee, or risk math in browser JavaScript (all financial math stays in Rust `Decimal`).
- Breaking `stockwise dashboard`'s read-only privacy guarantees (`docs/superpowers/specs/2027-01-01-interactive-dashboard-design.md`).
- Breaking `STOCKWISE_DATA_DIR` single-folder containment (`tests/one_folder.rs`) or offline testability.
- Silently enabling real-money execution via any webhook, API flag, or UI toggle without explicit owner opt-in (`#515`) and terminal/hardware confirmation.

## 3. Hard Constraints (Inherited from `AGENTS.md`)

- **Rust 1.89+ (edition 2024)** across all workspace crates.
- **`rust_decimal::Decimal`** for all prices, quantities, cash, margins, fees, breakevens, and P&L (`f64` only for indicators, charts, Greeks, and statistical ratios).
- **One folder:** Every new SQLite DB, audit log, webhook config, symbol master cache, and UI preference goes through `stockwise_types::folders`.
- **Offline tests:** Every gateway endpoint, WebSocket stream, broker feed, OAuth loopback flow, webhook processor, and UI route must be tested 100% offline with local mock servers.
- **Secrets:** Stored only in `stockwise_venues::secrets` (OS keyring), never logged, never echoed in errors or JSON responses.
- **Safety boundary:** Paper/Analyzer mode is the default. Live real-money broker forwarding stays refused until `#515` + `#269` are satisfied and explicitly opted in by the owner. MCP remains strictly read/paper/propose-only.

## 4. Approaches Considered

| Approach | Summary | Trade-offs | Decision |
|---|---|---|---|
| **A. Gateway-First Phased Replacement (Chosen)** | Add `crates/stockwise-gateway` (`stockwise serve`), drop-in `/api/v1` + WS multiplexer, direct broker data/WS feeds, webhooks + smart RMS, deep TUI (`#733`) + opt-in Web Command Center (`serve --ui`), then Options Suite + Shadow-Live/SEBI/Headless VPS. | Phased delivery; doesn't ship 40 brokers or full options on day 1, but delivers a usable, faster, safer OpenAlgo replacement immediately and preserves StockWise's single-binary Rust architecture. | **Selected** |
| B. Full-Parity Web-First Rewrite | Re-architect around a bundled React/TS SPA or Tauri app targeting 15+ brokers, custom charting, Flow, and 20 options tools in one program. | Months of JS/TS frontend & broker drift; contradicts `2027-01-01-interactive-dashboard-design.md`; risks duplicating financial math in JS. | Rejected |
| C. Broker-Bridge Only (Minimal) | Only add direct quotes/holdings to existing Indian broker adapters; no HTTP/WS gateway, no webhooks, no web workbench. | Fastest, but external tools (TradingView, ChartInk, Python/OpenAlgo SDKs) still cannot use StockWise as an OpenAlgo replacement. | Rejected |

## 5. System Architecture

```text
                       External Clients & Triggers
  TradingView / ChartInk / AmiBroker   Python / OpenAlgo SDK   MCP AI Clients (Read/Propose)
                 │                             │                          │
                 ▼                             ▼                          ▼
  ┌───────────────────────────────────────────────────────────────────────────────────┐
  │                       crates/stockwise-gateway (`stockwise serve`)                │
  │  • REST: /api/v1/* (OpenAlgo drop-in) + /api/v2/* (Charges, Drift, Proposals)    │
  │  • Webhooks: /webhooks/{tradingview,chartink,generic} (HMAC + Idempotency)       │
  │  • WebSocket Multiplexer (:8765) + Smart Stream-vs-Poll Budgeter                 │
  │  • Auth: OS-keyring scoped API keys, IP allowlist, rate limiter, latency audit   │
  └───────────┬──────────────────────────┬───────────────────────────┬────────────────┘
              │                          │                           │
              ▼                          ▼                           ▼
  ┌───────────────────────┐  ┌────────────────────────┐  ┌───────────────────────────┐
  │  TUI Desk (#733+)     │  │ Web Surfaces           │  │ stockwise-engine + vault  │
  │  `stockwise tui`      │  │ • `dashboard` (RO)     │  │ • RiskGate + KillSwitch   │
  │  • Embedded or Remote │  │ • `serve --ui` (Live)  │  │ • Analyzer/Paper Ledger   │
  │  • Scalping Pad       │  │ • Canvas Charts+Replay │  │ • GTT/OCO/TSL + MTM RMS   │
  │  • Webhook Inspector  │  │ • Flow → TOML Builder  │  │ • Backtest + CPCV + Drift │
  │  • Bar-Replay Trainer │  │ • Approval Queue       │  │ • .swv Vault (Historify)  │
  └───────────────────────┘  └────────────────────────┘  └─────────────┬─────────────┘
                                                                       │
                                                                       ▼
                                              ┌──────────────────────────────────────┐
                                              │       crates/stockwise-venues        │
                                              │ • Direct REST+WS: Zerodha, Dhan(+SB),│
                                              │   Upstox, Angel, Fyers, Alpaca, IBKR │
                                              │ • Multi-broker failover + OAuth login│
                                              │ • Shared SQLite Instrument Master    │
                                              └──────────────────────────────────────┘
```

### Key Architectural Decisions

1. **New crate `crates/stockwise-gateway` (behind `server` feature):**
   - Reuses workspace `axum` 0.8 + `tokio` + `tokio-tungstenite` + `rusqlite` — minimal new dependencies.
   - Can run standalone (`stockwise serve`), headless on a static-IP VPS (`stockwise serve --headless`), or embedded in-process when `stockwise tui` or `stockwise serve --ui` starts so users never have to orchestrate multiple daemons.
2. **Explicit `GatewayMode` State Machine (Safety Boundary):**
   - Modes: `Analyze` (local Paper ledger — **default**), `Propose` (stages into approval queue `#700`), `ShadowLive` (Paper fills + live L2 spread/slippage telemetry, Phase 5), `Sandbox` (verified practice broker: Alpaca Paper / Dhan Sandbox).
   - **Hard rule:** Real-money `Live` mode is **never** reachable via `/api/v1/analyzer/toggle` or any HTTP, Web UI, or MCP request. Even after `#515` lands, real-money `Live` requires explicit terminal startup flags + interactive confirmation; remote/UI mode toggles may only switch among non-live modes or safely down-shift `Live → Analyze`.
3. **Single-Writer Process Coordination (`gateway.lock`):**
   - When `stockwise serve` runs, it writes a private runtime discovery file (`gateway.lock` with PID, ports, and loopback session handle under `stockwise_types::folders`).
   - `stockwise tui` and `stockwise serve --ui` connect over the gateway WS/HTTP bus; mutating CLI commands auto-proxy through the running gateway (or refuse unsafe concurrent direct writes to `paper.db`) so `RiskGate`, MTM RMS, and WS subscribers never desynchronize.
4. **OpenAlgo `/api/v1` DTO Boundary vs. Native `/api/v2` Precision:**
   - All internal math stays exact `rust_decimal::Decimal`.
   - `/api/v1/*` uses explicit OpenAlgo-compatible DTOs converting `Decimal` to JSON numbers at the serialization edge so unmodified `openalgo` Python SDK scripts work out of the box; native `/api/v2/*` serializes exact `Decimal` strings.
   - Multi-broker profile routing for unmodified `/api/v1` clients is resolved via **per-API-key default profile binding** (`stockwise serve key create --profile <name>`), falling back to `[gateway] default_broker_profile` in `stockwise.toml` (with optional `X-StockWise-Profile` header on `/api/v2`).
   - In `Analyze` mode, `/api/v1/funds`, `positionbook`, `orderbook`, and `tradebook` return the local `PaperAccount`, while `/api/v2/broker/*` exposes read-only real broker state so paper and real accounts are never conflated.
5. **Strict Separation Between Read-Only `dashboard` and Interactive `serve --ui`:**
   - `stockwise dashboard` keeps its exact GET-only, zero-mutation privacy contract (`2027-01-01-interactive-dashboard-design.md`).
   - `stockwise serve --ui` serves the interactive local Command Center (live WS streaming, offline HTML5 canvas charts, Bar-Replay trainer, Webhook debugger, Approval Queue, Analyzer toggle, Flow-to-TOML builder), protected by a per-session secret token + CSRF origin checks + strict CSP (zero external CDNs).
6. **Live TUI ↔ Web UI Sync over One Event Bus:**
   - Both `stockwise tui` and `stockwise serve --ui` subscribe to the gateway WebSocket event bus.
   - Shared live state: quotes, L2 depth, paper/broker orders, fills, MTM P&L, kill switch, webhook traffic, pending proposals (`#700`), Historify sync progress, and optional "follow active symbol" workspace sync.
7. **Single Shared Instrument Master & Broker Scope:**
   - Replaces per-broker ad-hoc 40MB downloads with one daily-refreshed SQLite instrument master under `stockwise_types::folders`, acting as the translation boundary between OpenAlgo strings (`NSE:SBIN`, `NSE_INDEX:NIFTY 50`, `NFO:...`), broker tokens, and canonical `stockwise_types::InstrumentId` (preserving equity `InstrumentId` stability until `#734`/A11 extends derivative contract types).
   - Phase 2 (A3) covers the 6 REST+WS brokers (`zerodha`, `dhan` + Dhan Sandbox, `upstox`, `angel`, `fyers`, `alpaca`). `ibkr` (TWS binary socket framing) stays a separate follow-up connector; legacy `[brokers.openalgo]` remains as a deprecated fallback during migration so existing configs do not break.
8. **Flow-to-TOML & Supervised Worker Security Boundaries:**
   - Visual "StockWise Flow" (A10) targets the existing `rules` TOML schema first for 100% lossless round-trip without breaking `#[serde(deny_unknown_fields)]` or `run_once.rs` basket hashes.
   - Supervised Python/script workers (A8) run as isolated external clients connecting to the local gateway, receiving an ephemeral per-run scoped API token via an **inherited stdin JSON bootstrap handshake** (never CLI args or `.env` files, auto-revoked on exit).
9. **Headless VPS Secrets, Remote OAuth & SEBI Compliance (Phase 5):**
   - `serve --headless` binds `127.0.0.1` behind an SSH tunnel or user-managed TLS reverse proxy (Caddy/Nginx); on headless Linux without a Secret Service daemon, an opt-in passphrase-encrypted local secret vault under `stockwise_types::folders` replaces OS keyring, and `stockwise venue login <broker> --remote-push` completes OAuth on the user's laptop and pushes the short-lived token over the authenticated tunnel.
   - SEBI April 2026 compliance runs as a pre-flight simulator + audit tagger in `Analyze`/`Sandbox` mode, and hard-enforces rate pacing + immutable audit logs (with per-broker `algo_id` capability tagging) in Indian `Live` mode (`#515`).
10. **Prerequisite Issue Decoupling:**
    - Phase 1–2 (A1–A4) have **zero dependency** on unmerged PRs/issues (`#733`, `#734`, `#735`, `#700`, `#739`). A5 defines a small `ProposalStore` trait seam so it integrates seamlessly with `#700`; A9 builds directly on `#733`; A11 builds directly on `#734`.

## 6. Phased Delivery Order (Epic #757 + 12 Issues)

- **Master Epic:** [#757](https://github.com/iamsaquib8/stockwise/issues/757)

1. **Phase 1 — Core Local Gateway & Live Bus**
   - [#758](https://github.com/iamsaquib8/stockwise/issues/758): `gateway: local HTTP server (stockwise serve) with OpenAlgo /api/v1 compatibility & Analyzer routing`
   - [#759](https://github.com/iamsaquib8/stockwise/issues/759): `gateway: unified WebSocket multiplexer (ws://127.0.0.1:8765) with smart stream-vs-poll budget & event bus`
2. **Phase 2 — Direct Broker Independence (Drop External OpenAlgo)**
   - [#760](https://github.com/iamsaquib8/stockwise/issues/760): `venues: direct broker quotes, L2 depth, historical bars & WebSocket feeds (Zerodha, Dhan+Sandbox, Upstox, Angel, Fyers, Alpaca)`
   - [#761](https://github.com/iamsaquib8/stockwise/issues/761): `venues: loopback OAuth daily session login helper, expiry alerts & multi-account broker profiles`
3. **Phase 3 — Webhooks, Smart Execution, Historify Vault & SDKs**
   - [#762](https://github.com/iamsaquib8/stockwise/issues/762): `gateway,engine: authenticated inbound webhooks (TradingView, ChartInk, AmiBroker, generic) with RiskGate & simulator`
   - [#763](https://github.com/iamsaquib8/stockwise/issues/763): `engine: server-side smart orders — GTT/OCO/TSL triggers, position-delta, freeze-qty slicer & portfolio MTM RMS`
   - [#764](https://github.com/iamsaquib8/stockwise/issues/764): `vault: Historify-class bulk historical data manager, scheduled multi-interval sync & data quality audit`
   - [#765](https://github.com/iamsaquib8/stockwise/issues/765): `sdk,cli: OpenAlgo-compatible Python SDK shim, OpenAPI 3.1 schema, NDJSON stream & sandboxed strategy runner`
4. **Phase 4 — Deep TUI Integration (`#733+`) & Interactive Web Command Center**
   - [#766](https://github.com/iamsaquib8/stockwise/issues/766): `tui: gateway-connected live command desk — Analyzer HUD, Webhook Inspector, Scalping Pad, Approval Queue & Bar-Replay Trainer`
   - [#767](https://github.com/iamsaquib8/stockwise/issues/767): `dashboard,ui: local Web Command Center (serve --ui) — live WS, offline Canvas Charts+Replay, Gateway Console & Flow-to-TOML Builder`
5. **Phase 5 — Options Suite & Beyond-OpenAlgo Production Readiness**
   - [#768](https://github.com/iamsaquib8/stockwise/issues/768): `options,tui,ui: pure-Rust Options Analytics & Multi-Leg Sandbox Suite (Greeks, Payoff, Max Pain, OI/GEX, ATM/OTM optionsorder)`
   - [#769](https://github.com/iamsaquib8/stockwise/issues/769): `engine,security: Shadow-Live dual-run verification, SEBI April 2026 algo compliance & Headless VPS + Remote TUI mode`

## 7. Open Decisions Left to Implementers (Per-Phase)

- Exact SQLite table schema for gateway audit logs, webhook deduplication cache, and shared instrument master (must stay under `stockwise_types::folders` with schema version migration).
- Exact HTML5 canvas rendering module structure for `serve --ui` (must bundle inline with zero external CDN requests and delegate all indicator/fee/P&L calculations to Rust).
- Broker-specific WebSocket binary packet parsers (e.g. Kite binary ticks, Dhan binary packets) — implemented inside each broker module in `crates/stockwise-venues/src/brokers/` behind unit tests with captured hex fixtures.

## 8. Verification Strategy

- Every phase must pass:
  - `cargo +stable fmt --all -- --check`
  - `cargo +stable clippy --workspace --all-targets --all-features --locked -- -D warnings`
  - `cargo +stable test --workspace --all-features --locked`
  - `python3 scripts/changelog.py check`
  - Existing invariants: `tests/one_folder.rs`, `tests/docs_commands.rs`, MCP safety tests (no live confirm tool).
- Gateway benchmark check: local `/api/v1/placeorder` (Analyzer mode) p99 < 5 ms in release build on localhost (vs OpenAlgo multi-second spikes).
