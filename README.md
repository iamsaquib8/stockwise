# StockWise

[![CI](https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml/badge.svg)](https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Watch, backtest and paper-trade US and Indian shares in your terminal: it runs on your computer, with no account and no API key.

The desk (`stockwise --config lots.toml -w AAPL,MSFT,...`, where `lots.toml` lists two sample holdings):

```text
 StockWise v0.9 │ [1] Watch [2] Chart [3] Book [4] Exec │ PAPER  USD │ 16:11:05Z
┌ Watchlist Summary ───────────────────────────────────────────────────────────────────────┐
│ Group: watch │ Sort: CHG% │ 8 symbols                                                    │
│ INR 61750.00  P&L +1750.00                                                               │
│ USD 3414.90  P&L +1614.90                                                                │
│ All ≈ USD 4080.45  P&L +1633.76  (USDINR=X 92.78, 1h old)                                │
└──────────────────────────────────────────────────────────────────────────────────────────┘
┌ Watchlist — watch ───────────────────────────────────────────────────────────────────────┐
│  SYMBOL                STATE             LAST CCY     CHG%     QTY       VALUE      U.PNL│
│  TCS.NS                ○ closed       2533.00 INR   +0.77%       —           —          —│
│  RELIANCE.NS           ○ closed       1235.00 INR   -0.04%      50    61750.00   +1750.00│
│▸ AAPL                  ● live          341.49 USD   -0.15%      10     3414.90   +1614.90│
│  MSFT                  ● live          457.59 USD   -0.26%       —           —          —│
│  HDFCBANK.NS           ○ closed        864.70 INR   -0.43%       —           —          —│
│  SPY                   ● live          726.81 USD   -0.64%       —           —          —│
│  ^NSEI                 ○ closed      25562.60 INR   -0.65%       —           —          —│
│  NVDA                  ● live          135.34 USD   -4.31%       —           —          —│
│                                                                                          │
│                                                                                          │
└ AAPL: streamed live ─────────────────────────────────────────────────────────────────────┘
 1-4 Tabs  Tab Group  j/k Move  s Sort  o Order  ! Halt  r Refresh  q Quit
```

A backtest, next to simply holding the share and the index (`stockwise backtest sma-cross --symbols AAPL --size 25%`). This strategy lost to both (chart and note left out):

```text
Backtest: sma-cross on AAPL (1253 bars)
  Period       : 2021-12-23 to 2026-12-21
  Initial Cash : 100,000.00 USD
  Final Equity : 108,064.47 USD
  Return       : 8.06%
  Max Drawdown : 8.08%
  Sharpe       : 0.355
  Sortino      : 0.524
  PSR          : 0.786
  Trades       : 23 closed, 9 at a profit; fees 0.00 USD
  Invested     : 57% of the time, 14.9% of the account on average

                       RETURN   MAX DRAWDOWN         FINAL VALUE
  This strategy         8.06%          8.08%          108,064.47
  Buy and hold         94.33%         33.42%          194,328.94
  S&P 500              56.23%         25.43%          156,233.48
  Behind buy and hold by 86.3 points, behind the S&P 500 by 48.2 points.
```

These are real runs from 22 December 2026. Your numbers will differ.

## Install

Build from source with Rust 1.97 or newer:

```bash
git clone https://github.com/iamsaquib8/stockwise
cd stockwise
cargo install --path . --locked
```

The install script installs the latest release:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
```

StockWise 0.9 is not released yet: the latest release, 0.8.2, is the older finance app, not the one described here.

## Try it

```bash
stockwise watch AAPL MSFT RELIANCE.NS TCS.NS
stockwise -w AAPL,NVDA,RELIANCE.NS
stockwise backtest sma-cross --symbols AAPL --size 25% --report aapl.html
stockwise order buy RELIANCE.NS 10 --dry-run
stockwise watch AAPL --stream --alert "AAPL > 350"
```

1. Prices and the day's change.
2. The live desk. Press `q` to quit.
3. A backtest, saved as one HTML page.
4. What an order would cost, charge by charge. Nothing is placed.
5. A notice when the price crosses your level, while the command runs.

`RELIANCE.NS` or `NSE:RELIANCE` is India. A bare ticker is a US listing.

## What you can do

| Task | Command or place | Guide |
|---|---|---|
| Watch prices | `stockwise watch`, the desk, `stockwise statusbar` | [Commands](docs/commands.md) |
| See your portfolio's value | `stockwise watch --portfolio` | [Commands](docs/commands.md#watch) |
| Get price alerts | `stockwise watch --stream --alert` | [Commands](docs/commands.md#alerts) |
| Backtest a strategy | `stockwise backtest` | [Backtesting](docs/backtesting.md) |
| Write your own rules | a TOML file | [Rules](docs/backtesting.md#rules) |
| Test a basket | a `rebalance` file | [Baskets](docs/backtesting.md#baskets) |
| Forward-test on paper | `stockwise run` | [Paper trading](docs/paper.md#run) |
| Use Indian exchange files | `stockwise vault pull --source nse` | [Data](docs/data.md#official-indian-prices) |
| Ask your AI app | `stockwise connect` | [AI apps](docs/ai.md) |

## What it does not do yet

- It does not place real orders.
- The broker connectors are unverified.
- Backtests do not sell short.
- Paper orders cannot be placed for London, Paris, Amsterdam, Stockholm, Swiss or Singapore listings.
- The free price feeds can be late, wrong or unavailable.
- The full list is under [current limits](docs/backtesting.md#current-limits). Plans are in the [roadmap](ROADMAP.md).

## Safety

Paper trading is the default. Risk limits check every paper order; they reduce mistakes but do not prevent losses. StockWise is educational software, **not financial advice**, and is not a SEBI-registered investment adviser or research analyst. Read the [disclaimer](DISCLAIMER.md).

## Docs

[Quickstart](docs/quickstart.md) · [Install](docs/install.md) · [Commands](docs/commands.md) · [Data](docs/data.md) · [Paper trading](docs/paper.md) · [Methodology](docs/methodology.md) · [Troubleshooting](docs/troubleshooting.md) · [Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md)

MIT licensed. See [LICENSE](LICENSE).

MCP registry ID, checked when publishing:

mcp-name: io.github.iamsaquib8/stockwise
