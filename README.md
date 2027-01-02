<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
    <img src="assets/banner-light.svg" width="880" alt="StockWise: know if your trading idea beats doing nothing. A chart of a real backtest, in which the idea made 8%, the S&P 500 72% and doing nothing 108%.">
  </picture>
</p>

# Watch, backtest and paper-trade US and Indian shares in your terminal

StockWise is one Rust program on your computer, with no account and no API key. It sets every idea against simply holding the share, and tells you when holding was better. In the chart above, a real backtest, it was.

[![CI](https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml/badge.svg)](https://github.com/iamsaquib8/stockwise/actions/workflows/ci.yml) [![Latest release](https://img.shields.io/github/v/release/iamsaquib8/stockwise?label=release)](https://github.com/iamsaquib8/stockwise/releases/latest) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**[Documentation](https://iamsaquib8.github.io/stockwise/)** · [Install](#install) · [First five minutes](#your-first-five-minutes) · [Coming next](#coming-next) · [Limits](#what-it-does-not-do-yet)

![A tour of the StockWise desk: prices of US and Indian shares, a search for a share, its candle chart with buys and sells marked, a live order book, and a paper order and its fill. Then a backtest that lost to buy and hold and to the S&P 500.](assets/demo.gif)

*Version 0.9.0 on Saturday, 2 January 2027. The share markets were closed, so the moving prices are those of coins. Holdings and trades are made up, and waiting for downloads is cut.*

## Install

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
```

Windows, `.deb`, `.rpm`, Docker, Nix and building from source with Rust 1.89 or newer are in the [install guide](docs/install.md). Coming from 0.8? This is a different program, without the finance and tax features. [Read this first](docs/install.md#coming-from-08).

## Your first five minutes

See prices. `RELIANCE.NS` is India, a bare ticker is a US listing:

```bash
stockwise watch AAPL MSFT RELIANCE.NS TCS.NS
```

Open the live desk. Press `q` to quit:

```bash
stockwise -w AAPL,NVDA,RELIANCE.NS
```

Test an idea, and save the result as one page:

```bash
stockwise backtest sma-cross --symbols AAPL --size 25% --report aapl.html
```

See what an order would cost, charge by charge. Nothing is placed:

```bash
stockwise order buy RELIANCE.NS 10 --dry-run
```

The [quickstart](docs/quickstart.md) goes on from here.

## It tells you when you lose to holding

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/report-dark.png">
  <img src="assets/report-light.png" alt="A backtest report. The strategy returned 8.34%, buy and hold 108.17% and the S&P 500 with dividends 71.63%. The report says that there is no proof of good timing.">
</picture>

The built-in `sma-cross` strategy on AAPL, from December 2021 to December 2026, with 25% of the account in each trade. Holding invests all of it, and the report says so.

- **Next to doing nothing.** Each backtest stands beside buy and hold, and US or Indian shares also beside the S&P 500 or the Nifty 50. Dividends count for all of them except the Nifty 50.
- **Checked for luck.** Walk-forward, Monte Carlo and cross-validation help you see whether a result came from the strategy or from trying many settings. `stockwise tested` remembers what you tried.
- **After charges.** Indian orders include typical brokerage, STT, stamp duty, GST and depository charges, and show the price you need to break even.
- **One page to keep or send.** `--report` saves the curves, every trade, the costs and the settings to repeat it. The page loads nothing from the internet.

How the numbers are made is in the [methodology](docs/methodology.md).

## Your day in one page

`stockwise dashboard` opens a private page in your browser: how your holdings did today, which of them did it, what needs your attention, and whether your paper account is within its limits.

![The StockWise dashboard: the day's change with one bar for each holding, a list of what needs attention, the paper account's limits, and a strategy compared with holding](assets/dashboard.gif)

Only your computer can open the page, and it can only read. It reads no news and gives no advice.

## What you can do

**Watch**

- Live prices in the [desk](docs/commands.md#tui), a [one-line status bar](docs/commands.md#statusbar) or a plain table: `stockwise watch`
- What your portfolio is worth. Rupees and dollars have their own totals, and a combined one shows its exchange rate: `stockwise watch --portfolio`
- [Alerts](docs/commands.md#alerts) on the screen, the desktop, Slack, Discord, Telegram or a webhook: `stockwise watch --stream --alert "AAPL > 350"`

**Test**

- Built-in strategies, or [your own rules](docs/backtesting.md#rules) in a small TOML file: `stockwise backtest`
- [Several strategies side by side](docs/backtesting.md#compare-several-strategies), [baskets](docs/backtesting.md#baskets), and [your own prices](docs/data.md#your-own-prices) from a CSV file
- What your rule says [today](docs/commands.md#signal), and how its earlier signals turned out: `stockwise signal check`, `stockwise signal score`

**Practise**

- [Paper orders](docs/paper.md) with typical charges and risk limits: `stockwise order buy`
- A strategy that [trades on paper](docs/paper.md#run) by itself: `stockwise run`. [Pause it](docs/paper.md#pause-a-strategy), or see [how far it is from its backtest](docs/paper.md#compare-run-with-its-backtest): `stockwise compare`
- [Practice orders at Alpaca](docs/brokers.md#your-alpaca-practice-account), each confirmed by you in a terminal: `stockwise order confirm`

**Look at your real shares**

- Import them from a [Groww, Zerodha or CSV file](docs/commands.md#holdings). No login: `stockwise holdings import`
- What they earned [next to the Nifty 50](docs/returns.md), after charges: `stockwise holdings returns`
- [One page a month](docs/commands.md#report) about your shares, your paper strategies and the index: `stockwise report`

**Ask your AI app**

- Claude, Cursor, VS Code and others can read prices, run backtests and place paper orders through the [MCP server](docs/ai.md): `stockwise connect`

Prices, holdings and paper trades are files on your computer. There is no telemetry.

## Coming next

These are **not in 0.9.0**. The first group is on `main` and works if you [build from source](docs/install.md#other-ways):

- **Screens.** Choose shares, ETFs or coins from your own list by your own rule, and see whether a high rank did better: [`screen check`, `screen score`](docs/commands.md#screen)
- **Company figures and dividends in rules**, such as `roe`, `revenue_growth` and `dividend_yield` ([rules](docs/backtesting.md#rules-on-company-figures))
- **A fuller dashboard**, with every holding, its price history, your own trades on it, your saved screens, and each paper strategy next to its index ([dashboard](docs/commands.md#dashboard))
- **More about your shares:** concentration and sectors with `holdings risk`, [income from dividends](docs/commands.md#passive-income--yield) with `holdings income`, and the trades that would reach [weights you choose](docs/commands.md#what-it-takes-to-reach-your-weights) with `holdings rebalance`
- **Orders you approve first.** `run --propose` puts paper orders in a [queue](docs/paper.md#semi-auto-approval-queue-run---propose) until you say yes
- **A desk with panes:** chart, order book, paper account and your saved signals [beside the list](docs/commands.md#panes), with [commands you type](docs/commands.md#commands-on-the-desk) and `?` for all keys. Panes have [the sizes you give them](docs/commands.md#sizes-and-what-the-desk-remembers), and the desk opens as you closed it
- **Watchlists you can edit** from the desk, the command line or an AI app ([`watchlist`](docs/commands.md#watchlist)), and [two of them side by side](docs/commands.md#two-lists-side-by-side) on the desk. Your holdings, paper positions, signals and newest screen are [lists of their own](docs/commands.md#lists-that-fill-themselves), and each symbol can have [a note of yours](docs/commands.md#notes-on-symbols)
- **Guards for breakouts**, as a choice: do not buy a price that ran far ahead, and leave a breakout that failed ([rules](docs/backtesting.md#breakouts-that-have-run-too-far))
- **Many settings in one test**, with a check for luck ([`backtest --grid`](docs/backtesting.md#parameter-grid-search---grid)), and **a pause around earnings days**

Planned for the desk: an overview, privacy mode and themes ([plan](https://github.com/iamsaquib8/stockwise/issues/733)).

Some features for Indian investors are experiments that only a special build has: [tax lots](docs/personal.md) and an [IPO tracker](docs/personal/ipo.md) today, and in review [mutual fund prices from AMFI](https://github.com/iamsaquib8/stockwise/pull/719). Longer plans are in the [roadmap](ROADMAP.md).

## What it does not do yet

- It does not trade with real money. The only orders it can send to a broker go to an Alpaca practice account, and you confirm each one in a terminal.
- The broker connectors are unverified. That includes the one for the Alpaca practice account.
- Backtests can [sell short](docs/backtesting.md#selling-short). `run` cannot.
- The free price feeds can be late, wrong or unavailable. When one fails, `watch` shows the last price it saw with its age, and orders are refused.
- The full list is under [current limits](docs/backtesting.md#current-limits).

## Safety

Paper trading is the default. Risk limits check every paper order; they reduce mistakes but do not prevent losses. An AI app that you connect can place paper orders, never real ones. StockWise is educational software, **not financial advice**, and is not a SEBI-registered investment adviser or research analyst. Read the [disclaimer](DISCLAIMER.md).

## Help and contributing

Everything is on the [documentation site](https://iamsaquib8.github.io/stockwise/), with search. Something does not work? See [troubleshooting](docs/troubleshooting.md). Found a wrong number? Please [open an issue](https://github.com/iamsaquib8/stockwise/issues). To change the code, start with [contributing](CONTRIBUTING.md) and the [architecture](docs/architecture.md).

If StockWise helped you test an idea, a star helps other people find it.

MIT licensed. See [LICENSE](LICENSE).

MCP registry ID, checked when publishing:

mcp-name: io.github.iamsaquib8/stockwise
