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

What is still open is in three milestones: [0.9](https://github.com/iamsaquib8/stockwise/milestone/2),
[0.10](https://github.com/iamsaquib8/stockwise/milestone/4) and
[1.0](https://github.com/iamsaquib8/stockwise/milestone/3). The packages are collected in one issue,
[install anywhere](https://github.com/iamsaquib8/stockwise/issues/257).

Legend: ✅ works · 🚧 being built · 📋 planned · 💡 maybe · 🔑 needs the maintainer's accounts.
Effort: S under a day, M a few days, L a week or more.

## What works today

- ✅ Quotes without a key for US and Indian shares, ETFs, indices and crypto: `watch`, `statusbar`
- ✅ A desk that lists every symbol, streams US share and crypto prices, says when a market is closed
  and never adds rupees to dollars. Why: share prices used to be polled only
- ✅ Your holdings' value and day's gain on the desk, in `watch --portfolio` and `statusbar`, in one
  currency ([#408](https://github.com/iamsaquib8/stockwise/issues/408)). Why: [ticker #180](https://github.com/achannarasappa/ticker/issues/180), [#9](https://github.com/achannarasappa/ticker/issues/9)
- ✅ Your real shares and dated trades from the files of Groww or Zerodha, or from a CSV file of another broker:
  `holdings import`, `holdings trades`
  ([#546](https://github.com/iamsaquib8/stockwise/issues/546), [#547](https://github.com/iamsaquib8/stockwise/issues/547), [#591](https://github.com/iamsaquib8/stockwise/issues/591), [#611](https://github.com/iamsaquib8/stockwise/issues/611))
- ✅ What your real shares earned after charges, next to the same money in a Nifty 50 fund on the same days:
  `holdings returns` ([#549](https://github.com/iamsaquib8/stockwise/issues/549)), also from a day you choose ([#625](https://github.com/iamsaquib8/stockwise/issues/625))
- ✅ One page a month about real shares, each paper strategy and the index: `report`
  ([#550](https://github.com/iamsaquib8/stockwise/issues/550))
- ✅ Indian prices and holdings from your own OpenAlgo server, when you turn it on. Not tested against a real server
  ([#253](https://github.com/iamsaquib8/stockwise/issues/253), [#270](https://github.com/iamsaquib8/stockwise/issues/270))
- ✅ Alerts while a command runs: prices, spread, order book, indicators, paper orders, risk limits, the
  kill switch and lost feeds, by desktop, webhook, Slack, Discord, Telegram or PagerDuty
  ([#482](https://github.com/iamsaquib8/stockwise/issues/482)). Why: [cointop #75](https://github.com/cointop-sh/cointop/issues/75), [openalgo #272](https://github.com/marketcalls/openalgo/issues/272)
- ✅ The source and time of prices in `watch`, `statusbar` and `backtest`. When a source fails, `watch` and
  `statusbar` show the last good price with its age; orders never use it. `backtest` and `signal check` can take
  daily US prices from Massive with your own key, which is not tried with a real key yet ([#338](https://github.com/iamsaquib8/stockwise/issues/338)). Why: The loudest complaint every year is a source that breaks
- ✅ A local store of daily and one-minute bars and recorded ticks, with checksums. A range downloads
  once and only new bars are fetched. A [damaged file](docs/data.md#damaged-files) of downloaded bars is fetched
  again where the source still has them ([#278](https://github.com/iamsaquib8/stockwise/issues/278))
- ✅ Backtests on your own prices from a CSV file ([#514](https://github.com/iamsaquib8/stockwise/issues/514)). Why: The way out when a source breaks
- ✅ Backtests with next-open fills, exact decimals, costs, refused orders explained, and walk-forward,
  Monte Carlo and CPCV ([#394](https://github.com/iamsaquib8/stockwise/issues/394)). Why: Look-ahead and short history are the top trust questions
- ✅ Large orders cost more in a backtest and fill only a part of the volume, and the report says what did
  not fill ([#383](https://github.com/iamsaquib8/stockwise/issues/383)). Why: Fixed slippage flatters small shares and large accounts
- ✅ One setting for your broker's charges, Zerodha or Groww, the same in backtests, paper orders, the desk
  and the AI server, and the UK stamp duty ([#382](https://github.com/iamsaquib8/stockwise/issues/382), [#559](https://github.com/iamsaquib8/stockwise/issues/559)). Why: Charges eat small gains, say [bot builders](https://forum.kite.trade/discussion/16330/notes-from-building-a-kite-connect-intraday-bot-daily-login-static-ip-charge-math-paper-mode)
- ✅ Several strategies side by side in one backtest, each counted in the luck checks. Rules can look at
  another symbol, such as the market index, and sell after a number of bars ([#394](https://github.com/iamsaquib8/stockwise/issues/394))
- ✅ Tests on bars from 5 minutes to a week, and backtests of strategies that sell short, with the cost of borrowing. `run`
  does not sell short ([#394](https://github.com/iamsaquib8/stockwise/issues/394))
- ✅ Rules on daily bars that also look at weekly values, at earlier bars, and at a stop and a target; a wait after a sale
  and a largest number of shares ([#627](https://github.com/iamsaquib8/stockwise/issues/627), [#628](https://github.com/iamsaquib8/stockwise/issues/628), [#629](https://github.com/iamsaquib8/stockwise/issues/629), [#630](https://github.com/iamsaquib8/stockwise/issues/630), [#635](https://github.com/iamsaquib8/stockwise/issues/635))
- ✅ What you tested before: `tested` lists your backtests, so that one good result among many is seen as that
  ([#616](https://github.com/iamsaquib8/stockwise/issues/616))
- ✅ `signal check`: what your own rule says about each share today, next to its record. Signals are saved, but not those
  from Massive prices, with `--from` or with `--no-log`. `signal score` compares them with ordinary days ([#527](https://github.com/iamsaquib8/stockwise/issues/527)). Why: Rating tools do not show whether they were right
- ✅ A comparison with buy and hold and the S&P 500 or Nifty 50, and a one-page report. Why: Asked for in [NautilusTrader](https://github.com/nautechsystems/nautilus_trader/issues/4229) and [TradingAgents](https://github.com/TauricResearch/TradingAgents/issues/628). The report: Reporting is the top request in [bt](https://github.com/pmorissette/bt/issues/235)
- ✅ Dividends in backtests, as cash on the ex-date ([#394](https://github.com/iamsaquib8/stockwise/issues/394)). Why: [vectorbt #243](https://github.com/polakowo/vectorbt/issues/243), [Lean #10284](https://github.com/QuantConnect/Lean/issues/10284)
- ✅ Your own rules in one file, position sizes, and baskets with rebalancing
  ([#480](https://github.com/iamsaquib8/stockwise/issues/480)). Why: Three fixed strategies are too few. Baskets: Top request of [backtesting.py](https://github.com/kernc/backtesting.py/issues/20) since 2019; 0.8.2 could do it
- ✅ `run`: forward-test on the same finished bars and with the same orders as the backtest, also when the
  cash is short ([#510](https://github.com/iamsaquib8/stockwise/issues/510)); it survives a restart
- ✅ `compare`: how far `run` has drifted from its backtest, trade by trade
  ([#513](https://github.com/iamsaquib8/stockwise/issues/513)). Why: Asked for in [freqtrade](https://github.com/freqtrade/freqtrade/issues/7190)
- ✅ `run --once`: the computer starts a paper strategy once a day, and nothing has to stay open
  ([#548](https://github.com/iamsaquib8/stockwise/issues/548)). `run --status` says whether a strategy is up to date ([#593](https://github.com/iamsaquib8/stockwise/issues/593))
- ✅ `run` knows the holidays and weekend sessions of NSE, BSE and NYSE, and you can add days of your own
  ([#620](https://github.com/iamsaquib8/stockwise/issues/620))
- ✅ A pause for one paper strategy, a limit on its losses since its best day, and an account of its own
  ([#631](https://github.com/iamsaquib8/stockwise/issues/631), [#632](https://github.com/iamsaquib8/stockwise/issues/632), [#633](https://github.com/iamsaquib8/stockwise/issues/633))
- ✅ Paper trading behind risk limits, with waiting limit and stop orders ([#637](https://github.com/iamsaquib8/stockwise/issues/637)), a note on why you
  ordered ([#621](https://github.com/iamsaquib8/stockwise/issues/621)), and the cost before you order, which grows with its size ([#510](https://github.com/iamsaquib8/stockwise/issues/510)). For shares,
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
- ✅ An MCP server with 25 tools for AI apps: paper orders only, or [only reading](docs/ai.md#reading-only). An app can test baskets
  ([#512](https://github.com/iamsaquib8/stockwise/issues/512)), compare several strategies in one backtest, with all of them
  counted in the luck checks, see how far a paper run has drifted from its
  backtest, trade by trade, find a symbol ([#617](https://github.com/iamsaquib8/stockwise/issues/617)), and test a rule that you wrote in the
  chat ([#612](https://github.com/iamsaquib8/stockwise/issues/612))
- ✅ Your real shares, trades and returns for your AI app, off until you allow it. It can only read them
  ([#615](https://github.com/iamsaquib8/stockwise/issues/615))
- ✅ A check of how well a local AI model uses the tools, with a
  [written score](crates/stockwise-mcp/evals/scores.md) ([#255](https://github.com/iamsaquib8/stockwise/issues/255))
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
| 📋 | **Official NSE and BSE prices.** Built, with splits, bonuses and renamed shares, but off since 0.9.0 until the exchanges' terms are clear ([#278](https://github.com/iamsaquib8/stockwise/issues/278)). | S |

## 0.9: install it, trust it, show it

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/2), the current work. The features first planned for 0.10
are in 0.9 too. Paper-account dividends moved to 0.10 ([#705](https://github.com/iamsaquib8/stockwise/issues/705)). What else is left
needs the maintainer's accounts or the release itself.

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 🔑 | **Install it in one line.** Binaries, `install.sh`, Homebrew and crates.io give you this product. The install script and the downloads do since 0.9.0; crates.io still gives 0.8.2, and Homebrew has no StockWise yet. | The first complaint in our audit; every tool with thousands of stars has it ([#169](https://github.com/iamsaquib8/stockwise/issues/169), [#233](https://github.com/iamsaquib8/stockwise/issues/233)) | M |
| ✅ | **See it before installing.** The README opens with a recording of the desk and a backtest, and shows a report. | `ticker` and `tickrs` open with one ([#23](https://github.com/iamsaquib8/stockwise/issues/23)) | S |
| 🚧 | **Check what you download.** Each file has a signed build record and lists the software inside it. Built; the next release has to prove it. | The old checksums could not show who built a file ([#174](https://github.com/iamsaquib8/stockwise/issues/174)) | S |
| 🔑 | **Read about the right product on GitHub.** The description, topics and preview image still sell the removed finance app. | The first thing a visitor sees ([#196](https://github.com/iamsaquib8/stockwise/issues/196)) | S |
| ✅ | **Import your holdings and dated trades from your broker's file**, Groww, Zerodha or a CSV file, instead of typing them. | The most common feature we lacked. [Wealthfolio](https://github.com/wealthfolio/wealthfolio), [Ghostfolio](https://github.com/ghostfolio/ghostfolio) and [Sharesight](https://www.sharesight.com/pricing/) have it ([#546](https://github.com/iamsaquib8/stockwise/issues/546), [#547](https://github.com/iamsaquib8/stockwise/issues/547)) | M |
| ✅ | **See what your shares really earned, next to the same money in the Nifty 50.** | [futu_algo](https://github.com/billpwchan/futu_algo) asks whether your trades beat doing nothing, for Hong Kong and US shares; we found no such tool for India ([#549](https://github.com/iamsaquib8/stockwise/issues/549)) | M |
| ✅ | **Run a paper strategy once a day** with `run --once`, instead of leaving it on at the market's close. | A day that `run` missed was never traded ([#548](https://github.com/iamsaquib8/stockwise/issues/548)) | M |
| ✅ | **Read one page a month** on your holdings, your paper strategies and the index. | Good-looking backtests often fail later, as [888 strategies](https://quantpedia.com/quantopians-academic-paper-about-in-vs-out-of-sample-performance-of-trading-alg/) showed ([#550](https://github.com/iamsaquib8/stockwise/issues/550)) | M |
| ✅ | **Keep everything in a folder you choose**, and get a copy of the paper account before its format changes. | A clean account for a test needed a changed `HOME` ([#557](https://github.com/iamsaquib8/stockwise/issues/557), [#558](https://github.com/iamsaquib8/stockwise/issues/558)) | M |
| ✅ | **Test a long list of symbols from a file**, see how far loading is, and be told that a list chosen today flatters a backtest. | Lists of 50 or more shares were hard to type and silent while loading ([#560](https://github.com/iamsaquib8/stockwise/issues/560), [#561](https://github.com/iamsaquib8/stockwise/issues/561), [#562](https://github.com/iamsaquib8/stockwise/issues/562)) | S |
| 🚧 | **Let your AI app prepare an order for a practice account, and send it yourself.** You type a code in your own terminal. No real money, and off by default. Built for Alpaca. Next: the first order in a real practice account 🔑 | Unattended live trading was not asked for; safe, labelled order tools were ([#485](https://github.com/iamsaquib8/stockwise/issues/485)) | M |

Done when: a clean machine goes from install to a shared report in five minutes using only the
README, a person can import a Groww file and see what the shares earned next to the Nifty 50, and can backtest and
forward-test a rebalanced basket of US or Indian shares without writing code, with dividends in the backtest.

## 0.10: discovery, guardrails, and daily desk

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/4). Core improvements for daily Indian and US
dogfooding, plus an opt-in experimental personal package (`--features personal`) kept out of default public
builds so the 1.0 trading engine stays focused.

### Core — Must-Have

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| ✅ | **Screen small/mid-cap growth stocks, rank them, view saved screens in `dashboard`, and let `run --once` follow a screen** ([#682](https://github.com/iamsaquib8/stockwise/issues/682)) | Static symbol lists miss new leaders; shipped with `roce`, `sharpe(n)`, `sortino(n)`, `dashboard` screens tab, and `compare` figure loading | L |
| 📋 | **Discover BSE-only (`.BO`) small/micro-caps** with numeric scrip-code lookup and T2T/circuit guards ([#698](https://github.com/iamsaquib8/stockwise/issues/698)) | Many Indian small-caps list only on BSE and Yahoo indexes them by scrip code | M |
| 📋 | **Manage multiple watchlists in the TUI, CLI and MCP** with live TUI reload ([#699](https://github.com/iamsaquib8/stockwise/issues/699)) | Editing `config.toml` and restarting the desk breaks daily flow | M |
| 📋 | **Stage bot decisions in a human-approval queue (`run --propose`)** with exact broker fee and risk-gate previews ([#700](https://github.com/iamsaquib8/stockwise/issues/700)) | Safe semi-auto stepping stone toward live trading (#515); MCP stays read/propose-only | M |
| 📋 | **See portfolio risk & concentration alerts** (single-stock caps, sector exposure, rolling beta vs Nifty 50 / S&P 500) in TUI and `dashboard` ([#701](https://github.com/iamsaquib8/stockwise/issues/701)) | Weights alone don't warn when one stock or sector dominates portfolio risk | M |
| 📋 | **Guard swing bots against earnings gaps** with `avoid_earnings_days` in rules and upcoming dates in TUI/`dashboard` ([#702](https://github.com/iamsaquib8/stockwise/issues/702)) | Prevents opening a position right before quarterly results | M |
| 📋 | **Import password-protected Groww/Zerodha `.xlsx` and CAS files** directly in memory via stdin or OS Keychain ([#703](https://github.com/iamsaquib8/stockwise/issues/703)) | Eliminates saving unencrypted broker statements on disk | M |

### Core — Stretch

| | You could now ... | Why we think so | Effort |
|---|---|---|---|
| 📋 | **Run honest parameter grid searches (`backtest --grid --cpcv`)** that count every try in luck checks and penalize high-PBO combos ([#704](https://github.com/iamsaquib8/stockwise/issues/704)) | Replaces manual parameter tweaking without hiding overfitting | L |
| 📋 | **Track passive income & yield-on-cost** (dividends, REIT/InvIT payouts, OpenAlgo stale-quote fallback) and credit dividends in paper accounts ([#705](https://github.com/iamsaquib8/stockwise/issues/705)) | Closes the last 0.9 paper-vs-backtest dividend parity gap alongside real-holdings income | M |

### Experimental personal package (`--features personal`)

Opt-in Cargo feature (off in default public releases; adding it should also update CI to compile and test with `--all-features`) for heavy
personal portfolio workflows without expanding core 1.0 scope:

| | Experiment | Scope | Effort |
|---|---|---|---|
| 💡 | **Tax-lot & STCL/LTCG harvester** ([#706](https://github.com/iamsaquib8/stockwise/issues/706)) | FIFO lots from Groww/Zerodha trades, pre-Mar 31 STCL candidates, ₹1.25L tax-free LTCG headroom (trade-lot math only, not tax filing) | M |
| 💡 | **Official AMFI Direct Mutual Fund NAV feed** ([#707](https://github.com/iamsaquib8/stockwise/issues/707)) | Free, zero-key daily NAVs from AMFI `NAVAll.txt` so ELSS/index/arbitrage MFs appear in `dashboard` and `holdings` | S |
| 💡 | **IPO analysis & post-listing anchor lock-in tracker** ([#708](https://github.com/iamsaquib8/stockwise/issues/708)) | Mainboard/SME IPO calendar, OFS vs Fresh Issue, valuation vs listed peers, and 30d/90d anchor lock-in alerts (factual only, no apply/avoid tips) | M |

## 1.0: stable, and launched

[Milestone](https://github.com/iamsaquib8/stockwise/milestone/3). There is no date
for 1.0 yet: more will be added, and there may be further 0.x releases after 0.9. The list so far:

- 📋 **Orders with real money, on one broker first**, after people have used the Alpaca practice account and
  the `run` loop has traded there. Today no command trades with real money. The loop has to check itself
  against the broker, survive a restart and stop on the kill switch
  ([#515](https://github.com/iamsaquib8/stockwise/issues/515)). Other brokers stay marked experimental
  until tested with a real account 🔑
  ([#269](https://github.com/iamsaquib8/stockwise/issues/269))
- 📋 A [stability policy](docs/stability.md) for commands, files and output
  ([#195](https://github.com/iamsaquib8/stockwise/issues/195)). The rule for the oldest Rust version
  that builds StockWise is written down ✅ ([#176](https://github.com/iamsaquib8/stockwise/issues/176))
- 🔑 Launch: Show HN first ([#199](https://github.com/iamsaquib8/stockwise/issues/199)), the MCP registry
  ([#194](https://github.com/iamsaquib8/stockwise/issues/194)) and directories
  ([#242](https://github.com/iamsaquib8/stockwise/issues/242)), and a Discussions space
  ([#197](https://github.com/iamsaquib8/stockwise/issues/197)). `ticker` gained 1,246 stars on the
  day of its Hacker News post; other launches got almost none, so the product comes first.
- 🔑 More packages: winget, Scoop, AUR, npm, Docker Hub, nixpkgs, Termux
  ([#257](https://github.com/iamsaquib8/stockwise/issues/257))

Done when, among other things, two weeks pass on the release candidate with no open bug that loses
data or misprices an order.

## Maybe later

These issues are closed, because nobody works on them now. A comment with your use case can open one again.

- 💡 NSE option chain, read-only. One tool for it has 681 stars, but it breaks often ([#517](https://github.com/iamsaquib8/stockwise/issues/517))
- 💡 Company fundamentals in rules and on the desk ([#518](https://github.com/iamsaquib8/stockwise/issues/518))
- 💡 Building a strategy interactively on the desk ([#480](https://github.com/iamsaquib8/stockwise/issues/480))
- 💡 Charts inside AI apps ([#483](https://github.com/iamsaquib8/stockwise/issues/483)) and an agent loop that ends in paper trading, never live money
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

- Tax filing, equity compensation, mutual funds, bonds, IPO tracking and retirement planning in the core product
  (opt-in personal-portfolio utilities live behind `--features personal` and remain strictly educational math, never tax filing or advice)
- Holding customers' money or broker credentials: keys stay in your own OS keyring
- Trade tips, price targets or promised returns. Signals come from rules you choose and are
  educational (see [DISCLAIMER.md](DISCLAIMER.md))
- AI that sends orders to a broker by itself
- High-frequency or co-located trading
- Redistributing licensed market data
