# StockWise Phase 1: 7-Crate Workspace, Great Pruning & Core Event Bus Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Transform `iamsaquib8/stockwise` from a 115-module personal-finance/tax monolith into a clean, compiling, tested 7-crate pure-Rust 1.97 algorithmic trading Cargo workspace (`stockwise-types`, `stockwise-bus`, `stockwise-vault`, `stockwise-venues`, `stockwise-engine`, `stockwise-tui`, `stockwise-mcp`) with exact `Decimal` financial primitives, deterministic replay/live event bus, salvaged quant/keyring/MCP foundations, and the streamlined 9-command CLI.

**Architecture:** Extract seven focused workspace crates under `crates/` while pruning ~70 personal-finance, tax, RSU, bond, mutual-fund, IPO, and game modules plus `pyproject.toml`, `redis`, and `lettre`. Establish exact `rust_decimal::Decimal` + integer minor-unit domain types (`stockwise-types`), a deterministic nanosecond sequenced event bus supporting both k-way merged historical replay and live Tokio channels (`stockwise-bus`), trait contracts and salvaged quant/keyring/MCP primitives across `stockwise-venues`, `stockwise-engine`, `stockwise-tui`, and `stockwise-mcp`, and a `<300`-line `stockwise` binary crate parsing `stockwise.toml`. (Subsequent subsystem plans cover Phase 2 `.swv` vault + keyless live streams, Phase 3 streaming engine + paper backplane, Phase 4 authenticated broker drivers + live backplane, and Phase 5 live TUI + 15-tool MCP + 6-repo harness sync.)

**Tech Stack:** Pure Rust 1.97 (`edition = "2024"`), `tokio` 1, `rust_decimal` 1.36, `thiserror` 2, `anyhow` 1, `serde` / `serde_json` / `toml`, `chrono` 0.4, `clap` 4, `rusqlite` 0.43 (`bundled`), `keyring` 4, `ratatui` 0.30, `rmcp` 3.7, `wasmi` 2.

**Spec:** `docs/superpowers/specs/2026-12-17-stockwise-algo-engine-design.md`

## Global Constraints

- **Pure Rust 1.97 (`edition = "2024"`):** Zero Python, Go, or C# scripts or FFI wrappers; `pyproject.toml`, `redis`, and `lettre` are removed completely.
- **Clean-Room Homegrown Rust:** Zero copied code, struct/trait names, wire formats, or UI layouts from `StockSharp` or `ticker`.
- **Exact Financial Arithmetic:** All prices, quantities, notional values, cash balances, lot cost bases, fills, and fees use `rust_decimal::Decimal` or fixed-scale `i64` minor units with integer remainder distribution; `f64` is used strictly for statistical ratios (Sharpe, PSR, DSR, PBO, volatility) with `.clamp()` and `Option<f64>` warmup handling.
- **Unclaimed `crates.io` Crate Prefix:** Internal workspace crates are named `stockwise-types`, `stockwise-bus`, `stockwise-vault`, `stockwise-venues`, `stockwise-engine`, `stockwise-tui`, and `stockwise-mcp`.
- **Mandatory Live Safety & Non-Advisory Policy:** Default execution mode is always `"paper"`; implicit live mode in config is forbidden; AI/MCP tools never invent discretionary buy/sell advice or price targets.
- **Verification Gate:** Every task must leave its crate green, and the completed branch must pass `cargo +stable fmt --all -- --check`, `cargo +stable clippy --all-targets --all-features -- -D warnings`, and `cargo +stable test --workspace`.

## Review Focus

1. **Fee / Commission Remainder Drift Across Partial Fills:** Apportioning a flat order fee (e.g. `$1.00`) across 3 partial fills must distribute integer minor-unit remainders deterministically so the allocated pieces sum to the exact total down to the cent/paise (`Task 2`: `apportion_minor_conserves_exact_total_across_partial_fills`).
2. **Long-to-Short Position Flip Through Zero:** Applying a sell fill larger than an open long position (`+10` shares followed by `-25` sell) must close the `+10` long realizing exact P&L and open a `-15` short lot at the fill price without unsigned underflow or blended cost corruption (`Task 3`: `position_nets_long_to_short_flip_through_zero_without_drift`).
3. **Equal-Timestamp Event Tie-Breaking on Historical Replay:** Simultaneous events sharing the same `ts_ns` across venues or channels must dequeue deterministically by `(ts_ns, EventPriority, MonotonicSeq)` (`Execution` before `Market`) rather than arbitrary heap order (`Task 4`: `replay_queue_breaks_equal_timestamp_ties_deterministically`).
4. **Malformed Instrument Strings & Crossed/Negative Quotes:** Empty segments (`"BINANCE:"`, `":BTC"`), zero contract multipliers, negative tick prices, or crossed L1 quotes (`ask < bid`) must return typed `TypesError` errors while bare tickers (`"AAPL"`) normalize to `AUTO:AAPL` (`Task 2`: `instrument_id_parses_shorthand_and_rejects_empty_segments`; `Task 3`: `tick_and_orderbook_reject_negative_or_crossed_prices`).
5. **Silent `default_mode = "live"` in User Config:** Loading a `stockwise.toml` that sets `default_mode = "live"` must fail closed with `ConfigError::ImplicitLiveForbidden` so live capital routing can only ever be armed explicitly via CLI `--live` (`Task 6`: `config_rejects_implicit_live_default_mode`).

