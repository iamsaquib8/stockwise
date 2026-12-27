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

The larger goals are collected in four issues:
[install anywhere](https://github.com/iamsaquib8/stockwise/issues/257),
[AI assistants](https://github.com/iamsaquib8/stockwise/issues/261),
[a stable 1.0](https://github.com/iamsaquib8/stockwise/issues/262) and
[the launch](https://github.com/iamsaquib8/stockwise/issues/281).

Legend: ✅ works · 🚧 being built · 📋 planned · 💡 maybe · 🔑 needs the maintainer's accounts.
Effort: S under a day, M a few days, L a week or more.

## What works today

- ✅ Quotes without a key for US and Indian shares, ETFs, indices and crypto: `watch`, `statusbar`
- ✅ A desk that lists every symbol, streams US share and crypto prices, says when a market is closed
  and never adds rupees to dollars. Why: share prices used to be polled only
- ✅ Your holdings' value and day's gain on the desk, in `watch --portfolio` and `statusbar`, in one
  currency ([#408](https://github.com/iamsaquib8/stockwise/issues/408)). Why: [ticker #180](https://github.com/achannarasappa/ticker/issues/180), [#9](https://github.com/achannarasappa/ticker/issues/9)
- ✅ Your real shares from Groww's holdings file, `holdings import`, and your dated trades from its order
  history, `holdings trades`
  ([#546](https://github.com/iamsaquib8/stockwise/issues/546), [#547](https://github.com/iamsaquib8/stockwise/issues/547))
- ✅ What your real shares earned after charges, next to the same money in a Nifty 50 fund on the same days:
  `holdings returns` ([#549](https://github.com/iamsaquib8/stockwise/issues/549))
- ✅ One page a month about real shares, each paper strategy and the index: `report`
  ([#550](https://github.com/iamsaquib8/stockwise/issues/550))
- ✅ Alerts while a command runs: prices, spread, order book, indicators, paper orders, risk limits, the
  kill switch and lost feeds, by desktop, webhook, Slack, Discord, Telegram or PagerDuty
  ([#482](https://github.com/iamsaquib8/stockwise/issues/482)). Why: [cointop #75](https://github.com/cointop-sh/cointop/issues/75), [openalgo #272](https://github.com/marketcalls/openalgo/issues/272)
- ✅ The source and time of prices in `watch`, `statusbar` and `backtest`. When a source fails, `watch` and
  `statusbar` show the last good price with its age; orders never use it ([#338](https://github.com/iamsaquib8/stockwise/issues/338)). Why: The loudest complaint every year is a source that breaks
- ✅ A local store of daily and one-minute bars and recorded ticks, with checksums. A range downloads
  once and only new bars are fetched. A [damaged file](docs/data.md#damaged-files) of downloaded bars is fetched
  again where the source still has them ([#278](https://github.com/iamsaquib8/stockwise/issues/278))
- ✅ Backtests on your own prices from a CSV file ([#514](https://github.com/iamsaquib8/stockwise/issues/514)). Why: The way out when a source breaks
- ✅ Official NSE daily prices, adjusted for splits and bonuses, and BSE daily prices as traded. Why: Libraries for this break often ([jugaad-data #81](https://github.com/jugaad-py/jugaad-data/issues/81))
- ✅ Backtests with next-open fills, exact decimals, costs, refused orders explained, and walk-forward,
  Monte Carlo and CPCV ([#394](https://github.com/iamsaquib8/stockwise/issues/394)). Why: Look-ahead and short history are the top trust questions
- ✅ Large orders cost more in a backtest and fill only a part of the volume, and the report says what did
  not fill ([#383](https://github.com/iamsaquib8/stockwise/issues/383)). Why: Fixed slippage flatters small shares and large accounts
- ✅ One setting for your broker's charges, Zerodha or Groww, the same in backtests, paper orders, the desk
  and the AI server, and the UK stamp duty ([#382](https://github.com/iamsaquib8/stockwise/issues/382), [#559](https://github.com/iamsaquib8/stockwise/issues/559)). Why: Charges eat small gains, say [bot builders](https://forum.kite.trade/discussion/16330/notes-from-building-a-kite-connect-intraday-bot-daily-login-static-ip-charge-math-paper-mode)
- ✅ Several strategies side by side in one backtest, each counted in the luck checks. Rules can look at
  another symbol, such as the market index, and sell after a number of bars ([#394](https://github.com/iamsaquib8/stockwise/issues/394))
- ✅ `signal check`: what your own rule says about each share today, next to its record
  ([#527](https://github.com/iamsaquib8/stockwise/issues/527)). Why: Rating tools do not show whether they were right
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
- ✅ Paper trading behind risk limits, with waiting limit orders and the cost before you order. For shares,
  the daily loss limit counts only what you lost today. Where the day's starting price is not known, it
  counts from the [least favourable](docs/methodology.md#todays-loss) of your cost, the last price seen
  before and the day's first price
- ✅ Paper orders and backtests in London and other listings whose currency only the price feed knows,
  with pence booked as pounds ([#388](https://github.com/iamsaquib8/stockwise/issues/388))
- ✅ Paper positions and waiting orders that follow a split or bonus issue
  ([#511](https://github.com/iamsaquib8/stockwise/issues/511))
- ✅ Common share names, and up to three matches for a name StockWise does not know. `watch`, `backtest` and
  `vault pull` let you choose one; `order` and `run` never guess ([#54](https://github.com/iamsaquib8/stockwise/issues/54)). Why: Our audit: `watch BTC` showed a US fund
- ✅ `order check`: Zerodha's charges for an order from Kite CLI before you send it, and whether it keeps to
  your order size limit and kill switch
- ✅ Your day in one page: `dashboard` says which holdings moved the total and what needs attention. Only
  your computer can open it
- ✅ An MCP server with 16 tools for AI apps: paper orders only. An app can test baskets
  ([#512](https://github.com/iamsaquib8/stockwise/issues/512)), compare several strategies in one backtest, with all of them
  counted in the luck checks, and see how far a paper run has drifted from its
  backtest, trade by trade
- ✅ Live prices, order books, running strategies and risk limits that an AI app can subscribe to
  ([#485](https://github.com/iamsaquib8/stockwise/issues/485))
- ✅ Orders for an Alpaca practice account that an AI app prepares and you confirm in a terminal
  ([#485](https://github.com/iamsaquib8/stockwise/issues/485)). Tested against an imitation only 🔑
- ✅ `--json` and `--csv` on the commands, with coded errors

What does not work yet is on one page:
[current limits](docs/backtesting.md#current-limits).

## Known gaps that need work

| | Gap | Effort |
|---|---|---|
| 📋 | **Adjust BSE prices and follow renamed shares** ([#278](https://github.com/iamsaquib8/stockwise/issues/278)). | M |
| 📋 | **Decide what paper trading does about size.** A backtest limits an order to a part of the day's volume; a paper order has no such limit ([#510](https://github.com/iamsaquib8/stockwise/issues/510)). | S |

## 0.9: install it, trust it, show it

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/2), the current work. The target of 31 December
2026 is being reviewed, because more was added.

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 🔑 | **Install it in one line.** Binaries, `install.sh`, Homebrew and crates.io give you this product. Today the downloads, the script and crates.io still give 0.8.2, the removed finance app, and Homebrew has no StockWise yet. | The first complaint in our audit; every tool with thousands of stars has it ([#169](https://github.com/iamsaquib8/stockwise/issues/169), [#233](https://github.com/iamsaquib8/stockwise/issues/233)) | M |
| ✅ | **See it before installing.** The README opens with a recording of the desk and a backtest, and shows a report. | `ticker` and `tickrs` open with one ([#23](https://github.com/iamsaquib8/stockwise/issues/23)) | S |
| 🚧 | **Check what you download.** Each file has a signed build record and lists the software inside it. Built; the next release has to prove it. | The old checksums could not show who built a file ([#174](https://github.com/iamsaquib8/stockwise/issues/174)) | S |
| 🔑 | **Read about the right product on GitHub.** The description, topics and preview image still sell the removed finance app. | The first thing a visitor sees ([#196](https://github.com/iamsaquib8/stockwise/issues/196)) | S |
| ✅ | **Import your holdings and dated trades from your broker's file**, Groww first, instead of typing them. | The most common feature we lacked. [Wealthfolio](https://github.com/wealthfolio/wealthfolio), [Ghostfolio](https://github.com/ghostfolio/ghostfolio) and [Sharesight](https://www.sharesight.com/pricing/) have it ([#546](https://github.com/iamsaquib8/stockwise/issues/546), [#547](https://github.com/iamsaquib8/stockwise/issues/547)) | M |
| ✅ | **See what your shares really earned, next to the same money in the Nifty 50.** | [futu_algo](https://github.com/billpwchan/futu_algo) asks whether your trades beat doing nothing, for Hong Kong and US shares; we found no such tool for India ([#549](https://github.com/iamsaquib8/stockwise/issues/549)) | M |
| ✅ | **Run a paper strategy once a day** with `run --once`, instead of leaving it on at the market's close. | A day that `run` missed was never traded ([#548](https://github.com/iamsaquib8/stockwise/issues/548)) | M |
| ✅ | **Read one page a month** on your holdings, your paper strategies and the index. | Good-looking backtests often fail later, as [888 strategies](https://quantpedia.com/quantopians-academic-paper-about-in-vs-out-of-sample-performance-of-trading-alg/) showed ([#550](https://github.com/iamsaquib8/stockwise/issues/550)) | M |
| ✅ | **Keep everything in a folder you choose**, and get a copy of the paper account before its format changes. | A clean account for a test needed a changed `HOME` ([#557](https://github.com/iamsaquib8/stockwise/issues/557), [#558](https://github.com/iamsaquib8/stockwise/issues/558)) | M |
| ✅ | **Test a long list of symbols from a file**, see how far loading is, and be told that a list chosen today flatters a backtest. | Lists of 50 or more shares were hard to type and silent while loading ([#560](https://github.com/iamsaquib8/stockwise/issues/560), [#561](https://github.com/iamsaquib8/stockwise/issues/561), [#562](https://github.com/iamsaquib8/stockwise/issues/562)) | S |

Done when: a clean machine goes from install to a shared report in five minutes using only the
README, and a person can import a Groww file and see what the shares earned next to the Nifty 50.

## 0.10: the tool a stock trader keeps open

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/4), target 31 January 2027.

**Your screen**

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 🚧 | **Keep working when Yahoo breaks.** A second source for daily US prices takes over. Built so far: prices name their source and time, and `watch` shows the last good price with its age. | The loudest complaint every year: [yfinance #1407](https://github.com/ranaroussi/yfinance/issues/1407), [ticker #247](https://github.com/achannarasappa/ticker/issues/247) ([#338](https://github.com/iamsaquib8/stockwise/issues/338)) | M |

**Strategies**

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 🚧 | **See what your rule says about each share, and how such signals turned out.** `signal check` works. Next: every signal is saved, and a score compares them with ordinary days. | Rating tools say buy or sell without showing whether they were right ([#527](https://github.com/iamsaquib8/stockwise/issues/527)) | L |
| 📋 | **Test on weekly or hourly bars, and strategies that sell short**, with a borrowing cost. | Still open from the original backtest request ([#394](https://github.com/iamsaquib8/stockwise/issues/394)) | L |

**AI**

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 🚧 | **Ask your AI app "is this strategy overfit?"** and get the computed answer. That works, and the [AI guide](docs/ai.md) lists which tools only read and which place paper orders. Next: a written score of how well a small local model uses the tools. | Unlabelled order tools worry users ([alpaca-mcp-server #127](https://github.com/alpacahq/alpaca-mcp-server/issues/127)) ([#255](https://github.com/iamsaquib8/stockwise/issues/255)) | S |
| 🚧 | **Let your AI app prepare an order for a practice account, and send it yourself.** You type a code in your own terminal. No real money, and off by default. Built for Alpaca. Next: the first order in a real practice account. | Unattended live trading was not asked for; safe, labelled order tools were ([#485](https://github.com/iamsaquib8/stockwise/issues/485)) | M |

Done when: a person can follow a portfolio, get an alert, and backtest and forward-test a
rebalanced basket of US or Indian shares with dividends, without writing code.

## 1.0: stable, and launched

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/3). There is no date
for 1.0 yet: more will be added, and there may be further 0.x releases after 0.10. The list so far:

- 📋 **Orders with real money, on one broker first**, after people have used the Alpaca practice account and
  the `run` loop has traded there. Today no command trades with real money. The loop has to check itself
  against the broker, survive a restart and stop on the kill switch
  ([#515](https://github.com/iamsaquib8/stockwise/issues/515)). Other brokers stay marked experimental
  until tested with a real account 🔑
  ([#269](https://github.com/iamsaquib8/stockwise/issues/269))
- 📋 A [stability policy](docs/stability.md) for commands, files and output
  ([#195](https://github.com/iamsaquib8/stockwise/issues/195)). The rule for the oldest Rust version
  that builds StockWise is written down ✅ ([#176](https://github.com/iamsaquib8/stockwise/issues/176))
- 🔑 Launch: Show HN ([#199](https://github.com/iamsaquib8/stockwise/issues/199)), Product Hunt
  ([#272](https://github.com/iamsaquib8/stockwise/issues/272)), the MCP registry
  ([#194](https://github.com/iamsaquib8/stockwise/issues/194)) and directories
  ([#242](https://github.com/iamsaquib8/stockwise/issues/242)), and a Discussions space
  ([#197](https://github.com/iamsaquib8/stockwise/issues/197)). `ticker` gained 1,246 stars on the
  day of its Hacker News post; other launches got almost none, so the product comes first.
- 🔑 More packages: winget, Scoop, AUR, npm, Docker Hub, nixpkgs, Termux
  ([#257](https://github.com/iamsaquib8/stockwise/issues/257))

Done when, among other things, two weeks pass on the release candidate with no open bug that loses
data or misprices an order.

## Maybe later

- 💡 NSE option chain, read-only. One tool for it has 681 stars, but it breaks often
  ([#517](https://github.com/iamsaquib8/stockwise/issues/517)).
- 💡 Quotes from your own broker login ([#253](https://github.com/iamsaquib8/stockwise/issues/253)),
  also from your own OpenAlgo server, which only `venue test openalgo` reads so far
  ([#270](https://github.com/iamsaquib8/stockwise/issues/270))
- 💡 Company fundamentals in rules and on the desk ([#518](https://github.com/iamsaquib8/stockwise/issues/518))
- 💡 A search for good settings that counts every try in the luck checks, and building a strategy on the
  desk ([#480](https://github.com/iamsaquib8/stockwise/issues/480))
- 💡 Charts inside AI apps ([#483](https://github.com/iamsaquib8/stockwise/issues/483)) and an agent
  loop that ends in paper trading, never live money
  ([#484](https://github.com/iamsaquib8/stockwise/issues/484))

## Moved down, because we found little demand

- More crypto exchanges ([#478](https://github.com/iamsaquib8/stockwise/issues/478)), forex and
  futures venues ([#479](https://github.com/iamsaquib8/stockwise/issues/479)): stocks come first.
- Order-book queue simulation and market making
  ([#481](https://github.com/iamsaquib8/stockwise/issues/481)).
- WASM strategy plugins: rules in a file come first.
- A bundled language model ([#487](https://github.com/iamsaquib8/stockwise/issues/487)): people bring
  their own AI app. Local signal models ([#395](https://github.com/iamsaquib8/stockwise/issues/395))
  are not planned.
- More overfitting statistics: the three checks we have are enough.

## Non-goals

- Tax filing, equity compensation, mutual funds, bonds, IPO tracking and retirement planning
- Holding customers' money or broker credentials: keys stay in your own OS keyring
- Trade tips, price targets or promised returns. Signals come from rules you choose and are
  educational (see [DISCLAIMER.md](DISCLAIMER.md))
- AI that sends orders to a broker by itself
- High-frequency or co-located trading
- Redistributing licensed market data
