# Competitor research: what to add (2026-12-24)

This adds to the two demand files of 22 December. It covers rating tools, backtest platforms, portfolio
trackers, IPO sites, AI assistants and open-source projects.

How it was checked: a sweep of 25 GitHub searches (326 repositories), a closer read of about 40 of them, and
the public pages of more than 50 commercial tools. V = read at the source. S = search summary only.
I = our own conclusion. Feature lists are what the vendors say; we did not test the products.

## The short answer

1. **We found no rating tool that shows both an open rule and a record that others have checked.** Rating tools hide their
   weights, or publish the rule without a record (I, from 15 tools). That is the place for StockWise.
2. **Zerodha Streak closed on 10 December 2026** ([notice quoted by users](https://tradingqna.com/t/why-is-streak-being-discontinued/199616), V).
   Its users tested rules on Indian shares without code, and lost their saved strategies.
3. **Importing a broker file is the most common feature we lack.** Holdings are typed by hand today.
4. **Leave the grey market premium out.** See "IPOs" below.

## What to add, in order

Effort: S under a day, M a few days, L a week or more. Order and effort are our judgement (I).

| # | You could now ... | Who has it | Data | Effort | Issue |
|---|---|---|---|---|---|
| 1 | **See what your rule says about a share: enter, stay or exit**, with its record after costs against holding and the index, the number of trades and the luck checks | Rating tools have the verdict, not the record | Prices we have | M | new |
| 2 | **Trust the record.** Every signal is saved when it is made and never changed, and is scored later, losers included | [AlphaSift](https://github.com/ZhuLinsen/alphasift), [stock-screener](https://github.com/xang1234/stock-screener) | Own files | M | new |
| 3 | **Import holdings and trades from a broker file**, with a preview | TickerGlass, Wealthfolio, Ghostfolio, alphai-tui, Chavanni, Sharesight | User's file | M | new |
| 4 | **Ask "did my trades beat doing nothing?"** for a year, from that file | [futu_algo](https://github.com/billpwchan/futu_algo/blob/master/docs/review.md), for Futu, moomoo and IBKR | 3 + prices | M | new |
| 5 | **Scan a list with your own rule**: which of the Nifty 50 meet it today? | Streak, Chartink, TradingView, PKScreener, TickerGlass | Prices, a list | M | new |
| 6 | **Answer a few questions and get a strategy file** | Streak, Composer, TrendSpider, AlgoTest | None | S | new |
| 7 | **Be warned when a basket uses today's index members** for past years | Rare. futu_algo tests on the members of the time | None for the warning | S | new |
| 8 | **Compare strategies side by side** | testfol.io, Lean, investing-algorithm-framework | Prices | L | #394 |
| 9 | **See if `run` held up against its backtest** | QuantConnect, for live runs | Own files | S | #513 |
| 10 | **Get earnings and dividend dates for what you hold** | Kite, Robinhood, TickerGlass, Snowball | US: no free forward calendar found. India: unclear terms | M | new |
| 11 | **Use US company figures, from the day they were filed** | FinanceToolkit, edgartools, TickerGlass | SEC EDGAR, free | L | #518 |
| 12 | **Search settings, and see how many were tried**, the median and the worst | QuantConnect counts tries | Prices | M | #480 |
| 13 | **See concentration by share and currency**, and the return since purchase | Ghostfolio, Wealthfolio, Sharesight | 3 | S | new |

Points 1, 2, 5 and 9 share most of their parts: a rule, a list of shares, saved prices and a log.

## Buy, hold or sell

**Do ratings predict returns?** Sometimes on paper. Costs and time remove much of it.

| Evidence | Result |
|---|---|
| [Analyst consensus](https://ideas.repec.org/a/bla/jfinan/v56y2001i2p531-563.html) (V, abstract) | Over 4% a year before costs; not reliably above zero after them |
| [97 published signals](https://www.gwern.net/doc/economics/2016-mclean.pdf) (V) | 26% lower on new data, 58% lower after publication |
| [Technical rules on the Dow, 1897 to 2011](https://econpapers.repec.org/RePEc:eee:jfinec:v:106:y:2012:i:3:p:473-491) (V, abstract) | Winners could not be picked in advance |
| [888 Quantopian strategies](https://quantpedia.com/quantopians-academic-paper-about-in-vs-out-of-sample-performance-of-trading-alg/) (V, summary) | The backtest's Sharpe ratio said almost nothing about later results |
| Our own 0.8.2 | A user followed `picks` and lost money ([452](https://github.com/iamsaquib8/stockwise/pull/452)) |

**One project publishes every pick.** AlphaSift's
[file of results](https://github.com/ZhuLinsen/alphasift/tree/track-record/site), read on 24 December (V), covers
about six weeks. That is too short to judge it, and the periods overlap:

| Rules only, 20 days after the pick | Picks | Beat the index | Average against the index |
|---|---|---|---|
| India, `global_value` | 55 | 18% | -2.84% |
| US, `global_value` | 45 | 49% | -0.41% |
| US, `us_momentum_quality` | 45 | 44% | +0.07% |
| China, `dual_low` | 60 | 70% | +4.21% |

The lesson is the design, not the numbers: picks are dated, scored later and shown even when they lose.

**What makes people distrust a call** (V): different answers to the same question
([TradingAgents 178](https://github.com/TauricResearch/TradingAgents/issues/178), its most-liked issue), knowledge
of the future ([33](https://github.com/TauricResearch/TradingAgents/issues/33)), and "85% accuracy" without a method.

**The law in India.** SEBI's [research analyst rules](https://www.sebi.gov.in/sebi_data/attachdocs/oct-2026/1792127227860.pdf)
(V) name "making 'buy/sell/hold' recommendation" as a research service. A research analyst is a person who
provides such services "for consideration", which includes indirect and non-cash benefit. "Statistical
summaries of financial data" are not a research report. We found no statement on free software that runs the
user's own rules. Ask a lawyer before StockWise makes calls of its own.

## IPOs

- SEBI's [advisory of 23 November 2026](https://www.sebi.gov.in/sebi_data/attachdocs/nov-2026/1795441481174.pdf) (V) says
  publishing the grey market premium "through any mode or platform may be discontinued". It advises
  registered intermediaries and market participants to stop.
- [IPO Watch](https://ipowatch.in/ipo-grey-market-premium-latest-ipo-gmp/) says it stopped current figures (V). None was seen on
  the Groww, Zerodha or Investorgain pages we read. IPO Guru still has pages about it.
- Dates, price band, lot size and bids by investor group are normal on IPO sites. The official source is NSE
  and BSE. NSE's terms are reported to forbid automated collection (S).
- A safe first step: reminders that the user types in, with links to the SEBI filing and the exchange page.

## Open-source projects on GitHub

Stars on 24 December 2026 (V).

| Project | Stars | Since | Licence | What we can learn |
|---|---|---|---|---|
| [TradingAgents](https://github.com/TauricResearch/TradingAgents) | 127k | 2024-12 | Apache-2.0 | Debating AI agents. Praised as an idea, distrusted for random answers |
| [daily_stock_analysis](https://github.com/ZhuLinsen/daily_stock_analysis) | 79k | 2026-01 | MIT | A daily decision page sent to Telegram, Slack or Discord. The closest thing to a popular recommender |
| [OpenBB](https://github.com/openbq-org/OpenBB) | 77k | 2020-12 | custom | A layer over many data sources |
| [FinceptTerminal](https://github.com/Fincept-Corporation/FinceptTerminal) | 35k | 2024-08 | AGPL-3.0 | Top complaints are crashes at the first start |
| [OpenStock](https://github.com/Open-Dev-Society/OpenStock) | 23k | 2025-09 | AGPL-3.0 | Nine markets with India. First request was a Docker image |
| [claude-trading-skills](https://github.com/tradermonty/claude-trading-skills) | 11k | 2025-10 | MIT | Skills for AI apps spread well. We ship four |
| [Wealthfolio](https://github.com/wealthfolio/wealthfolio) | 10k | 2024-05 | AGPL-3.0 | Local and private; CSV import is free, broker sync is paid |
| [Ghostfolio](https://github.com/ghostfolio/ghostfolio) | 9.9k | 2021-04 | AGPL-3.0 | Most wanted: currencies and cash. Yahoo limits hurt it too |
| [gloomberb](https://github.com/gloom-sh/gloomberb) | 3.0k | 2026-03 | MIT | The nearest terminal rival. Its data service is closed; free quotes are 15 minutes late |
| [PanWatch](https://github.com/TNT-Likely/PanWatch) | 2.7k | 2026-01 | MIT | Alerts with AND and OR, a phone page |
| [AlphaSift](https://github.com/ZhuLinsen/alphasift) | 829 | 2026-04 | Apache-2.0 | Public record of every pick |
| [futu_algo](https://github.com/billpwchan/futu_algo) | 633 | 2020-12 | Apache-2.0 | **Closest to our idea:** everything is scored against doing nothing. Hong Kong and US |
| [stock-screener](https://github.com/xang1234/stock-screener) | 461 | 2026-01 | Apache-2.0 | 12 markets with India; scoreboard that labels thin samples |
| [kite-cli](https://github.com/zerodha/kite-cli) | 156 | 2026-10 | MIT | Zerodha's own terminal with orders, option chains and IPOs. `order check` already works with it |
| [Chavanni](https://github.com/shantanugoel/chavanni) | 98 | 2026-12 | MIT | Nine days old. Indian statements imported locally, compared with the Nifty 50 |
| [TickerGlass](https://github.com/YavuzAkbay/TickerGlass) | 66 | 2026-10 | AGPL-3.0 | Very wide: screener, replay, journal, broker CSV, own bars |

Code under AGPL cannot be copied into StockWise, which is MIT. Ideas can.

**Two warnings.** Terminal tools that show Zerodha accounts now compete with an official one. And AI projects get
the stars, but nothing here shows that their calls beat the market. One
[benchmark of AI traders](https://github.com/jackson-cmd/risk-aware-trading-agents) has its best model at +7.2% for
2026, against +12.1% for the S&P 500 (V, the project's own figures).

## Backtest platforms

- Zero slippage or commission is a common default: TradingView, TrendSpider, QuantConnect's slippage (V).
  StockWise charges by default.
- A Nifty 100 momentum test fell from 21.5% to 7.8% a year once the members of each year were used
  ([Marketcalls](https://www.marketcalls.in/python/nifty-100-momentum-survivorship-bias.html), V). Our docs do not mention this trap.
- QuantConnect calls more than 70 backtests "probably overfitting"
  ([guide](https://www.quantconnect.com/docs/v2/cloud-platform/backtesting/research-guide), V).

**Before real orders in India:** SEBI's algo rules apply to all brokers since 1 April 2026
([circular](https://www.sebi.gov.in/sebi_data/attachdocs/feb-2025/1738665456458.pdf), V). A program that offers order placement through a
broker's API can count as an "algo provider" that exchanges must admit. Whether a local tool counts is open.

## Leave out

| Idea | Why |
|---|---|
| Grey market premium | SEBI's advisory; the figures are unverified |
| Option strategies and chains as a main feature | A product of its own; AlgoTest and Sensibull own it |
| AI agents that debate and give a verdict | Answers change from run to run and cannot be tested on the past |
| Accuracy percentages and price targets | Not testable, and closest to what SEBI regulates |
| Phone app | Alerts already reach phones through Telegram, Slack and Discord |
| Tax filing, net worth of everything | Removed on purpose; Chavanni and Wealthfolio do it |
| News sentiment | Needs licensed news. Link to official filings instead |

## Not checked

Reddit threads did not show up in searches. NSE's and BSE's terms could not be opened. Several vendors blocked
reading: Danelfin, Morningstar, Value Research, Stockmock. No product was installed. GitHub search returns at
most 30 results for each query here, so small projects can be missing.