---

### File Structure Map

- **Modify / Replace Root:**
  - `Cargo.toml` — workspace definition (`members = ["crates/*"]`), shared `[workspace.dependencies]`, and slim root `stockwise` binary dependencies (drop `redis`, `lettre`, legacy bloat).
  - `src/main.rs`, `src/cli/mod.rs`, `src/cli/config.rs` — `<300`-line 9-command `clap` CLI + `stockwise.toml` loader (`WorkspaceConfig`).
  - **Delete:** `pyproject.toml`, `tests/cli_snapshots.rs`, `tests/cmd/`, `fuzz/` legacy tax/CAS fuzzers, and all ~70 legacy non-trading `src/*.rs` and `src/commands/*.rs` modules (after extracting salvaged logic in Task 5, or staged cleanly via git history in Task 1).
- **Create Workspace Crates:**
  - `crates/stockwise-types/` (`src/lib.rs`, `src/error.rs`, `src/money.rs`, `src/instrument.rs`, `src/market.rs`, `src/order.rs`, `src/position.rs`, `src/risk.rs`)
  - `crates/stockwise-bus/` (`src/lib.rs`, `src/clock.rs`, `src/envelope.rs`, `src/replay.rs`, `src/live.rs`)
  - `crates/stockwise-vault/` (`src/lib.rs`) — Phase 1 trait & segment header contract (`VaultCatalog`, `SwvHeader` `SWV1` magic) ready for Phase 2 storage implementation.
  - `crates/stockwise-venues/` (`src/lib.rs`, `src/secrets.rs`, `src/traits.rs`) — salvaged OS `keyring` secret store + `MarketFeed` and `ExecutionVenue` traits.
  - `crates/stockwise-engine/` (`src/lib.rs`, `src/costs.rs`, `src/stats.rs`, `src/strategy.rs`) — `Decimal` `CostModel`, salvaged PSR/DSR/CPCV statistical kernels, and unified `Strategy` trait.
  - `crates/stockwise-tui/` (`src/lib.rs`) — terminal `RestoreGuard`, `parse_size`, and `TuiLaunchOpts`.
  - `crates/stockwise-mcp/` (`src/lib.rs`, `src/connect.rs`) — 14-client `stockwise connect` installer retargeted to algorithmic trading.

---

### Task 1: Prune Legacy Monolith & Scaffold 7-Crate Cargo Workspace

**Files:**
- Delete: `pyproject.toml`, legacy `src/` modules & `src/commands/` (retain `DISCLAIMER.md`, `LICENSE`, `docs/`), legacy `tests/cmd/` snapshots
- Modify: `Cargo.toml`
- Create:
  - `crates/stockwise-types/Cargo.toml`, `crates/stockwise-types/src/lib.rs`
  - `crates/stockwise-bus/Cargo.toml`, `crates/stockwise-bus/src/lib.rs`
  - `crates/stockwise-vault/Cargo.toml`, `crates/stockwise-vault/src/lib.rs`
  - `crates/stockwise-venues/Cargo.toml`, `crates/stockwise-venues/src/lib.rs`
  - `crates/stockwise-engine/Cargo.toml`, `crates/stockwise-engine/src/lib.rs`
  - `crates/stockwise-tui/Cargo.toml`, `crates/stockwise-tui/src/lib.rs`
  - `crates/stockwise-mcp/Cargo.toml`, `crates/stockwise-mcp/src/lib.rs`
  - `src/main.rs` (minimal compiling stub)

**Interfaces:**
- Produces: Compiling 8-member Cargo workspace (`stockwise` + 7 `crates/stockwise-*` library crates) sharing `[workspace.package]` (`version = "0.9.0"`, `edition = "2024"`, `rust-version = "1.97"`, `license = "MIT"`) and `[workspace.dependencies]` (`rust_decimal = { version = "1.36", features = ["serde-with-str"] }`, `thiserror = "2"`, `anyhow = "1"`, `tokio`, `serde`, `serde_json`, `toml`, `chrono`, `clap`, `rusqlite`, `keyring`, `async-trait`, `ratatui`, `rmcp`, `wasmi`, `rayon = "1.10"`).

