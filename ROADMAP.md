# Roadmap

StockWise is a local trading tool for the stock market: live prices, saved history, honest
backtests, paper trading and an AI server in one Rust binary, with no account and no API key. US and
Indian shares, ETFs and indices come first. Crypto works too, but gets nothing new before 1.0.

This page lists what people will be able to do, in the order we build it, and why. The order comes
from what users of similar tools ask for, praise and leave over
([terminal tools and India](docs/superpowers/research/2026-12-22-demand-terminal-and-india.md),
[backtesters and AI](docs/superpowers/research/2026-12-22-demand-engines-and-ai.md),
[our own first-use audit](docs/superpowers/research/2026-12-22-first-use-audit.md)).

A release ships when its "done when" list is true; dates are aims. Have an opinion? Open a
[Discussion](https://github.com/iamsaquib8/stockwise/discussions) or upvote an
[issue](https://github.com/iamsaquib8/stockwise/issues).

Legend: ✅ works · 🚧 being built · 📋 planned · 💡 maybe · 🔑 needs the maintainer's accounts.
Effort: S under a day, M a few days, L a week or more.

## What works today

- ✅ Quotes without a key for US and Indian shares, ETFs, indices and crypto: `watch`, `statusbar`
- ✅ A desk that lists every symbol, streams US share and crypto prices, says when a market is closed
  and never adds rupees to dollars ([#383](https://github.com/iamsaquib8/stockwise/issues/383)). Why: share prices used to be polled only
- ✅ Your holdings' value and day's gain on the desk, in `watch --portfolio` and `statusbar`, in one
  currency ([#408](https://github.com/iamsaquib8/stockwise/issues/408)). Why: [ticker #180](https://github.com/achannarasappa/ticker/issues/180), [#9](https://github.com/achannarasappa/ticker/issues/9)
- ✅ What your real shares earned after charges, next to the same money in a Nifty 50 fund on the same days:
  `holdings returns` ([#549](https://github.com/iamsaquib8/stockwise/issues/549))
- ✅ One page a month about real shares, each paper strategy and the index: `report`
  ([#550](https://github.com/iamsaquib8/stockwise/issues/550))
- ✅ Alerts while a command runs: prices, spread, order book, indicators, paper orders, risk limits and lost
  feeds, by desktop, webhook, Slack, Discord, Telegram or PagerDuty
  ([#482](https://github.com/iamsaquib8/stockwise/issues/482)). Why: [cointop #75](https://github.com/cointop-sh/cointop/issues/75), [openalgo #272](https://github.com/marketcalls/openalgo/issues/272)
- ✅ A local store of daily and one-minute bars and recorded ticks, with checksums. A range downloads
  once and only new bars are fetched
- ✅ Backtests on your own prices from a CSV file ([#514](https://github.com/iamsaquib8/stockwise/issues/514)). Why: The way out when a source breaks
- ✅ Official NSE daily prices, adjusted for splits and bonuses, and BSE daily prices as traded. Why: Libraries for this break often ([jugaad-data #81](https://github.com/jugaad-py/jugaad-data/issues/81))
- ✅ Backtests with next-open fills, exact decimals, costs, refused orders explained, and walk-forward,
  Monte Carlo and CPCV ([#394](https://github.com/iamsaquib8/stockwise/issues/394)). Why: Look-ahead and short history are the top trust questions
- ✅ Large orders cost more in a backtest and fill only a part of the volume, and the report says what did
  not fill ([#383](https://github.com/iamsaquib8/stockwise/issues/383)). Why: Fixed slippage flatters small shares and large accounts
- ✅ A comparison with buy and hold and the S&P 500 or Nifty 50, and a one-page report. Why: Asked for in [NautilusTrader](https://github.com/nautechsystems/nautilus_trader/issues/4229) and [TradingAgents](https://github.com/TauricResearch/TradingAgents/issues/628). The report: Reporting is the top request in [bt](https://github.com/pmorissette/bt/issues/235)
- ✅ Dividends in backtests, as cash on the ex-date ([#394](https://github.com/iamsaquib8/stockwise/issues/394)). Why: [vectorbt #243](https://github.com/polakowo/vectorbt/issues/243), [Lean #10284](https://github.com/QuantConnect/Lean/issues/10284)
- ✅ Your own rules in one file, position sizes, and baskets with rebalancing
  ([#480](https://github.com/iamsaquib8/stockwise/issues/480)). Why: Three fixed strategies are too few. Baskets: Top request of [backtesting.py](https://github.com/kernc/backtesting.py/issues/20) since 2019; 0.8.2 could do it
- ✅ `run`: forward-test on the same finished bars and with the same orders as the backtest, also when the
  cash is short ([#510](https://github.com/iamsaquib8/stockwise/issues/510)); it survives a restart
- ✅ `compare`: how far `run` has drifted from its backtest, trade by trade
  ([#513](https://github.com/iamsaquib8/stockwise/issues/513)). Why: Asked for in [freqtrade](https://github.com/freqtrade/freqtrade/issues/7190)
- ✅ `run --once`: the computer starts a paper strategy once a day, and nothing has to stay open
  ([#548](https://github.com/iamsaquib8/stockwise/issues/548))
- ✅ Paper trading behind risk limits, with waiting limit orders and the cost before you order
- ✅ Paper orders and backtests in London and other listings whose currency only the price feed knows,
  with pence booked as pounds ([#388](https://github.com/iamsaquib8/stockwise/issues/388))
- ✅ Paper positions and waiting orders that follow a split or bonus issue
  ([#511](https://github.com/iamsaquib8/stockwise/issues/511))
- ✅ An MCP server with 16 tools for AI apps: paper orders only
- ✅ Live prices, order books, running strategies and risk limits that an AI app can subscribe to
  ([#485](https://github.com/iamsaquib8/stockwise/issues/485))
- ✅ `--json` and `--csv` on the commands, with coded errors

What does not work yet is on one page:
[current limits](docs/backtesting.md#current-limits).

## Known gaps that need work

| | Gap | Effort |
|---|---|---|
| 📋 | **Count the daily loss from the day's start**, not from the purchase price. | S |
| 📋 | **Adjust BSE prices and follow renamed shares.** | M |

## 0.9: install it, trust it, show it

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/2), the current work, target 31 December 2026.

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 🔑 | **Install it in one line.** Binaries, `install.sh`, Homebrew and crates.io give you this product. Today every channel still gives 0.8.2, the removed finance app. | The first complaint in our audit; every tool with thousands of stars has it ([#169](https://github.com/iamsaquib8/stockwise/issues/169), [#233](https://github.com/iamsaquib8/stockwise/issues/233)) | M |
| 📋 | **See it before installing.** A short recording of the desk and one backtest report. The README has text screenshots only. | `ticker` and `tickrs` open with one ([#23](https://github.com/iamsaquib8/stockwise/issues/23)) | S |

Done when: a clean machine goes from install to a shared report in five minutes using only the
README.

## 0.10: the tool a stock trader keeps open

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/4), target 31 January 2027.

**Your screen**

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 📋 | **Keep working when Yahoo breaks.** A second source, the last good price with its age, and the source named on every number. | The loudest complaint every year: [yfinance #1407](https://github.com/ranaroussi/yfinance/issues/1407), [ticker #247](https://github.com/achannarasappa/ticker/issues/247) ([#338](https://github.com/iamsaquib8/stockwise/issues/338)) | M |
| 📋 | **Type a name, get the right share.** `watch` knows `TCS` and `NIFTY` and notes what `BTC` means. Orders and other commands should resolve or ask too. | Our audit: `watch BTC` shows a US fund ([#388](https://github.com/iamsaquib8/stockwise/issues/388), [#54](https://github.com/iamsaquib8/stockwise/issues/54)) | S |

**India**

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 📋 | **See what a trade really costs** with your broker's charges, in backtest, paper and the ticket. | Charges eat small gains, say [bot builders](https://forum.kite.trade/discussion/16330/notes-from-building-a-kite-connect-intraday-bot-daily-login-static-ip-charge-math-paper-mode) ([#382](https://github.com/iamsaquib8/stockwise/issues/382)) | S |

**AI**

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 📋 | **Ask your AI app "is this strategy overfit?"** and get the computed answer, from a copy-paste setup in the README that lists which tools only read and which place paper orders. | Unlabelled order tools worry users ([alpaca-mcp-server #127](https://github.com/alpacahq/alpaca-mcp-server/issues/127)) ([#255](https://github.com/iamsaquib8/stockwise/issues/255), [#486](https://github.com/iamsaquib8/stockwise/issues/486)) | S |

Done when: a person can follow a portfolio, get an alert, and backtest and forward-test a
rebalanced basket of US or Indian shares with dividends, without writing code.

## 1.0: stable, and launched

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/3). There is no date
for 1.0 yet: more will be added, and there may be further 0.x releases after 0.10. The list so far:

- 📋 **Live orders, on one broker first**, after the same loop has run against a mock venue and the
  broker's paper account: it checks itself against the broker, survives a restart and stops on the
  kill switch. Other brokers stay marked experimental until tested with a real account 🔑
  ([#269](https://github.com/iamsaquib8/stockwise/issues/269))
- 📋 A [stability policy](docs/stability.md) for commands, files and output
  ([#195](https://github.com/iamsaquib8/stockwise/issues/195)), signed releases
  ([#174](https://github.com/iamsaquib8/stockwise/issues/174))
- 🔑 Launch: Show HN ([#199](https://github.com/iamsaquib8/stockwise/issues/199)), Product Hunt
  ([#272](https://github.com/iamsaquib8/stockwise/issues/272)), MCP directories
  ([#242](https://github.com/iamsaquib8/stockwise/issues/242)), and a Discussions space
  ([#197](https://github.com/iamsaquib8/stockwise/issues/197)). `ticker` gained 1,246 stars on the
  day of its Hacker News post; other launches got almost none, so the product comes first.
- 🔑 More packages: winget, Scoop, AUR, npm, Docker Hub, nixpkgs, Termux
  ([#257](https://github.com/iamsaquib8/stockwise/issues/257))

Done when, among other things, two weeks pass on the release candidate with no open bug that loses
data or misprices an order.

## Maybe later

- 💡 NSE option chain, read-only. One tool for it has 681 stars, but it breaks often.
- 💡 Quotes from your own broker login ([#253](https://github.com/iamsaquib8/stockwise/issues/253)),
  also from your own OpenAlgo server, which only `venue test openalgo` reads so far
  ([#270](https://github.com/iamsaquib8/stockwise/issues/270))
- 💡 Company fundamentals in rules and on the desk
- 💡 Charts inside AI apps ([#483](https://github.com/iamsaquib8/stockwise/issues/483)) and an agent
  loop that ends in paper trading, never live money
  ([#484](https://github.com/iamsaquib8/stockwise/issues/484))

## Moved down, because we found little demand

- More crypto exchanges ([#478](https://github.com/iamsaquib8/stockwise/issues/478)), forex and
  futures venues ([#479](https://github.com/iamsaquib8/stockwise/issues/479)): stocks come first.
- Order-book queue simulation and market making
  ([#481](https://github.com/iamsaquib8/stockwise/issues/481)).
- WASM strategy plugins: rules in a file come first. The unused option leaves the help text.
- Local signal models and a bundled language model
  ([#395](https://github.com/iamsaquib8/stockwise/issues/395),
  [#401](https://github.com/iamsaquib8/stockwise/issues/401),
  [#487](https://github.com/iamsaquib8/stockwise/issues/487)): people bring their own AI app.
- More overfitting statistics: the three checks we have are enough.

## Non-goals

- Tax filing, equity compensation, mutual funds, bonds, IPO tracking and retirement planning
- Holding customers' money or broker credentials: keys stay in your own OS keyring
- Trade tips, price targets or promised returns. Signals come from rules you choose and are
  educational (see [DISCLAIMER.md](DISCLAIMER.md))
- AI that places live orders by itself
- High-frequency or co-located trading
- Redistributing licensed market data
