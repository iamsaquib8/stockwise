# `run --once --no-wait` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add `--no-wait` to `stockwise run --once` so scheduled runs fail fast without waiting up to an hour when closing bars, trading hours, or feed responses are missing, while still trading fresh symbols on `kind = "rules"` strategies and keeping `kind = "rebalance"` baskets strict.

**Architecture:** Add `--no-wait` (`requires = "once"`, conflicts with `--status`) to `Command::Run`, register it in `stable_tests.rs`, and thread `patience_ns: i64` (`0` when `--no-wait`, `PATIENCE_NS = HOUR_NS` otherwise) through all four `run --once` wait loops (`once::connected`, `once::patiently`, `Once` in `decide_once`/`sum_up`, and the post-split reload loop in `src/cli/run.rs`) with duration-accurate error messages.

**Tech Stack:** Rust 1.89+ (edition 2024), `clap`, `tokio` (paused simulated clock in tests), `anyhow`.

**Spec:** [docs/superpowers/specs/2027-01-01-run-once-no-wait-design.md](../specs/2027-01-01-run-once-no-wait-design.md)

## Global Constraints

- Default `run --once` behavior (1-hour `PATIENCE_NS` and existing messages) must remain 100% unchanged when `--no-wait` is omitted.
- `run --once --json` stdout format must remain unchanged (one JSON record per execution event; notes/errors on stderr).
- `--no-wait` must be registered under `"run"` in `STABLE` in `src/cli/stable_tests.rs`.
- All tests run offline with simulated clocks and mock venues.
- Follow `AGENTS.md`: add `changelog.d/680.added.md`, update `docs/commands.md` and `docs/paper.md`, and pass `cargo +stable fmt --all -- --check`, `cargo +stable clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo +stable test --workspace --all-features --locked`, and `python3 scripts/changelog.py check`.

## Review Focus

- `--no-wait` without `--once` or combined with `--status` must be rejected by `clap` before running.
- `kind = "rules"` with 1 missing symbol and 1 fresh symbol under `--no-wait` must trade the fresh symbol, skip the missing symbol, spend zero wait time (no `"waiting up to an hour"`), and return `Err` naming only the missing symbol without claiming `"within an hour"`.
- `kind = "rebalance"` with 1 missing symbol under `--no-wait` must place zero orders, spend zero wait time, and return `Err` naming the missing symbol.
- `kind = "rules"` whose reference symbol (`close of MSFT > 0`) is missing under `--no-wait` must fail fast on the first pass (`held_back` path in `decide_once`) without waiting an hour.
- Transient venue/network errors (`connected`, `patiently`, `down` during `decide_once`) under `--no-wait` must fail fast on the first attempt without sleeping or claiming `"for an hour"`.

---

### Task 1: CLI `--no-wait` flag, stability registry, and `patience_ns` plumbing

**Files:**
- Modify: `src/cli/mod.rs:510-555`, `src/cli/mod.rs:1280-1335`, `src/cli/mod.rs:1910-1940`
- Modify: `src/cli/stable_tests.rs:42-46`
- Modify: `src/cli/run.rs:115-145`, `src/cli/run.rs:215-245`, `src/cli/run.rs:325-410`
- Modify: `src/cli/run_once.rs:130-210`, `src/cli/run_once.rs:500-560`, `src/cli/run_once.rs:900-965`
- Modify: `src/cli/run_tests.rs:545-610`, `src/cli/run_tests.rs:700-735`

