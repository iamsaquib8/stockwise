# `run --once --no-wait` Design

## Intent & Why

When `stockwise run <strategy> --once` runs on a multi-symbol basket (for example 15 NSE `.NS` tickers via cron or launchd), Yahoo Finance occasionally omits the previous day's closing bar for 1–3 symbols. Today `run --once` stalls for up to an hour (`PATIENCE_NS`) before timing out, which blocks scheduled runs.

Issue: [#680](https://github.com/iamsaquib8/stockwise/issues/680)

## Goals, Non-Goals, Anti-Goals

- **Goals:**
  - Add `--no-wait` (requiring `--once`) so `run --once` never sleeps waiting on missing closing bars, missing trading hours, transient network/feed errors, or post-split bar reloads.
  - On `kind = "rules"` strategies when some symbols have fresh bars and 1–2 are missing: trade the fresh symbols immediately, skip the missing ones, report the skipped symbols, and exit `1` (triggering `RunFailed` notification).
  - On `kind = "rebalance"` baskets when any symbol is missing: trade nothing, fail fast with exit `1`, and name the missing symbols.
  - Keep error messages accurate when `--no-wait` is set (do not claim "for an hour" / "within an hour").
- **Non-Goals:**
  - Changing the default `run --once` wait behavior (remains 1 hour).
  - Changing `run --once --json` stdout format (remains one JSON record per execution event; notes/errors stay on stderr).
  - Adding a custom duration parser (`--wait <duration>`).
- **Anti-Goals:**
  - Weakening `kind = "rebalance"` all-symbols safety.
  - Silently returning exit `0` when symbols were skipped.

## Constraints

- Must register `--no-wait` under `run` in `src/cli/stable_tests.rs`.
- All tests must run offline with simulated clocks and mock venues.
- Follow `AGENTS.md`: changelog fragment in `changelog.d/`, update `docs/commands.md` and `docs/paper.md`, pass `fmt`, `clippy`, workspace tests, and `scripts/changelog.py check`.

## Approaches Considered

1. **Thread `patience_ns: i64` through `run --once` via `--no-wait` (Chosen):**
   - `patience_ns = if no_wait { 0 } else { PATIENCE_NS }` passed into `once::connected`, `once::patiently`, `Once` (`decide_once` and `sum_up`), and the post-split reload loop in `src/cli/run.rs`.
   - Minimal surface area, matches existing `--no-open` / `--no-log` flags, and avoids stalls in all four wait loops.
2. **Add `--wait <duration>` (e.g. `--wait 0s`, `--wait 5m`):**
   - More flexible, but requires adding a duration parser and extra validation/docs for a flag whose primary use case is disabling the 1-hour wait in cron/launchd. Can still be added later without breaking `--no-wait`.
3. **Only skip the sleep inside `decide_once`:**
   - Rejected because `connected()`, `patiently(load)`, and post-split reloads also wait up to `PATIENCE_NS` (1 hour) and would still stall scheduled runs.

## Decided Behavior

- CLI: `stockwise run <strategy> --once --no-wait` (`--no-wait` requires `--once`, conflicts with `--status`).
- Partial bars on `kind = "rules"` with `--no-wait`: fresh symbols are evaluated and traded, missing symbols are skipped and named in the error, exit `1` + `RunFailed`.
- Partial bars on `kind = "rebalance"` with `--no-wait`: no orders placed, missing symbols named in the error, exit `1` + `RunFailed`.
- All bars present with `--no-wait`: succeeds (`Ok(())`, exit `0`).

## Left to Implementation

- Exact wording of the `--no-wait` error messages (matching StockWise's plain-language style).
- Unit and integration test cases in `src/cli/mod.rs`, `src/cli/stable_tests.rs`, and `src/cli/run_once_tests.rs`.
