# Feature scan: what related products have and StockWise lacks (2026-12-27)

This adds to the three files of 22 December and the competitor file of 24 December. It looks for what is new or
was missed, and it led to issues 605 to 637.

How it was checked: four scans side by side, of terminal tools and portfolio trackers, backtesters and paper
bots, Indian tools, and AI tools. V = read at the source on 27 December 2026. S = search summary only. I = our own
conclusion. "+N" is the number of thumbs-up or upvotes. Votes are low in this field, so read them as a comparison
and not as a count of users. A gap was looked up in the code or the docs of `main` at dfcf964 before it became an
issue. No other product was installed or run.

## The short answer

1. **Two dated changes in India matter more than any feature.** Since 7 December the close of large NSE shares
   comes from an auction that ends at 15:40, and `run` can decide before that. On 1 January BSE lowers its charge.
2. **A long paper run needs more care than StockWise gives it:** a full list of trades, a chosen starting cash, a
   pause for one strategy, a stop after a long loss, and money of its own for each strategy.
3. **A fixed stop and a target are the most repeated wish for rules**, in five tools. StockWise has only stops that
   follow the price.
4. **Streak closed on 10 December.** Its users miss tests without code and, above all, its alerts. Rules that are files
   on your own computer answer both the loss of their strategies and the closing.
