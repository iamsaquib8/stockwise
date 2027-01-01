# Guide for coding agents

StockWise is a local trading engine in Rust 1.89 or newer (edition 2024): a market-data vault, a strategy
engine, paper trading, a terminal desk and an MCP server in one binary. It replaced an older
finance and tax app in December 2026. If an issue or an old file mentions tax, funds, IPOs or
"actions", that code is gone.

Trust the source, then `README.md`, `ROADMAP.md` and the
[design spec](docs/superpowers/specs/2026-12-17-stockwise-algo-engine-design.md).

## Layout

- `src/`: the CLI. `cli/mod.rs` defines the commands, `cli/runtime.rs` runs them.
- `crates/stockwise-types`: money, instruments, orders, positions, risk limits.
- `crates/stockwise-bus`: clock and event replay.
- `crates/stockwise-vault`: `.swv` segments and the SQLite catalog.
- `crates/stockwise-venues`: quote feeds, broker connectors, OS keyring.
- `crates/stockwise-engine`: indicators, strategies, costs, risk gate, replay, paper, live.
- `crates/stockwise-tui`: the terminal desk.
- `crates/stockwise-mcp`: MCP server and `connect`.

Commands: `tui`, `watch`, `alert`, `dashboard`, `report`, `statusbar`, `holdings`, `vault`, `backtest`,
`tested`, `signal`, `screen`, `run`, `pause`, `resume`, `compare`, `order`, `venue`, `mcp` (`connect` registers it), `folder`. Details are in
[docs/commands.md](docs/commands.md).

## Build and test

```bash
cargo +stable fmt --all -- --check
cargo +stable clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo +stable test --workspace --all-features --locked
python3 scripts/changelog.py check
```

Without `--workspace`, cargo skips the crates. To try the binary without touching your own data,
run it with `STOCKWISE_DATA_DIR` set to the full path of a scratch directory. Broker keys are still the real ones.

## Rules

- **Money.** Prices, quantities, cash and fees use `rust_decimal::Decimal`. `f64` is only for
  indicators, charts and ratios.
- **Tests run offline.** No live venue, no real keyring. Use local mock servers.
- **Folders.** Only `stockwise_types::folders` chooses where files go, so that `STOCKWISE_DATA_DIR` moves all of
  them. `tests/one_folder.rs` fails on any other use of `dirs` or `HOME`.
- **Errors.** `anyhow` with context in the binary, typed errors in crates. In the CLI use
  `bail_invalid!` and `bail_rejected!` so `--json` codes stay right.
- **Changelog.** Each user-visible change adds a fragment in `changelog.d/`
  ([format](changelog.d/README.md)). Do not edit `CHANGELOG.md`.
- **Docs.** Check every command and flag against `--help`. `tests/docs_commands.rs` fails on a
  `stockwise` subcommand that does not exist.
- **Secrets and data.** Keys live in the OS keyring and never in code, logs or fixtures. Do not
  commit raw market data outside test fixtures.

## Safety

- Paper is the default. No command trades with real money, and `run --live` is refused. Only
  `order confirm` sends an order to a broker: to an Alpaca practice account, after somebody typed a code
  in a terminal. An AI with a shell could type it too, so this must stay a practice account.
- AI never places live orders. MCP has no live order tool; do not add one. It can prepare a practice
  order and must never be able to confirm one.
- Never weaken the risk gate or a confirmation without the owner's decision.
- Signals are educational output of rules the user chose. No tips, price targets or promised
  returns. See [DISCLAIMER.md](DISCLAIMER.md).