- [ ] **Step 1: Snapshot salvaged source files before pruning**

Keep git history intact (`git rm`) when removing `pyproject.toml`, `tests/`, `fuzz/`, and legacy `src/` files so Task 5 can reference `HEAD~1:src/brokers/secrets.rs`, `HEAD~1:src/backtest/stats.rs`, `HEAD~1:src/backtest/cpcv.rs`, `HEAD~1:src/backtest/costs.rs`, `HEAD~1:src/clock.rs`, `HEAD~1:src/tui/mod.rs`, and `HEAD~1:src/connect.rs` cleanly via `git show`.

- [ ] **Step 2: Configure root `Cargo.toml` workspace and 7 `crates/stockwise-*/Cargo.toml` manifests**

Update root `Cargo.toml` with `[workspace] members = ["crates/*"]`, remove `redis` and `lettre`, update `keywords = ["trading", "algotrading", "quant", "tui", "mcp"]`, and wire path dependencies (`stockwise-types` -> `stockwise-bus` -> `{stockwise-vault, stockwise-venues, stockwise-engine}` -> `{stockwise-tui, stockwise-mcp}` -> root `stockwise`). Add a workspace smoke test in `crates/stockwise-types/src/lib.rs`:

```rust
#[cfg(test)]
mod tests {
    #[test]
    fn workspace_compiles() {
        assert_eq!(env!("CARGO_PKG_NAME"), "stockwise-types");
    }
}
```

- [ ] **Step 3: Verify clean workspace build and test execution**

Run: `cargo +stable test --workspace && cargo +stable clippy --workspace --all-targets --all-features -- -D warnings`
Expected: PASS with 0 warnings and 8 workspace crates compiled.

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "refactor(workspace): prune legacy personal-finance/tax monolith and scaffold 7-crate Rust workspace"
```

---

### Task 2: Exact Financial Primitives & Instrument Specifications (`stockwise-types` Part 1)

**Files:**
- Create:
  - `crates/stockwise-types/src/error.rs`
  - `crates/stockwise-types/src/money.rs`
  - `crates/stockwise-types/src/instrument.rs`
- Modify: `crates/stockwise-types/src/lib.rs`

**Interfaces:**
- Produces:
  - `pub enum TypesError` (`InvalidInstrumentId(String)`, `NonPositivePrice(Decimal)`, `CrossedBook { bid: Decimal, ask: Decimal }`, `InvalidMultiplier(Decimal)`, `CurrencyMismatch { expected: Currency, actual: Currency }`, `InvalidAllocationWeights`)
  - `pub struct Currency([u8; 8], u8)` (`Currency::USD`, `Currency::INR`, `Currency::USDT`, `Currency::EUR`, `Currency::GBP`; `pub fn code(&self) -> &str`, `pub fn minor_scale(&self) -> u32` — e.g. 2 for USD/INR, 8 for BTC/crypto quote scales)
  - `pub struct Money { pub amount: Decimal, pub currency: Currency }` (`Money::new(amount: Decimal, currency: Currency) -> Self`, `checked_add`, `checked_sub`, `to_minor_i64(&self) -> i64`, `from_minor_i64(minor: i64, currency: Currency) -> Self`, `pub fn apportion_minor(total_minor: i64, weights: &[u64]) -> Result<Vec<i64>, TypesError>`)
  - `pub struct Price(Decimal)` (`Price::try_new(Decimal) -> Result<Self, TypesError>` requiring `> 0`, `Price::from_mantissa(i64, u32) -> Result<Self, TypesError>`, `as_decimal(&self) -> Decimal`)
  - `pub struct Qty(Decimal)` (`Qty::new(Decimal) -> Self`, `is_zero`, `is_long`, `is_short`, `abs`)
  - `pub enum Side { Buy, Sell }` (`pub fn sign(self) -> Decimal`)
  - `pub struct InstrumentId { venue: String, symbol: String }` (`FromStr` normalizing `"binance:btcusdt"` -> `venue = "BINANCE", symbol = "BTCUSDT"` and shorthand `"AAPL"` -> `venue = "AUTO", symbol = "AAPL"`, rejecting empty venue or symbol)
  - `pub enum OptionRight { Call, Put }`
  - `pub enum AssetClass { SpotEquity, SpotCrypto, LinearPerp, Future { expiry: NaiveDate }, OptionContract { expiry: NaiveDate, strike: Price, right: OptionRight } }`
  - `pub struct InstrumentSpec { pub id: InstrumentId, pub asset_class: AssetClass, pub quote_currency: Currency, pub tick_size: Price, pub lot_size: Qty, pub multiplier: Decimal }` (`InstrumentSpec::validate(&self) -> Result<(), TypesError>`)

- [ ] **Step 1: Write the failing unit tests in `crates/stockwise-types/src/money.rs` and `instrument.rs`**

```rust
#[test]
fn apportion_minor_conserves_exact_total_across_partial_fills() {
    let parts = Money::apportion_minor(100, &[1, 1, 1]).unwrap();
    assert_eq!(parts, vec![34, 33, 33]);
    assert_eq!(parts.iter().sum::<i64>(), 100);

    let neg = Money::apportion_minor(-100, &[1, 1, 1]).unwrap();
    assert_eq!(neg.iter().sum::<i64>(), -100);
}