5. **One question for the owner is open:** whether NSE's data terms reach a local paper trading program. See
   [Open question](#open-question-nses-terms-and-paper-trading).

## Comparison

"Has it" is about StockWise on `main` on 27 December.

| Feature | Who has it | Evidence | StockWise has it? | Fits? | Issue |
|---|---|---|---|---|---|
| Close from the auction in India | Exchanges since 3 August, new times since 7 December | [OpenAlgo 2695](https://github.com/marketcalls/openalgo/issues/2695) V, NSE circular CMTR/77754 S | No, it uses 15:30 | Yes | 605 |
| Lower BSE charge from 1 January 2027 | Brokers | [BSE notice](https://www.bseindia.com/downloads/UploadDocs/Notices/20261217-21/20261217-21.pdf) V | No, old rate | Yes | 618 |
| Choose the starting cash | freqtrade, OpenAlgo, Alpaca | [freqtrade 2421](https://github.com/freqtrade/freqtrade/issues/2421) V | No, always 100,000 | Yes | 606 |
| Full list of paper trades with results | Trade journals, freqtrade | [OpenAlgo 1683](https://github.com/marketcalls/openalgo/issues/1683) V, declined there | Newest 25 fills only | Yes | 607 |
| Alerts on a schedule | Streak (closed), Chartink, Kite | [ticker 381](https://github.com/achannarasappa/ticker/issues/381), [Streak users](https://tradingqna.com/t/199599) V | Only while a command runs | Yes | 608 |
| Returns by month | freqtrade, QuantStats | [TradingView script](https://www.tradingview.com/script/aHwncfep-Monthly-Strategy-Performance-Table/), 940 likes V | By year | Yes | 609 |
| Results by share, dates of the largest falls | freqtrade | [freqtrade docs](https://www.freqtrade.io/en/stable/backtesting/) V | No | Yes | 609 |
| Percent of the total for each holding | ticker | [Sharesight 833](https://community.sharesight.com/t/holding-weighting-overview-page/833), 4 votes and 23 posts V | A warning at 40% only | Yes | 623 |
| Find a share by typing | tickrs, cointop | [ticker 253](https://github.com/achannarasappa/ticker/issues/253) V | No | Yes | 610 |
| AI connection that only reads | Self-hosted Kite server | [thread 200320](https://tradingqna.com/t/200320) V | No, paper orders are always possible | Yes | 619 |
| AI app tests a rule from the chat | TradingView, LuxAlgo | [QuantConnect 16](https://github.com/QuantConnect/mcp-server/issues/16) +6 V | Built-in names and files only | Yes | 612 |
| AI app asks for certain days, bounded answers | TradingView, Kite 0.4.0 | [QuantConnect 20](https://github.com/QuantConnect/mcp-server/issues/20) V | No dates; an export has no limit | Yes | 613 |
| Fixed stop and target from the price paid | freqtrade, Lean, Streak | [Lean 8253](https://github.com/QuantConnect/Lean/issues/8253) +8, [freqtrade 7499](https://github.com/freqtrade/freqtrade/issues/7499) +6 V | Stops that follow only | Yes | 627 |
| Holidays and weekend sessions | Kite | [calendar thread](https://tradingqna.com/t/200301), [jugaad-data 131](https://github.com/jugaad-py/jugaad-data/issues/131) V | No list | Yes | 620 |
| No fill in a share locked at its limit | None found that says so | [thread 198851](https://tradingqna.com/t/198851) V | No | Yes | 622 |
| Wait before buying again | freqtrade | [its protections](https://github.com/freqtrade/freqtrade/blob/HEAD/docs/includes/protections.md) V | No, the docs name the problem | Yes | 629 |
| Pause one strategy, exits go on | freqtrade | [its commands](https://github.com/freqtrade/freqtrade/blob/HEAD/docs/telegram-usage.md) V, little demand | Kill switch for everything | Yes | 631 |
| Stop buying after a long loss | freqtrade | [freqtrade 9977](https://github.com/freqtrade/freqtrade/issues/9977) V | Loss per day only | Yes | 632 |
| Own money for each paper strategy | Alpaca | [OpenAlgo 2146](https://github.com/marketcalls/openalgo/issues/2146), 10 comments V | A data folder for each | Yes | 633 |
| Splits applied to imported holdings | Ghostfolio 3.52 | [Ghostfolio 1072](https://github.com/ghostfolio/ghostfolio/discussions/1072) +53 V | Paper and dated trades only | Yes | 626 |
| A log that counts earlier tests | QuantConnect, Vibe-Trading | [Vibe-Trading 1909](https://github.com/HKUDS/Vibe-Trading/issues/1909) V | Last test only | Yes | 616 |
| Note with an order | Trade journals | [kite-cli 53](https://github.com/zerodha/kite-cli/issues/53), [OpenAlgo 1177](https://github.com/marketcalls/openalgo/discussions/1177) +5 V | No | Yes | 621 |
| Why a position was sold, largest gain and loss on the way | freqtrade, PyBroker, Lean | [Nautilus 5196](https://github.com/nautechsystems/nautilus_trader/issues/5196) V | No | Yes | 634 |
| Stop orders on paper | OpenAlgo | [OpenAlgo 1740](https://github.com/marketcalls/openalgo/issues/1740) V | Engine yes, no command | Yes | 637 |
| At most N shares at once | freqtrade, PyBroker 2.0 | [freqtrade 5963](https://github.com/freqtrade/freqtrade/issues/5963) +3 V | Baskets only | Yes | 630 |
| Earlier bars, Stochastic in rules | Streak | [thread 33729](https://tradingqna.com/t/streak-missing-features/33729), 65 posts, 2018 to 2020 V | No | Yes | 628 |
| Weekly trend in a daily rule | PyBroker 2.0, freqtrade | [backtesting.py 485](https://github.com/kernc/backtesting.py/discussions/485) +4 V | No | Yes | 635 |
| Returns between two dates | Wealthfolio 3.12 | [Ghostfolio 4145](https://github.com/ghostfolio/ghostfolio/discussions/4145) +16 V | Last day only | Yes | 625 |
| Buys and sells on the chart | Wealthfolio 3.5, freqtrade | [Wealthfolio 982](https://github.com/wealthfolio/wealthfolio/issues/982) +5, [Nautilus 245](https://github.com/nautechsystems/nautilus_trader/discussions/245) +10 V | No | Yes | 624, 636 |
| General CSV import | Wealthfolio, Ghostfolio | [Wealthfolio 40](https://github.com/wealthfolio/wealthfolio/issues/40) +10 V | Groww and Zerodha | Yes | 611 |
| AI app asks what a rule says | Robinhood, TradingView | [Robinhood's tools](https://robinhood.com/us/en/support/articles/trading-with-your-agent/) V | Terminal only | Yes | 614 |
| AI app reads real returns | Robinhood | [Kite 114](https://github.com/zerodha/kite-mcp-server/issues/114) V, open there | No | Yes, if it is off by default | 615 |
| AI app finds a symbol by name | Kite, TradingView, Robinhood | [Vibe-Trading 1589](https://github.com/HKUDS/Vibe-Trading/issues/1589) V | Terminal only | Yes | 617 |
| Dividends counted in returns | Wealthfolio since June | [Ghostfolio 7468](https://github.com/ghostfolio/ghostfolio/issues/7468) +6 V | **Yes** | Say it louder | |
| Data in a folder you choose | | [Wealthfolio 344](https://github.com/wealthfolio/wealthfolio/issues/344) +8 V | **Yes** | Say it louder | |
| Labels on AI tools that change something | | [Alpaca 127](https://github.com/alpacahq/alpaca-mcp-server/issues/127) V | **Yes** | Say it louder | |

## The issues in one order

What helps a person who tests a rule on paper for months with Indian shares comes first. "Run" says whether the issue
changes how `run`, orders or the paper account work. All of them are in milestone 0.9 by decision of the owner on 27
December.

**First:** small, and possible in a few hours each.

| # | Issue | Size | Run | Main files |
|---|---|---|---|---|
| 1 | 605 wait for the closing auction in India | S | Yes: when it decides | `run.rs`, `signals/prices.rs`, `feeds/yahoo.rs` |
| 2 | 607 list every paper trade with its result | S | No | new `paper_trades.rs` |
| 3 | 606 choose the starting cash | S | New accounts only | `config.rs`, `paper.rs`, `runtime.rs` |
| 4 | 618 BSE's lower charge | S | Charges of new BSE orders | `costs.rs` |
| 5 | 608 check alerts once, on a schedule | M | No | new `alerts/once.rs` |
| 6 | 623 percent of the total for each holding | S | No | `dashboard/page.rs`, `portfolio.rs` |
| 7 | 609 returns by month, by share, largest falls | S | No | `report_html.rs` |
| 8 | 619 AI connection that only reads | S | No | `stockwise-mcp`: `server.rs`, `connect.rs` |
| 9 | 610 find a share on the desk | S | No | `stockwise-tui`: `app.rs`, `ui.rs` |
| 10 | 612 test a rule from the chat | S | No | `stockwise-mcp`: `strategy_file.rs`, `server.rs` |
| 11 | 613 prices of certain days for AI apps | S | No | `stockwise-mcp`: `server.rs`, `bars.rs` |

**Then:** larger, or waiting for the pull requests about time frames (588) and short selling (589).

| # | Issue | Size | Run | Main files |
|---|---|---|---|---|
| 12 | 627 a fixed stop and a target | S | New setting | `exits.rs`, `toml_strategy.rs` |
| 13 | 620 trading holidays and weekend sessions | M | When it waits | new `holidays.rs`, `run.rs` |
| 14 | 622 shares locked at their price limit | M | Yes: fills | `sim.rs`, `volume.rs`, `paper.rs` |
| 15 | 631 pause one paper strategy | M | Only when used | `run.rs`, `run_once.rs` |
| 16 | 632 stop buying after a long loss | M | New setting | `risk_gate.rs`, `run.rs` |
| 17 | 629 wait before buying again | S | New setting | `exits.rs`, `toml_strategy.rs` |
| 18 | 626 splits for imported holdings | M | No | `holdings/`, `portfolio.rs` |
| 19 | 616 a log of what you tested | M | No | new `test_log.rs` |
| 20 | 634 why each position was sold | M | No | `exits.rs`, `replay.rs`, `report_html.rs` |
| 21 | 621 a note with an order | M | Saved data | `paper.rs` |
| 22 | 633 own money for each strategy | L | Yes: accounts | `paper.rs`, `run.rs`, `monthly/` |
| 23 | 630 at most N shares at once | M | New setting | `rules.rs`, `run.rs` |
| 24 | 637 stop orders on paper | S | New kind of order | `paper.rs`, `orders.rs` |
| 25 | 628 earlier bars and Stochastic | S | New words | `rules.rs`, `indicators.rs` |
| 26 | 635 weekly values in a daily rule | M | New words | `rules.rs`, `replay.rs`, `frames.rs` |
| 27 | 625 first day for real returns | M | No | `returns.rs` |
| 28 | 614 AI app: what do my rules say | M | No | `signals/`, `stockwise-mcp` |
| 29 | 624 buys and sells on the desk's chart | M | No | `stockwise-tui` |
| 30 | 636 buys and sells in the backtest page | M | No | `report_html.rs` |
| 31 | 611 any broker from a CSV file | M | No | `holdings/` |
| 32 | 617 AI app: find a symbol | S | No | `stockwise-mcp` |
| 33 | 615 AI app: real returns, off by default | M | No | `stockwise-mcp`, `returns/` |

## Changes in India that a simulator has to follow

| Change | Dates and numbers | Source |
|---|---|---|
| Closing auction | From 3 August 2026, 15:15 to 15:35. From **7 December 2026** normal trading to 15:30 and the auction from 15:30 to 15:40, for shares with futures and options | NSE circular CMTR/77754 S, [summary of SEBI's circular](https://www.tick2trade.com/blogs/sebi-revises-nse-closing-auction-session-rules) V |
| Unfilled limit orders go into the auction | From 8 February 2027 | [SEBI, 15 October 2026](https://www.sebi.gov.in/sebi_data/attachdocs/oct-2026/1792079571420.pdf) V |
| BSE charge for shares | 0.00375% to **0.003%** on each side from **1 January 2027** | [BSE notice](https://www.bseindia.com/downloads/UploadDocs/Notices/20261217-21/20261217-21.pdf) V |
| NSE charge for shares | No change in total: 0.00307% with the investor fund | [NSE FA/73061](https://nsearchives.nseindia.com/content/circulars/FA73061.pdf) V |
| Transaction tax (STT) | From 1 April 2026 higher for futures and options only. Shares as before | [NSE FATAX/73524](https://nsearchives.nseindia.com/content/circulars/FATAX73524.pdf) V |
| Holidays in 2027 | 26 January; 10, 22 and 26 March; 14, 15 and 19 April; 17 May; 16 June; 29 October, with a Muhurat session | [NSE CMTR/78111](https://nsearchives.nseindia.com/content/circulars/CMTR78111.pdf), [BSE 20261222-8](https://www.bseindia.com/downloads/UploadDocs/Notices/20261222-8/20261222-8.pdf) V |
| Sunday sessions in 2026 | 1 February (Budget) and 8 November (Muhurat) | [CMTR/72349](https://nsearchives.nseindia.com/content/circulars/CMTR72349.pdf), [CMTR/76941](https://nsearchives.nseindia.com/content/circulars/CMTR76941.pdf) V |
| Price steps | No change in 2026 | [CMTR/67133](https://nsearchives.nseindia.com/content/circulars/CMTR67133.pdf) V |

**What Yahoo gives after an Indian close** (V, read on 27 December for the session of 24 December): for `INFY.NS`,
`RELIANCE.NS` and `SUZLON.NS` the session ends at 15:30, but the last price was made at 15:38. For `INFY.NS` it was 0.3% above
the last minute of normal trading. On 18 December the close differed from the last minute by 0.7%. What Yahoo answers
between 15:31 and 15:55 on a trading day was not watched.

## Open question: NSE's terms and paper trading

TradingView does not offer paper trading in Indian shares. Its [help page](https://www.tradingview.com/support/solutions/43000719856-what-is-a-non-tradable-symbol-notification/)
gives NSE's data policy as the reason, which is said to bar the use of its data for virtual trading (V for the page; we
have not read NSE's policy). TradingView has a contract with the exchange, and StockWise has none: it reads Yahoo's
public prices on the user's own computer. Whether the policy matters here is a question for the owner or a lawyer. It is
separate from the downloads of exchange files, which are switched off in 0.9.0.

## What does not fit now, and why

| Idea | Evidence | Why not |
|---|---|---|
| Dates of coming dividends and results | Wealthfolio +6, +6 and +4: the strongest wish among trackers | No free source of future dates found |
| Past members of an index, delisted shares | Two threads of December | Paid data |
| Flags for watched shares (ASM, GSM) | No request found | Data of the exchanges, terms unclear |
| Warning for one large sector | Zerodha built it, little reaction | Needs a list of sectors |
| What funds hold | Portfolio Performance +14 | No free source, and funds are not planned |
| Files of US brokers, one by one | Ghostfolio +9 | A reader for each. Issue 611 covers them with one format |
| Selling a part at a target, buying in steps | +3, +13 | After the fixed stop. The votes for steps come from crypto users |
| Cash beside real shares, a target for real shares | Ghostfolio +19, Portfolio Performance +4 | Close to a net worth tracker, which was removed on purpose |
| Test many start dates | 29 posts, 32 likes | Decided in the roadmap: three checks for luck are enough |
| Test a list of signals from a scanner | OpenAlgo +2 | Weak evidence so far |
| Charts inside AI apps | Several vendors, no request found | Closed on 27 December, no new evidence |
| Events that start an AI app | Beta part of the MCP standard | Wait until apps support it |
| Orders with real money, checks of broker connectors | | Need the maintainer's accounts: issues 515, 269 and 485 |

## What users praise

- Their data stays on their own computer, and they bring the AI app they already pay for.
- Rules without code that still work after an update. A redesign and then the end of Streak cost people their strategies.
- Results they can see: charts and reports lead several lists of wishes.
- Costs that are counted, and fills at the next day's price.
- For AI tools: reading, not trading. The most common complaint is signing in, which StockWise does not need.

## Not checked

Reddit, Discord, X, app store reviews and the Kite Connect forum. jesse, vectorbt PRO, Sensibull, Tradetron, Smallcase,
Trendlyne, Tickertape and StockEdge themselves. EODHD, FMP, FinRobot and FinGPT. Searches covered titles of issues in most
projects, so requests in the text are missing. Two circulars of NSE did not open for a second reading; the times of the
auction come from two other sources that agree. StockWise was not run for this scan; gaps come from its code and docs.
