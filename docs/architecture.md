# Architecture

One binary, `stockwise`, over seven crates. Rust 1.89 or newer, edition 2024.

```text
src/                  the CLI
  main.rs             entry point
  terminal.rs         removes control characters from printed text
  cli/mod.rs          command definitions and dispatch
  cli/runtime.rs      command handlers
  cli/config.rs       stockwise.toml
  cli/error.rs        --json error codes
  cli/history.rs      downloading price history
  cli/holdings/       holdings imported from a broker's file
  cli/orders.rs       order commands
  cli/quotes.rs       quotes
  cli/record.rs       vault record
  cli/signals/        signal: loading prices, testing the rule, card and table, saved signals and their score
  cli/portfolio.rs    watch and statusbar --portfolio
  cli/report*.rs      backtest report, text and HTML
  cli/alerts*         alerts and their targets
  cli/output.rs       CSV and JSON shapes
  cli/statusbar.rs    status bar formats
  cli/symbols.rs      company-name hints
crates/
  stockwise-types     Money, Price, Qty, instruments, orders, positions, risk limits
  stockwise-bus       clock, event envelope, replay queue, live bus
  stockwise-vault     .swv segments, CRC32, catalog.db
  stockwise-venues    Binance, Coinbase and Yahoo feeds; broker connectors; OS keyring
  stockwise-engine    indicators, strategies, costs, ledger, risk gate, replay, paper, live
  stockwise-tui       the ratatui desk
  stockwise-mcp       MCP server and the AI host installer
skills/               the agent skills (copies are embedded in stockwise-mcp)
site/                 builds these docs with mdBook
scripts/              changelog and release helpers
packaging/            installers and package recipes
```

## Flow

1. A feed in `stockwise-venues` returns quotes or bars, streamed or polled.
2. The vault stores bars and recorded quotes.
3. The engine passes events to a strategy, which returns order intents.
4. The risk gate accepts or refuses each intent.
5. A replay or paper backplane fills it. They share one set of rules for orders, also for how much of the
   volume a strategy gets. `order confirm` instead sends an order that a person confirmed to an Alpaca
   practice account, through the live backplane.

## Rules that hold everywhere

- Money is `rust_decimal::Decimal`. `f64` is for indicators and ratios.
- Paper is the default. No command trades with real money.
- MCP has no tool that sends an order to a broker. Only `src/cli/practice_order.rs` does, after a person
  typed a code.
- Secrets live in the OS keyring and are redacted in output.
- Tests run offline.

The design is in the
[design spec](https://github.com/iamsaquib8/stockwise/blob/main/docs/superpowers/specs/2026-12-17-stockwise-algo-engine-design.md).