**Interfaces:**
- Produces:
  - `Command::Run { ..., no_wait: bool, ... }` in `src/cli/mod.rs` (`#[arg(long, requires = "once")]`, added to `status`'s `conflicts_with_all`)
  - `run::paper(..., once: bool, no_wait: bool, format: OutputFormat) -> Result<()>` in `src/cli/run.rs`
  - `once::connected(feed: &dyn MarketFeed, id: &InstrumentId, clock: &dyn Clock, patience_ns: i64) -> Result<()>`
  - `once::patiently<T>(clock: &dyn Clock, patience_ns: i64, ask: impl AsyncFn() -> Result<T>) -> Result<T>`
  - `Once::begin(..., patience_ns: i64) -> Result<Self>` storing `patience_ns: i64` on `Once`
  - `Session1.no_wait: bool` (default `false`) in `src/cli/run_tests.rs`

- [ ] **Step 1: Write failing CLI parsing tests in `src/cli/mod.rs`**

Add assertions to `cli_supports_zero_setup_watch_flag_and_all_subcommands` (or a dedicated test `run_no_wait_requires_once_and_conflicts_with_status`):
```rust
#[test]
fn run_no_wait_requires_once_and_conflicts_with_status() {
    let parsed =
        Cli::try_parse_from(["stockwise", "run", "sma-cross", "--once", "--no-wait"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(Command::Run { once: true, no_wait: true, .. })
    ));
    assert!(Cli::try_parse_from(["stockwise", "run", "sma-cross", "--no-wait"]).is_err());
    assert!(Cli::try_parse_from(["stockwise", "run", "--status", "--no-wait"]).is_err());
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo +stable test --bin stockwise run_no_wait_requires_once_and_conflicts_with_status`
Expected: FAIL to compile (`no_wait` field does not exist on `Command::Run`).

- [ ] **Step 3: Add `--no-wait` to `Command::Run`, register in `stable_tests.rs`, and wire `patience_ns`**

1. In `src/cli/mod.rs`:
   - Add `"no_wait"` to `Command::Run::status`'s `conflicts_with_all`.
   - Add `#[arg(long, requires = "once")] no_wait: bool` with plain-language doc comment explaining it fails fast instead of waiting up to an hour when closing prices or the feed are missing.
   - Pass `*no_wait` to `run::paper(...)`.
2. In `src/cli/stable_tests.rs`:
   - Add `--no-wait` to the `"run"` entry in `STABLE`.
3. In `src/cli/run_once.rs`:
   - Update `connected` and `patiently` to accept `patience_ns: i64`. When `patience_ns == 0`, fail immediately on transient error with `"the price source did not answer. Nothing was decided; {AGAIN}"` (without printing `"trying again for an hour"` or sleeping). When `patience_ns > 0`, preserve exact existing wording.
   - Add `patience_ns: i64` to `Once` and `Once::begin`.
   - In `decide_once`: read `let patience_ns = self.settings.once.as_ref().map_or(PATIENCE_NS, |o| o.patience_ns);`, compute `let patient = self.clock.now_ns() - began_ns < patience_ns;`. When `if waits` triggers after `sum_up`, bail with `"the finished day could not be decided on; {AGAIN}"` if `patience_ns == 0`, else keep `"the finished day could not be decided on for an hour; {AGAIN}"`.
   - In `sum_up`: if `!round.missing.is_empty()`, bail with `"{}. Nothing was decided there; {AGAIN}"` if `patience_ns == 0`, else keep `"{}. That did not change within an hour, so nothing was decided there; {AGAIN}"`.
4. In `src/cli/run.rs`:
   - Compute `let patience_ns = if no_wait { 0 } else { once::PATIENCE_NS };`.
   - Pass `patience_ns` to `once::connected`, `once::patiently`, `once::Once::begin`, and use it in the post-split reload loop (`clock.now_ns() - loaded_ns >= patience_ns`, with `"the prices after a split did not come"` when `patience_ns == 0`).
5. In `src/cli/run_tests.rs`:
   - Add `no_wait: bool` (default `false`) to `Session1` and pass `if self.no_wait { 0 } else { once::PATIENCE_NS }` to `Once::begin`.

- [ ] **Step 4: Run CLI and stability tests to verify they pass**

Run: `cargo +stable test --bin stockwise run_no_wait_requires_once_and_conflicts_with_status` and `cargo +stable test --bin stockwise stable_tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/cli/mod.rs src/cli/stable_tests.rs src/cli/run.rs src/cli/run_once.rs src/cli/run_tests.rs
git commit -m "feat(run): add --no-wait flag and patience_ns plumbing for run --once"
```

---

### Task 2: Offline behavioral tests for `run --once --no-wait`

**Files:**
- Modify: `src/cli/run_once_tests.rs`

**Interfaces:**
- Consumes: `Session1.no_wait`, `once::patiently(clock, patience_ns, ask)` from Task 1.
- Produces: Offline tests covering all 5 Review Focus scenarios.

- [ ] **Step 1: Add offline tests in `src/cli/run_once_tests.rs`**

Add tests using `#[tokio::test(start_paused = true)]`:
1. `no_wait_trades_fresh_rules_symbols_and_fails_fast_for_missing_one`:
   - Two-symbol `kind = "rules"` (`sized`), `once.no_wait = true`, remove day 6 bar for `MSFT` while keeping `AAPL`.
   - Start at `after(&days, 6)` (hours before next open, so `hurry` is false).
   - Assert `ended.is_err()`, error mentions `MSFT` and NOT `AAPL`, error does NOT mention `"within an hour"`, `count(&said, "waiting up to an hour") == 0`, `count(&said, "AUTO:AAPL close") == 1`, and an open order was placed for `AAPL` (and none for `MSFT`).
2. `no_wait_on_basket_places_nothing_and_fails_fast_when_one_bar_is_missing`:
   - Two-symbol `kind = "rebalance"` (`weekly`), `once.no_wait = true`, remove day 6 bar for `MSFT`.
   - Assert `ended.is_err()`, error mentions `MSFT`, error does NOT mention `"within an hour"`, `count(&said, "waiting up to an hour") == 0`, and `db.open().open_orders().unwrap().is_empty()`.
3. `no_wait_fails_fast_when_reference_bar_is_missing`:
   - `kind = "rules"` with `entry=['close of MSFT > 0']`, `once.no_wait = true`, `MSFT` reference bar late by 9 hours.
   - Start at `after(&days, 6)`.
   - Assert `ended.is_err()`, error does NOT mention `"for an hour"`, `count(&said, "waiting up to an hour") == 0`, and no order placed.
4. `no_wait_fails_fast_on_transient_network_errors`:
   - Test `once::patiently(&clock, 0, ...)` returning `Err(VenueError::Disconnected("offline".into()).into())` fails immediately on attempt 1 without `"for an hour"`.
   - Test `decide_once` with `once.no_wait = true` and `once.down = Some((at, at + 20 * MINUTE_NS))` fails immediately with `count(&said, "waiting up to an hour") == 0`.
5. `no_wait_succeeds_normally_when_all_bars_are_present`:
   - Two-symbol `kind = "rules"` (`sized`), `once.no_wait = true`, all bars present.
   - Assert `ended.is_ok()` and orders placed normally.

- [ ] **Step 2: Run the new tests**

Run: `cargo +stable test --bin stockwise no_wait_`
Expected: PASS (5 tests passing).

- [ ] **Step 3: Commit**

```bash
git add src/cli/run_once_tests.rs
git commit -m "test(run): cover run --once --no-wait partial bars, baskets, references, and network failures"
```

---

### Task 3: Docs, changelog fragment, and full workspace verification

**Files:**
- Modify: `docs/commands.md:820-836`
- Modify: `docs/paper.md:500-515`
- Create: `changelog.d/680.added.md`

**Interfaces:**
- Consumes: Final CLI flag name `--no-wait` and behavior from Tasks 1–2.

- [ ] **Step 1: Update `docs/commands.md`, `docs/paper.md`, and create `changelog.d/680.added.md`**

- In `docs/commands.md` under `## run`: document `--no-wait` (with `--once`: fail fast instead of waiting up to an hour when closing prices or the feed are missing; non-basket strategies still decide on symbols with fresh bars and name the skipped ones).
- In `docs/paper.md` under `#### Once a day` ("When a closing price is late"): note that `--no-wait` skips the 1-hour wait and fails right away.
- Create `changelog.d/680.added.md`:
  ```markdown
  - `run --once --no-wait` fails fast instead of waiting up to an hour when a feed
    misses closing prices or does not answer, while still deciding on symbols with
    fresh bars for rule strategies
    ([#680](https://github.com/iamsaquib8/stockwise/issues/680)).
  ```

- [ ] **Step 2: Run all required verification commands from `AGENTS.md`**

Run:
```bash
cargo +stable fmt --all -- --check
cargo +stable clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo +stable test --workspace --all-features --locked
python3 scripts/changelog.py check
```
Expected: All four commands exit 0 with zero warnings or failures (including `tests/docs_commands.rs` and `tests/one_folder.rs`).

- [ ] **Step 3: Commit docs, changelog, and specs/plans**

```bash
git add docs/commands.md docs/paper.md changelog.d/680.added.md docs/superpowers/specs/2027-01-01-run-once-no-wait-design.md docs/superpowers/plans/2027-01-01-run-once-no-wait.md
git commit -m "docs(run): document --no-wait and add changelog fragment for #680"
```