#[test]
fn instrument_id_parses_shorthand_and_rejects_empty_segments() {
    let auto: InstrumentId = "aapl".parse().unwrap();
    assert_eq!(auto.venue(), "AUTO");
    assert_eq!(auto.symbol(), "AAPL");
    assert_eq!(auto.to_string(), "AUTO:AAPL");

    let explicit: InstrumentId = "binance:btcusdt".parse().unwrap();
    assert_eq!(explicit.venue(), "BINANCE");
    assert_eq!(explicit.symbol(), "BTCUSDT");

    assert!("BINANCE:".parse::<InstrumentId>().is_err());
    assert!(":BTCUSDT".parse::<InstrumentId>().is_err());
    assert!("   ".parse::<InstrumentId>().is_err());
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo +stable test -p stockwise-types`
Expected: FAIL (modules and types undefined).

- [ ] **Step 3: Implement `error.rs`, `money.rs`, and `instrument.rs` and export from `lib.rs`**

Use largest-remainder integer distribution (`|total_minor| * w_i / sum_w`, distributing remainder 1 minor unit at a time by descending `(remainder, -index)` tie-break, then re-applying sign) in `Money::apportion_minor`. Enforce `multiplier > Decimal::ZERO` and `lot_size.as_decimal() > Decimal::ZERO` in `InstrumentSpec::validate`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo +stable test -p stockwise-types && cargo +stable clippy -p stockwise-types --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/stockwise-types
git commit -m "feat(types): add exact Decimal Money, remainder-conserving apportionment, and InstrumentSpec"
```

---

### Task 3: Market Events, Orders, Signed Multi-Lot Netting & Risk Limits (`stockwise-types` Part 2)

**Files:**
- Create:
  - `crates/stockwise-types/src/market.rs`
  - `crates/stockwise-types/src/order.rs`
  - `crates/stockwise-types/src/position.rs`
  - `crates/stockwise-types/src/risk.rs`
- Modify: `crates/stockwise-types/src/lib.rs`

**Interfaces:**
- Consumes: `TypesError`, `Currency`, `Money`, `Price`, `Qty`, `Side`, `InstrumentId` from Task 2.
- Produces:
  - `pub enum SessionState { PreMarket, Regular, PostMarket, Closed }`
  - `pub struct Tick { pub instrument: InstrumentId, pub ts_ns: i64, pub last: Price, pub size: Qty, pub bid: Option<Price>, pub ask: Option<Price>, pub session: SessionState }` (`Tick::validate_l1(&self) -> Result<(), TypesError>`)
  - `pub struct Bar { pub instrument: InstrumentId, pub open_ts_ns: i64, pub close_ts_ns: i64, pub open: Price, pub high: Price, pub low: Price, pub close: Price, pub volume: Decimal }`
  - `pub struct BookLevel { pub price: Price, pub qty: Qty }`
  - `pub struct OrderBookL2 { pub instrument: InstrumentId, pub ts_ns: i64, pub bids: Vec<BookLevel>, pub asks: Vec<BookLevel> }` (`validate_not_crossed(&self) -> Result<(), TypesError>`, `spread(&self) -> Option<Decimal>`, `mid(&self) -> Option<Decimal>`)
  - `pub enum MarketEvent { Tick(Tick), Bar(Bar), BookSnapshot(OrderBookL2) }`
  - `pub enum OrderType { Market, Limit { price: Price }, Stop { trigger: Price }, StopLimit { trigger: Price, limit: Price } }`
  - `pub enum TimeInForce { Day, Gtc, Ioc, Fok }`
  - `pub enum OrderIntent { Submit { client_order_id: String, instrument: InstrumentId, side: Side, qty: Qty, order_type: OrderType, tif: TimeInForce }, Cancel { client_order_id: String, instrument: InstrumentId }, Amend { client_order_id: String, instrument: InstrumentId, new_qty: Option<Qty>, new_limit: Option<Price> } }`
  - `pub struct Fill { pub client_order_id: String, pub venue_order_id: String, pub instrument: InstrumentId, pub side: Side, pub fill_price: Price, pub fill_qty: Qty, pub fee: Money, pub ts_ns: i64 }`
  - `pub enum ExecutionEvent { Accepted { client_order_id: String, venue_order_id: String }, Filled(Fill), Cancelled { client_order_id: String }, Rejected { client_order_id: String, reason: String } }`
  - `pub struct Lot { pub qty: Qty, pub unit_cost: Price, pub fee: Decimal, pub opened_ts_ns: i64 }`
  - `pub struct Position { pub instrument: InstrumentId, pub currency: Currency, pub multiplier: Decimal, pub lots: Vec<Lot>, pub realized_pnl: Decimal }` (`Position::new(instrument: InstrumentId, currency: Currency, multiplier: Decimal) -> Self`, `apply_fill(&mut self, fill: &Fill) -> Result<Decimal, TypesError>`, `net_qty(&self) -> Decimal`, `avg_unit_cost(&self) -> Option<Decimal>`, `market_value(&self, mark: Price) -> Decimal`, `unrealized_pnl(&self, mark: Price) -> Decimal`)
  - `pub struct RiskLimits { pub max_order_notional: Decimal, pub max_position_weight_pct: Decimal, pub max_daily_loss: Decimal, pub kill_switch_armed: bool }`

- [ ] **Step 1: Write failing tests for crossed books and long-to-short flip-through-zero netting**

```rust
#[test]
fn tick_and_orderbook_reject_negative_or_crossed_prices() {
    assert!(Price::try_new(dec!(-1.0)).is_err());
    let book = OrderBookL2 {
        instrument: "BINANCE:BTCUSDT".parse().unwrap(),
        ts_ns: 1_000,
        bids: vec![BookLevel { price: Price::try_new(dec!(105)).unwrap(), qty: Qty::new(dec!(1)) }],
        asks: vec![BookLevel { price: Price::try_new(dec!(104)).unwrap(), qty: Qty::new(dec!(1)) }],
    };
    assert!(matches!(book.validate_not_crossed(), Err(TypesError::CrossedBook { .. })));
}

#[test]
fn position_nets_long_to_short_flip_through_zero_without_drift() {
    let id: InstrumentId = "ALPACA:NVDA".parse().unwrap();
    let mut pos = Position::new(id.clone(), Currency::USD, dec!(1));

    // Buy +10 @ $100 with $1.00 fee
    pos.apply_fill(&Fill {
        client_order_id: "o1".into(),
        venue_order_id: "v1".into(),
        instrument: id.clone(),
        side: Side::Buy,
        fill_price: Price::try_new(dec!(100)).unwrap(),
        fill_qty: Qty::new(dec!(10)),
        fee: Money::new(dec!(1.00), Currency::USD),
        ts_ns: 1,
    }).unwrap();
    assert_eq!(pos.net_qty(), dec!(10));

    // Sell 25 @ $110 with $2.50 fee -> closes +10 (gross +$100 - $1.00 open fee - $1.00 pro-rata close fee = +$98.00), opens -15 short @ $110 with $1.50 remaining fee
    let realized = pos.apply_fill(&Fill {
        client_order_id: "o2".into(),
        venue_order_id: "v2".into(),
        instrument: id,
        side: Side::Sell,
        fill_price: Price::try_new(dec!(110)).unwrap(),
        fill_qty: Qty::new(dec!(25)),
        fee: Money::new(dec!(2.50), Currency::USD),
        ts_ns: 2,
    }).unwrap();

    assert_eq!(realized, dec!(98.00));
    assert_eq!(pos.net_qty(), dec!(-15));
    assert_eq!(pos.avg_unit_cost(), Some(dec!(110)));
    // Mark drops to $105 -> short +15 * ($110 - $105) - $1.50 open short fee = +$73.50 unrealized
    assert_eq!(pos.unrealized_pnl(Price::try_new(dec!(105)).unwrap()), dec!(73.50));
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo +stable test -p stockwise-types`
Expected: FAIL.

- [ ] **Step 3: Implement `market.rs`, `order.rs`, `position.rs`, and `risk.rs`**

In `Position::apply_fill`, match FIFO against opposing-sign lots in `self.lots`; when a single fill both closes opposing lots and opens a residual flip-side lot, split `fill.fee` between closed quantity and opened quantity via `Money::apportion_minor` so `realized_pnl + remaining_lot_fees` conserves every minor unit.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo +stable test -p stockwise-types && cargo +stable clippy -p stockwise-types --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/stockwise-types
git commit -m "feat(types): add market events, order intents, and exact long/short FIFO position netting"
```

---

### Task 4: Deterministic Clocks, Sequenced Envelopes & Replay/Live Event Bus (`stockwise-bus`)

**Files:**
- Create:
  - `crates/stockwise-bus/src/clock.rs`
  - `crates/stockwise-bus/src/envelope.rs`
  - `crates/stockwise-bus/src/replay.rs`
  - `crates/stockwise-bus/src/live.rs`
- Modify: `crates/stockwise-bus/src/lib.rs`

**Interfaces:**
- Consumes: `MarketEvent`, `OrderIntent`, `ExecutionEvent`, `RiskLimits` from `stockwise-types`.
- Produces:
  - `pub trait Clock: Send + Sync { fn now_ns(&self) -> i64; fn now_utc(&self) -> DateTime<Utc>; }`
  - `pub struct WallClock;` and `pub struct SimulatedClock(AtomicI64);` (`SimulatedClock::new(start_ns: i64)`, `advance_to(&self, ts_ns: i64) -> Result<(), BusError>` rejecting backward time travel)
  - `pub enum TzRule { FixedMinutes(i32), UsEastern, Eu(i32), AuEastern }` (salvaged pure timezone offset math from `HEAD~3:src/clock.rs`)
  - `pub struct MonotonicSeq(pub u64);`
  - `pub enum EventPriority { Risk = 0, Execution = 1, Order = 2, Market = 3, Timer = 4 }`
  - `pub struct EventEnvelope<T> { pub seq: MonotonicSeq, pub ts_ns: i64, pub priority: EventPriority, pub payload: T }`
  - `pub enum BusEvent { Market(MarketEvent), Order(OrderIntent), Execution(ExecutionEvent), KillSwitch { reason: String } }`
  - `pub struct ReplayQueue` (`push(&mut self, ts_ns: i64, payload: BusEvent) -> MonotonicSeq`, `pop_next(&mut self, clock: &SimulatedClock) -> Option<EventEnvelope<BusEvent>>`, `len(&self) -> usize`)
  - `pub struct LiveBus` (`new(capacity: usize) -> Self`, `publish(&self, payload: BusEvent) -> Result<MonotonicSeq, BusError>`, `subscribe(&self) -> tokio::sync::broadcast::Receiver<EventEnvelope<BusEvent>>`)

- [ ] **Step 1: Write failing tests for deterministic tie-breaking, monotonic clock guard, and live pub/sub**

```rust
#[test]
fn replay_queue_breaks_equal_timestamp_ties_deterministically() {
    let clock = SimulatedClock::new(1_000);
    let mut q = ReplayQueue::new();
    let tick = BusEvent::Market(MarketEvent::Tick(sample_tick(2_000)));
    let exec = BusEvent::Execution(ExecutionEvent::Cancelled { client_order_id: "c1".into() });
    let kill = BusEvent::KillSwitch { reason: "max daily loss".into() };

    q.push(2_000, tick);
    q.push(2_000, exec);
    q.push(2_000, kill);

    // Same ts_ns = 2_000 -> Risk (KillSwitch) first, Execution second, Market third
    let first = q.pop_next(&clock).unwrap();
    let second = q.pop_next(&clock).unwrap();
    let third = q.pop_next(&clock).unwrap();
    assert!(matches!(first.payload, BusEvent::KillSwitch { .. }));
    assert!(matches!(second.payload, BusEvent::Execution(_)));
    assert!(matches!(third.payload, BusEvent::Market(_)));
    assert_eq!(clock.now_ns(), 2_000);
}

#[test]
fn simulated_clock_rejects_backward_time_travel() {
    let clock = SimulatedClock::new(5_000);
    assert!(clock.advance_to(4_999).is_err());
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo +stable test -p stockwise-bus`
Expected: FAIL.

- [ ] **Step 3: Implement `clock.rs`, `envelope.rs`, `replay.rs`, and `live.rs`**

Implement `Ord` on an internal `HeapItem` via `Reverse((ts_ns, priority as u8, seq.0))` in `std::collections::BinaryHeap` so `ReplayQueue::pop_next` advances `SimulatedClock` and guarantees deterministic ordering.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo +stable test -p stockwise-bus && cargo +stable clippy -p stockwise-bus --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/stockwise-bus
git commit -m "feat(bus): add SimulatedClock, WallClock, ReplayQueue k-way min-heap, and LiveBus"
```

---

### Task 5: Salvage Core Quant Math, Decimal CostModel, Keyring Secrets, Vault Header & MCP Connect (`stockwise-vault`, `stockwise-venues`, `stockwise-engine`, `stockwise-tui`, `stockwise-mcp`)

**Files:**
- Modify / Create:
  - `crates/stockwise-vault/src/lib.rs`
  - `crates/stockwise-venues/src/secrets.rs`, `crates/stockwise-venues/src/traits.rs`, `crates/stockwise-venues/src/lib.rs`
  - `crates/stockwise-engine/src/costs.rs`, `crates/stockwise-engine/src/stats.rs`, `crates/stockwise-engine/src/strategy.rs`, `crates/stockwise-engine/src/lib.rs`
  - `crates/stockwise-tui/src/lib.rs`
  - `crates/stockwise-mcp/src/connect.rs`, `crates/stockwise-mcp/src/lib.rs`

**Interfaces:**
- Consumes: `stockwise-types` and `stockwise-bus` types from Tasks 2–4.
- Produces:
  - `stockwise_vault`: `pub const SWV_MAGIC: [u8; 4] = *b"SWV1";`, `pub enum SegmentKind { Ticks = 1, BookL2 = 2, Bars1m = 3, Bars1d = 4 }`, `pub struct SwvHeader { pub magic: [u8; 4], pub kind: SegmentKind, pub price_scale: u8, pub qty_scale: u8, pub record_count: u64, pub crc32: u32 }` (`encode(&self) -> [u8; 32]`, `decode(bytes: &[u8; 32]) -> Result<Self, VaultError>`)
  - `stockwise_venues`: `pub struct Secret(String)` (redacted `Debug`), `pub trait SecretBackend: Send + Sync`, `pub struct OsKeyring`, `pub struct MemoryKeyring`, `#[async_trait] pub trait MarketFeed: Send + Sync { fn venue_id(&self) -> &'static str; async fn subscribe(&self, instruments: &[InstrumentId], bus: &LiveBus) -> anyhow::Result<()>; }`, `#[async_trait] pub trait ExecutionVenue: Send + Sync { fn venue_id(&self) -> &'static str; async fn submit(&self, intent: &OrderIntent) -> anyhow::Result<ExecutionEvent>; }`
  - `stockwise_engine`:
    - `pub struct CostModel` (`in_intraday()`, `in_delivery()`, `us_zero()`, `crypto_bps(Decimal)`, `pub fn compute_fees(&self, side: Side, price: Price, qty: Qty, multiplier: Decimal, currency: Currency) -> Money` using `Decimal` arithmetic rounded half-away-from-zero to `currency.minor_scale()`)
    - `pub fn norm_cdf(x: f64) -> f64`, `pub fn norm_ppf(p: f64) -> f64`, `pub fn probabilistic_sharpe(observed_sr: f64, benchmark_sr: f64, n_obs: usize, skew: f64, kurt: f64) -> Option<f64>`, `pub fn deflated_sharpe(observed_sr: f64, sr_std_across_trials: f64, n_trials: usize, n_obs: usize, skew: f64, kurt: f64) -> Option<f64>` (clamped to `[0.0, 1.0]`, returning `None` when `n_obs < 3`)
    - `pub trait Strategy: Send { fn id(&self) -> &str; fn subscriptions(&self) -> &[InstrumentId]; fn on_market(&mut self, event: &MarketEvent, clock: &dyn Clock) -> Vec<OrderIntent>; fn on_execution(&mut self, event: &ExecutionEvent, clock: &dyn Clock) -> Vec<OrderIntent>; }`
  - `stockwise_tui`: `pub struct RestoreGuard;` + `pub fn parse_size(s: &str) -> anyhow::Result<(u16, u16)>`
  - `stockwise_mcp`: `pub const CLIENT_IDS: &[&str]` (all 14 AI hosts) + `pub fn clients(home: &Path) -> Vec<Client>` + `pub fn register_client(client: &Client, bin_path: &Path) -> anyhow::Result<ConnectReport>`

- [ ] **Step 1: Write failing tests across the 5 crates**

Test `SwvHeader` 32-byte roundtrip & bad-magic rejection in `stockwise-vault`; `Secret` debug redaction + `MemoryKeyring` roundtrip in `stockwise-venues`; `CostModel::in_intraday()` exact `Decimal` NSE STT/GST/stamp calculation + `norm_cdf(norm_ppf(0.95))` accuracy `<1e-9` + `deflated_sharpe` `[0.0, 1.0]` clamping in `stockwise-engine`; `parse_size("120x40")` in `stockwise-tui`; and temp-dir JSON/TOML MCP config injection across `claude-desktop`, `cursor`, `antigravity`, and `codex` in `stockwise-mcp`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo +stable test -p stockwise-vault -p stockwise-venues -p stockwise-engine -p stockwise-tui -p stockwise-mcp`
Expected: FAIL.

- [ ] **Step 3: Implement salvaged & upgraded modules across the 5 crates**

Reference the git-preserved prior implementations for `OsKeyring`/`Secret`, Hart `norm_cdf` / Acklam `norm_ppf`, Indian statutory charge rates (converting all `f64` charge math to `rust_decimal::Decimal`), `parse_size`, and 14-client MCP config formats (updating the embedded `SKILL` text to describe StockWise's trading engine, vault, and non-advisory rules with zero tax references).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo +stable test --workspace && cargo +stable clippy --workspace --all-targets --all-features -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/stockwise-vault crates/stockwise-venues crates/stockwise-engine crates/stockwise-tui crates/stockwise-mcp
git commit -m "feat(crates): add SwvHeader, keyring venue traits, Decimal CostModel, PSR/DSR stats, and 14-client MCP installer"
```

---

### Task 6: Declarative `stockwise.toml` Config Loader & 9-Command CLI Entrypoint (`stockwise`)

**Files:**
- Create:
  - `src/cli/mod.rs`
  - `src/cli/config.rs`
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: `Currency`, `InstrumentId`, `Price`, `Qty`, `Lot`, `RiskLimits` from `stockwise-types`; `parse_size` from `stockwise-tui`; `clients`, `register_client` from `stockwise-mcp`.
- Produces:
  - `pub enum ExecutionMode { Paper, Live }`
  - `pub enum SortMode { ChangePct, Alpha, Value, Custom }`
  - `pub enum ConfigError` (`ImplicitLiveForbidden`, `Io`, `Toml`, `InvalidSymbol`, `InvalidDecimal`)
  - `pub struct WatchGroup { pub name: String, pub watch: Vec<InstrumentId> }`
  - `pub struct ConfigLot { pub symbol: InstrumentId, pub qty: Qty, pub unit_cost: Price, pub fee: Decimal }`
  - `pub struct WorkspaceConfig` (`load_from_str(s: &str) -> Result<Self, ConfigError>`, `load_default() -> Result<Self, ConfigError>`)
  - 9-command `clap::Parser` CLI (`Cli` + `Command` enum: `Tui`, `Watch`, `Statusbar`, `Vault`, `Backtest`, `Run`, `Order`, `Venue`, `Mcp`, `Connect` + top-level `-w, --watch <SYMBOLS>` zero-setup flag, `--config <PATH>`, `--json`, `--csv`).

- [ ] **Step 1: Write failing config & CLI parsing tests in `src/cli/config.rs` and `src/cli/mod.rs`**

```rust
#[test]
fn config_parses_groups_long_and_short_lots_and_risk_limits() {
    let raw = r#"
        refresh_ms = 1000
        currency = "USD"
        default_mode = "paper"

        [[groups]]
        name = "core"
        watch = ["AAPL", "BINANCE:BTCUSDT", "RELIANCE.NS"]

        [[lots]]
        symbol = "NVDA"
        qty = "25"
        unit_cost = "118.40"
        fee = "1.00"

        [[lots]]
        symbol = "TSLA"
        qty = "-10"
        unit_cost = "250.00"
    "#;
    let cfg = WorkspaceConfig::load_from_str(raw).unwrap();
    assert_eq!(cfg.groups[0].watch.len(), 3);
    assert!(cfg.lots[0].qty.is_long());
    assert!(cfg.lots[1].qty.is_short());
}

#[test]
fn config_rejects_implicit_live_default_mode() {
    let raw = r#"default_mode = "live""#;
    assert!(matches!(
        WorkspaceConfig::load_from_str(raw),
        Err(ConfigError::ImplicitLiveForbidden)
    ));
}

#[test]
fn cli_supports_zero_setup_watch_flag_and_all_subcommands() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["stockwise", "-w", "AAPL,BTC-USD"]).unwrap();
    assert_eq!(cli.watch.unwrap(), vec!["AAPL", "BTC-USD"]);

    let run_paper = Cli::try_parse_from(["stockwise", "run", "momentum.toml"]).unwrap();
    assert!(matches!(run_paper.command, Some(Command::Run { live: false, .. })));
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo +stable test --bin stockwise`
Expected: FAIL.

- [ ] **Step 3: Implement `src/cli/config.rs`, `src/cli/mod.rs`, and `<300`-line `src/main.rs`**

Wire real Phase 1 handlers for `stockwise connect` (calling `stockwise_mcp::register_client`), `stockwise venue ls` (`--json` / `--csv` listing the 9 planned open venues and their `OsKeyring` configuration status), and clean structured `--json` / human status stubs for the Phase 2–5 subcommands (`vault`, `watch`, `tui`, `backtest`, `run`, `order`, `mcp`) so every command parses, validates config/risk rules, and exits cleanly.

- [ ] **Step 4: Run full workspace verification gate**

Run:
```bash
cargo +stable fmt --all -- --check
cargo +stable clippy --all-targets --all-features -- -D warnings
cargo +stable test --workspace
```
Expected: All 3 verification commands PASS with 0 warnings and 0 failures.

- [ ] **Step 5: Commit**

```bash
git add src Cargo.toml Cargo.lock
git commit -m "feat(cli): add stockwise.toml loader with implicit-live guard and 9-command pure-Rust CLI"
```
