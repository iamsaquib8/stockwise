# Roadmap

StockWise is a local-first trading engine: a market-data vault, a strategy engine, a terminal desk
and an MCP server in one Rust binary. This page says what works today, what comes next and what is
out of scope. A release ships when its "done when" list is true; dates are aims.

Have an opinion? Open a [Discussion](https://github.com/iamsaquib8/stockwise/discussions) or upvote
an [issue](https://github.com/iamsaquib8/stockwise/issues). Releases are tracked as
[milestones](https://github.com/iamsaquib8/stockwise/milestones).

> **Changed in December 2026.** StockWise dropped personal finance and tax to focus on trading (see
> the [design](https://github.com/iamsaquib8/stockwise/blob/main/docs/superpowers/specs/2026-12-17-stockwise-algo-engine-design.md)).
> The earlier plan for tax, funds, IPOs and net worth no longer applies. Some issues linked below
> still describe the old code in their text; their titles are current.

Legend: ✅ works today · 📋 planned · 💡 exploring

## What works today

- ✅ **Quotes without an API key** from Binance, Coinbase and Yahoo, for crypto, US and Indian
  symbols: `watch`, `statusbar` and the terminal desk
- ✅ **Local vault**: daily and one-minute bars and recorded ticks in checksummed `.swv` files
- ✅ **Backtests** with exact decimal accounting and Indian, US and crypto cost models, plus
  `--walkforward`, `--monte-carlo` and `--cpcv` (how often, across historical splits, the settings
  that did best in-sample ranked at or below the median out of sample)
- ✅ **Strategies**: `sma-cross`, `rsi-reversion` and `breakout`, tunable in a TOML file, with
  trailing and ATR stops for long positions
- ✅ **Paper trading** behind the risk gate, with charges and the breakeven price shown by
  `order buy|sell --dry-run`
- ✅ **MCP server** with 15 tools (including the overfitting check), read-only risk and position
  resources, paper orders only, and `connect` for 14 AI hosts
- ✅ **Scripting**: `--json` and `--csv`, and `{"error": {"code", "message"}}` when a `--json`
  command fails

### Known gaps

These parts of the design are not built yet, so they come first:

- **Only `watch --stream` streams.** It uses WebSocket for Binance and Coinbase. Other symbols,
  `run`, `vault record` and the desk still ask for a new quote on a timer.
- **`run --live` does not trade.** It checks the confirmation flags, the credentials and the risk
  limits, then stops.
- **WASM strategies do not load.** Only the built-in names and TOML files work.
- **History is short.** `vault pull` fetches at most 500 bars, whatever `--from` says.
- **Backtests fill too early.** A market order fills at the close of the bar that triggered it,
  so results are slightly optimistic.
- **Waiting paper orders never fill.** A limit order that does not fill at once is stored and not
  checked again.
- **The order size limit also blocks exits.** A position that has grown past
  `max_order_notional` cannot be closed by its stop in one order.
- **Orders cover US, Indian, Binance and Coinbase instruments only.** Other exchanges can be
  watched and backtested, but the engine does not know their currency.


## 0.9: finish what the commands promise

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/2), target 31 December 2026.

**Data**
- ✅ WebSocket prices for Binance and Coinbase in `watch --stream`
- 📋 The same feeds in `run`, `vault record` and the desk
  ([#383](https://github.com/iamsaquib8/stockwise/issues/383))
- 📋 Paged history in `vault pull`, so `--from` is honoured
- ✅ Exchange prefixes, a few company names and "did you mean" hints
- 📋 The real quote currency of every exchange, and wider symbol search
  ([#388](https://github.com/iamsaquib8/stockwise/issues/388),
  [#54](https://github.com/iamsaquib8/stockwise/issues/54))

**Backtests** ([#394](https://github.com/iamsaquib8/stockwise/issues/394))
- ✅ `--cpcv` tries nearby settings and reports that share (PBO) and the deflated Sharpe ratio
- ✅ Trailing and ATR stops for long positions
- 📋 Fills at the next bar's open, risk-based position sizing and short selling
- 📋 Intraday replay (`--resolution 1m`), and annualised ratios that follow the bar size and the
  market's calendar

**Orders** ([#382](https://github.com/iamsaquib8/stockwise/issues/382))
- ✅ Charges, slippage and breakeven price in the order preview
- ✅ Intraday charges for Indian orders with `--intraday`
- 📋 The same in the desk and `run`, and paper limit orders that fill later
- 📋 Session expiry and token renewal for the Indian brokers

**Output**
- ✅ Structured errors with `--json` ([#381](https://github.com/iamsaquib8/stockwise/issues/381),
  [#223](https://github.com/iamsaquib8/stockwise/issues/223))
- 📋 Source, time and warnings on every data command, as a footer and as `meta` in JSON
  ([#338](https://github.com/iamsaquib8/stockwise/issues/338))
- ✅ Real CSV columns for order events, cash in `order positions --csv`, and `vault export`
  following `--json` and `--csv`
- ✅ `statusbar --format tmux|waybar|sketchybar|starship` with the day's change
  ([#408](https://github.com/iamsaquib8/stockwise/issues/408))

**Install** ([#257](https://github.com/iamsaquib8/stockwise/issues/257))
- 📋 crates.io and `cargo binstall` ([#169](https://github.com/iamsaquib8/stockwise/issues/169)),
  Homebrew ([#233](https://github.com/iamsaquib8/stockwise/issues/233)),
  npm ([#228](https://github.com/iamsaquib8/stockwise/issues/228)),
  winget ([#234](https://github.com/iamsaquib8/stockwise/issues/234)),
  Scoop ([#236](https://github.com/iamsaquib8/stockwise/issues/236)),
  AUR ([#235](https://github.com/iamsaquib8/stockwise/issues/235)),
  nixpkgs and Termux ([#237](https://github.com/iamsaquib8/stockwise/issues/237)) and
  Docker Hub ([#271](https://github.com/iamsaquib8/stockwise/issues/271))
- 📋 The MCP registry ([#194](https://github.com/iamsaquib8/stockwise/issues/194)) and MCP
  directories ([#242](https://github.com/iamsaquib8/stockwise/issues/242))
- 📋 A demo recording in the README ([#23](https://github.com/iamsaquib8/stockwise/issues/23))

Done when: crypto prices stream over WebSocket, `vault pull --from` returns the whole range asked
for, every data command says where its numbers came from, and at least crates.io and Homebrew
install the release.

## 0.10: live trading and the 1.0 release candidate

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/4), target 31 January 2027. No new
features beyond this list.

- 📋 **Live order loop** for `run --live`: health check, risk gate, order reconciliation and the
  kill switch, on one venue first
- 📋 Every broker checked against a real account
  ([#269](https://github.com/iamsaquib8/stockwise/issues/269)); unchecked ones stay marked
  experimental
- 📋 WASM strategies with a fuel limit, or the option removed from the help text
- 📋 Regular runs of the AI tool-call test set against real models
  ([#255](https://github.com/iamsaquib8/stockwise/issues/255))
- 📋 Approve the proposed [stability policy](docs/stability.md) and close the gaps it lists, such as
  a schema version for `paper.db`
  ([#195](https://github.com/iamsaquib8/stockwise/issues/195)), and require CI before merge
  ([#171](https://github.com/iamsaquib8/stockwise/issues/171))

Done when: one venue completes a supervised live order from submit to reconciled fill, the kill
switch is shown to stop it, and the stability policy is published.

## 1.0: launch

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/3), target 28 February 2027.

- 📋 Show HN ([#199](https://github.com/iamsaquib8/stockwise/issues/199)), then Product Hunt
  ([#272](https://github.com/iamsaquib8/stockwise/issues/272)), measured with download counts and no
  telemetry ([#204](https://github.com/iamsaquib8/stockwise/issues/204))

Done when: two weeks pass on the release candidate with no open bug that loses data or misprices an
order.

## After 1.0

**Markets**
- 💡 Kraken, OKX, Bybit, Deribit and Hyperliquid
  ([#478](https://github.com/iamsaquib8/stockwise/issues/478))
- 💡 Forex and futures through OANDA, cTrader and Rithmic
  ([#479](https://github.com/iamsaquib8/stockwise/issues/479))
- 💡 Quotes from your own broker session
  ([#253](https://github.com/iamsaquib8/stockwise/issues/253)) and more brokers through OpenAlgo
  ([#270](https://github.com/iamsaquib8/stockwise/issues/270))

**Strategy and execution**
- 💡 Strategy composer and an optimiser that rejects overfit settings, building on `--cpcv`
  ([#480](https://github.com/iamsaquib8/stockwise/issues/480))
- 💡 Order-book queue simulation and market-making tools
  ([#481](https://github.com/iamsaquib8/stockwise/issues/481))
- 💡 Alerts for fills, risk blocks and unusual spreads
  ([#482](https://github.com/iamsaquib8/stockwise/issues/482))

**AI**
- 💡 Charts inside AI clients ([#483](https://github.com/iamsaquib8/stockwise/issues/483)) and live
  MCP resources with two-step human confirmation
  ([#485](https://github.com/iamsaquib8/stockwise/issues/485))
- 💡 An agent loop from idea to backtest to paper trading, never to live money
  ([#484](https://github.com/iamsaquib8/stockwise/issues/484)), and strategy-writing skills for
  coding agents ([#486](https://github.com/iamsaquib8/stockwise/issues/486))
- 💡 Local signal models with a training-cutoff guard
  ([#395](https://github.com/iamsaquib8/stockwise/issues/395),
  [#487](https://github.com/iamsaquib8/stockwise/issues/487)) and a local strategy assistant
  ([#401](https://github.com/iamsaquib8/stockwise/issues/401))

## Non-goals

- Tax filing, equity compensation, mutual funds, bonds, IPO tracking and retirement planning
- Holding customers' money or broker credentials: keys stay in your own OS keyring
- Trade tips, price targets or promised returns. Signals come from rules you choose and are
  educational (see [DISCLAIMER.md](DISCLAIMER.md))
- AI that places live orders by itself
- High-frequency or co-located trading
- Redistributing licensed market data
