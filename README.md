# StockWise

**Know if your trading idea beats doing nothing, before it costs you money.**

StockWise watches, backtests and paper-trades US and Indian shares in your terminal. One Rust program, on your computer, with no account and no API key.

[![CI](https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml/badge.svg)](https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

![The StockWise desk with live US and Indian share prices, a candle chart, then a backtest compared with buy and hold and the S&P 500](assets/demo.gif)

Live prices on 28 December 2026, with made-up holdings. Waiting for downloads is cut.

## Why StockWise

- **It tells you when you lose to holding.** A backtest is set against buy and hold, and US or Indian shares also against the S&P 500 or the Nifty 50. Dividends count for all of them except the Nifty 50. The example above lost to both, and says so.
- **It checks for luck.** Walk-forward, Monte Carlo and cross-validation help you see whether a good result came from the strategy or from trying many settings.
- **It counts the charges.** Indian orders include typical brokerage, STT, stamp duty, GST and depository charges, and show the price you need to break even.
- **It never adds rupees to dollars without a rate.** Each currency has its own total. The combined one shows the exchange rate and its age.
- **Your data stays with you.** Prices, holdings and paper trades are files on your computer. There is no telemetry.

## Your day in one page

`stockwise dashboard` opens a private page in your browser. It says how your holdings did today, which of them did it, what needs your attention, whether your paper account is within its limits, and whether your last backtest beat holding.

![The StockWise dashboard: the day's change with one bar for each holding, a list of what needs attention, the paper account's limits, and a strategy compared with holding](assets/dashboard.gif)

Only your computer can open the page, and it can only read. "Why" means which holding moved the total: StockWise reads no news and gives no advice.

## A result you can share

`stockwise backtest sma-cross --symbols AAPL --size 25% --report aapl.html` saves one HTML page with the curves, every trade, the costs and the settings to repeat it. It loads nothing from the internet.

![A backtest report: the strategy returned less than buy and hold and the S&P 500, with a chart of all three](assets/report.png)

## Install

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
```

Windows, packages, Docker and building from source with Rust 1.89 or newer are in the [install guide](docs/install.md).

Coming from 0.8? This is a different program, without the finance and tax features. [Read this first](docs/install.md#coming-from-08).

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
| Import your shares and trades from Groww, Zerodha or a CSV file | `stockwise holdings import`, `stockwise holdings trades` | [Commands](docs/commands.md#holdings) |
| See your day in one page | `stockwise dashboard` | [Commands](docs/commands.md#dashboard) |
| See what your shares earned, next to the Nifty 50 | `stockwise holdings returns` | [Returns](docs/returns.md) |
| See which trades would reach weights that you choose, and their charges | `stockwise holdings rebalance` | [Commands](docs/commands.md#what-it-takes-to-reach-your-weights) |
| Get one page a month: shares, paper strategies, index | `stockwise report` | [Commands](docs/commands.md#report) |
| Get alerts | `stockwise watch --stream --alert`, `stockwise alert check` | [Commands](docs/commands.md#alerts) |
| Backtest a strategy | `stockwise backtest` | [Backtesting](docs/backtesting.md) |
| See what your rule says today, and how good it has been | `stockwise signal check`, `stockwise signal list` | [Commands](docs/commands.md#signal) |
| Choose shares, ETFs or coins from your own list by your own rule | `stockwise screen check`, `stockwise screen score` | [Commands](docs/commands.md#screen) |
| See how your rule's signals turned out | `stockwise signal score` | [Commands](docs/commands.md#how-saved-signals-turned-out) |
| Write your own rules | a TOML file | [Rules](docs/backtesting.md#rules) |
| Compare several strategies | `stockwise backtest sma-cross breakout` | [Compare](docs/backtesting.md#compare-several-strategies) |
| See what you have tested | `stockwise tested` | [What you tested before](docs/backtesting.md#what-you-tested-before) |
| Test a basket | a `rebalance` file | [Baskets](docs/backtesting.md#baskets) |
| Place a paper order | `stockwise order buy`, `stockwise order sell` | [Paper trading](docs/paper.md) |
| Forward-test on paper | `stockwise run` | [Paper trading](docs/paper.md#run) |
| Pause a paper strategy, so that it only sells | `stockwise pause`, `stockwise resume` | [Paper trading](docs/paper.md#pause-a-strategy) |
| Check a paper run against its backtest | `stockwise compare` | [Paper trading](docs/paper.md#compare-run-with-its-backtest) |
| Test on your own prices | `stockwise vault import` | [Data](docs/data.md#your-own-prices) |
| Check an order from Zerodha's Kite CLI | `stockwise order check` | [Commands](docs/commands.md#check-a-kite-order-before-you-send-it) |
| Ask your AI app | `stockwise connect` | [AI apps](docs/ai.md) |
| Try orders in an Alpaca practice account | `stockwise order confirm` | [Practice orders](docs/brokers.md#your-alpaca-practice-account) |

## What it does not do yet

- It does not trade with real money. The only orders it can send to a broker go to an Alpaca practice account, and you confirm each one in a terminal.
- The broker connectors are unverified. That includes the one for the Alpaca practice account.
- Backtests can [sell short](docs/backtesting.md#selling-short). `run` cannot.
- The free price feeds can be late, wrong or unavailable. When one fails, `watch` shows the last price it saw with its age, and orders are refused.
- The full list is under [current limits](docs/backtesting.md#current-limits). Plans are in the [roadmap](ROADMAP.md).

## Safety

Paper trading is the default. Risk limits check every paper order; they reduce mistakes but do not prevent losses. An AI app that you connect can place paper orders, never real ones. StockWise is educational software, **not financial advice**, and is not a SEBI-registered investment adviser or research analyst. Read the [disclaimer](DISCLAIMER.md).

## Docs

[Quickstart](docs/quickstart.md) · [Install](docs/install.md) · [Commands](docs/commands.md) · [Data](docs/data.md) · [Paper trading](docs/paper.md) · [Methodology](docs/methodology.md) · [What stays stable](docs/stability.md) · [Troubleshooting](docs/troubleshooting.md) · [Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md)

If StockWise helped you test an idea, a star helps other people find it. Found a wrong number? Please [open an issue](https://github.com/iamsaquib8/stockwise/issues).

MIT licensed. See [LICENSE](LICENSE).

MCP registry ID, checked when publishing:

mcp-name: io.github.iamsaquib8/stockwise
