# Demand research: terminal market tools and India (2026-12-22)

V = VERIFIED (primary source read). I = INFERRED. Stars are from the GitHub API, 2026-12-22.

**Growth caveat (V):** Stargazer lists returned 404/empty, so dates come from GH Archive (play.clickhouse.com, `github_events`, data to 2026-12-16). Recent capture is very incomplete (9,549 events against 78,518 real stars for [dsa]). No 12-month growth is given.

## Repos

| Repo | Stars (V) | Latest release (V) | First README screen (V) | Install (V) | Growth note |
|---|---|---|---|---|---|
| [ticker] | 6,291 | 5.3.0, 2026-06-21 | GIF, 4 features, install | binaries, brew, winget, docker, snap, MacPorts | 3,223 events Feb 2021 |
| [tickrs] | 1,719 | 0.15.0, 2025-12-15 | GIF, install | binary, cargo, pacman, brew | 305 Feb 2021 |
| [longbridge] | 1,091 | 0.35.0, 2026-12-22 | "AI-native CLI", output sample, asciicast | brew, scoop, script | 82 Feb 2026 (I) |
| [cointop] | 4,383 | 1.6.10, 2021; archived | logo, screenshot, `ssh cointop.sh` | see docs site | 259 Apr 2018 |
| [mop] | 2,218 | no GitHub release | screenshot | build from source | steady, small |
| [stonks] / [ticker.sh] | 575 / 517 | not checked / none | logo; ticker.sh says it is defunct | brew, AUR, binaries / curl script | pushed 2023 / 2024 |
| [stocksTUI] / [stock-tui] | 163 / 162 | 0.1.0-b14, 2026-07-09 / not checked | screenshots / not read | not read | top issues 0 reactions |
| [StockDock] | 64 | 1.14.5 | not read | not read | menu bar, young |
| [openalgo] | 3,199 | 2026-12-20 | broker-wide platform, video | self-hosted | peak day 2025-04-08 |
| [pykiteconnect] | 1,349 | 5.2.2, 2026-09-15 | API client docs | pip | not measurable |
| [jugaad] | 611 | none seen; push 2026-11-21 | "built-in caching" to avoid blocks | pip | not measurable |
| [nsepython] | 380 | 2.101, 2026-10-07 | NSE public data | pip | not measurable |
| [NseIndiaApi] | 174 | 5.2.1, 2026-12-03 | handles cookies, rate limits, retries | pip | not measurable |
| [optchain] | 681 | 5.9, 2026-12-04 | icon, downloads, description | release downloads | not measurable |

Waybar/tmux/sketchybar stock repos found had 0-4 stars (V).

## What moved stars

- **ticker (V):** 1,246 stars on 2021-02-03, the day of its [Hacker News post][hn] (395 points). 377 and 352 on 1-2 Feb after Reddit posts (I, via aggregator).
- **tickrs (I):** peaked the same day (77), likely spillover.
- **longbridge (I):** bump from 12 Feb 2026 follows the [v0.7.0 preview rewrite][lbrel] of 11 Feb.
- **cointop (V dates):** peak 72 on 2018-04-02; cause not found.
- **openalgo (I):** releases on 13 and 24 April 2025 do not match the 8 April peak; cause not found.
- **Category wave (I):** February 2021 was also the top month for tickrs and mop, second for cointop.
- **Launch posts vary (V):** Fincept's HN posts of February 2025 got only 15 and [6 points][hnf], yet it now has 35k stars.
- **[Fincept] (35k):** peak 18-20 April 2026 (I); cause not found. **[dsa] (78.5k in under a year):** AI watchlist analysis with scheduled push.
- **HN comments on ticker (V, [thread][hn]):** asked for sparklines, MACD/RSI, news, more pairs, more decimals.

## Issues: asked, loved, left over

- **Upstream breakage is the loudest, every year (V).** [ticker #247][t247] (2023-05, +10, Yahoo), [tickrs #176][tr176] (2025-05, +12), [mop #101][m101] (2022-06, +7) and [#152][m152] (2026-01, Yahoo consent panic), [jugaad #84][j84] (2024-10), [nsepython #57][n57] (2025-03, NSE cookie). [ticker.sh] declares itself [defunct after Yahoo locked its API][sh37] (2023). StockWise's keyless stock quotes also use Yahoo, so it shares this risk.
- **Second source, caching (V):** [ticker #64][t64] (2021-02), [tickrs #138][tr138] (2022-08).
- **Scriptable output (V):** [ticker #180][t180] portfolio value on CLI (2021-06, asked again 2024-11); [mop #88][m88] single-shot for pipes (2021-11, 20 comments).
- **Holdings (V):** currency [ticker #9][t9] (2021-02, +8), per-lot P&L % [#20][t20] (2021-02, +8), cash lots [#89][t89] (2021-02, +6), groups [#99][t99] (2021-02, +4).
- **Alerts (V):** [cointop #75][c75] (2020-11), [openalgo #272][oa272] push notifications (2025-06, +2). cointop lists alerts as a feature.
- **Display (V):** decimals [ticker #198][t198] (2021-10), sorting [#5][t5] (2021-02), tmux flicker [#60][t60] (2021-02), non-US markets [mop #68][m68] (2020-06, +9).

## India

- **NSE blocking (V):** 503 and browser [access denied][tqna] (Dec 2024); #57 above. Cloud-host blocking is forum talk (I).
- **Bhavcopy format change (V):** July 2024 UDiFF switch broke downloads; [jugaad #81][j81] stayed open until March 2026.
- **Option chain (I, thin):** a dedicated [analyzer][optchain] has 681 stars; [JSONDecodeError][o69] (2024-10) and VWAP/multi-strike asks (2022-05). Reactions 1.
- **Broker login (V):** tokens [expire daily][zfaq]. The SEBI reason comes from forum posts only (I). Kite's free plan has no live or historical data; data costs ₹500/month ([same FAQ][zfaq]).
- **Static IP (V):** required for API orders since 1 April 2026; one change a week ([Zerodha][zip]).
- **Bot builder notes (V, [forum, 2026-10-21][kf]):** daily login, static IP, 1 quote request per second, charges eating small wins, unprotected positions after crashes.
- **Feeds (V):** silent dead websocket [pykite #229][p229] (2026-05); split data broker from execution broker [openalgo #2366][oa2366] (2026-11, +3); IBKR [#448][oa448] (2025-09, +6).

## Need table

Strength: high = 3+ repos; medium = 2 or one strong source; low = one weak.

| Need | Evidence | Who | Strength | README claims it today |
|---|---|---|---|---|
| Quotes survive upstream changes (fallback, cache, clear error) | [t247] [tr176] [m101] [j84] [n57] | all | high | Partly: code marks stale cached quotes in `statusbar`; README says "cached" only |
| Install and see it in seconds | README pattern above | newcomers | medium (I) | Partly: source build only shown |
| Scriptable one-shot and portfolio value | [t180] [m88] | scripters, bar users | medium | Partly: `--json` quotes, statusbar; no portfolio value |
| Multi-currency holdings, lots, groups | [t9] [t20] [t99] | investors | medium | Partly: multi-lot P&L; no conversion claim |
| Price alerts | [c75] [oa272] | traders | medium | No |
| Charts, indicators, sparklines | [hn], [cointop #134][c134] | traders | medium | Yes: candles, SMA/EMA/RSI |
| NSE history via bhavcopy, no login | [j81] | India researchers | medium | No |
| Option chain | [optchain] [o69] | India F&O | low-medium | No |
| Work without daily broker login | [zfaq] [kf] | India algo traders | medium | Partly: keyless Yahoo quotes |
| Charges-aware preview | [kf] | India traders | low | Yes |
| Local AI access (MCP) | [kitemcp] 343, [tvmcp] 5.4k | AI users | medium | Yes |

## Candidates, ranked by star potential against effort (all I)

Already built: sorting, sparkline, totals, stale marks.

1. **First screen:** GIF plus prebuilt install. v0.8.2 ships 21 assets and `install.sh` exists; the roadmap lists a demo and packages. A user could now see the desk and run it without Rust.
2. **Brew/crates/binstall** (on roadmap). A user could now install in one command.
3. **Launch post with demo,** after 1 and 2 (roadmap: at 1.0, February 2027). High variance. A user could now discover the tool.
4. **Yahoo resilience:** second keyless source, last-good cache in desk and `watch`, source label (#338). A user could now trust the screen when Yahoo breaks.
5. **Portfolio total in `statusbar` and `--json`.** A user could now see P&L in tmux or waybar.
6. **NSE/BSE bhavcopy into the vault** (not on roadmap). A user could now backtest Indian daily history with no key or login.
7. **Price alerts** (roadmap #482 covers fills and risk, not price). A user could now get a notice when a price crosses a level.
8. **FX-converted totals.** The desk total appears to add rows without conversion (I, code read, not run; check first). A user could now see one correct value across INR and USD.
9. **Holdings CSV import** (I: no demand link found). A user could now load a broker export as lots.
10. **NSE option chain, read-only.** A user could now view OI by strike; high upkeep.

## Not asked for (absent from sampled issues, I)

1. More strategy overfitting statistics (CPCV/PBO, Monte Carlo). Backtesting repos were not sampled.
2. WASM strategy plugins.
3. Order-book market-making or queue simulation in a terminal watcher.

[ticker]: https://github.com/achannarasappa/ticker
[tickrs]: https://github.com/tarkah/tickrs
[longbridge]: https://github.com/longbridge/longbridge-terminal
[lbrel]: https://github.com/longbridge/longbridge-terminal/releases
[cointop]: https://github.com/cointop-sh/cointop
[mop]: https://github.com/mop-tracker/mop
[stonks]: https://github.com/ericm/stonks
[ticker.sh]: https://github.com/pstadler/ticker.sh
[stocksTUI]: https://github.com/andriy-git/stocksTUI
[stock-tui]: https://github.com/Folgerjun/stock-tui
[StockDock]: https://github.com/simonsruggi/StockDock
[openalgo]: https://github.com/marketcalls/openalgo
[pykiteconnect]: https://github.com/zerodha/pykiteconnect
[jugaad]: https://github.com/jugaad-py/jugaad-data
[nsepython]: https://github.com/aeron7/nsepython
[NseIndiaApi]: https://github.com/BennyThadikaran/NseIndiaApi
[optchain]: https://github.com/VarunS2002/Python-NSE-Option-Chain-Analyzer
[o69]: https://github.com/VarunS2002/Python-NSE-Option-Chain-Analyzer/issues/69
[Fincept]: https://github.com/Fincept-Corporation/FinceptTerminal
[dsa]: https://github.com/ZhuLinsen/daily_stock_analysis
[kitemcp]: https://github.com/zerodha/kite-mcp-server
[tvmcp]: https://github.com/atilaahmettaner/tradingmcp
[hn]: https://news.ycombinator.com/item?id=26012405
[t5]: https://github.com/achannarasappa/ticker/issues/5
[t9]: https://github.com/achannarasappa/ticker/issues/9
[t20]: https://github.com/achannarasappa/ticker/issues/20
[t60]: https://github.com/achannarasappa/ticker/issues/60
[t64]: https://github.com/achannarasappa/ticker/issues/64
[t89]: https://github.com/achannarasappa/ticker/issues/89
[t99]: https://github.com/achannarasappa/ticker/issues/99
[t180]: https://github.com/achannarasappa/ticker/issues/180
[t198]: https://github.com/achannarasappa/ticker/issues/198
[t247]: https://github.com/achannarasappa/ticker/issues/247
[tr138]: https://github.com/tarkah/tickrs/issues/138
[tr176]: https://github.com/tarkah/tickrs/issues/176
[m68]: https://github.com/mop-tracker/mop/issues/68
[m88]: https://github.com/mop-tracker/mop/issues/88
[m101]: https://github.com/mop-tracker/mop/issues/101
[c75]: https://github.com/cointop-sh/cointop/issues/75
[j81]: https://github.com/jugaad-py/jugaad-data/issues/81
[j84]: https://github.com/jugaad-py/jugaad-data/issues/84
[n57]: https://github.com/aeron7/nsepython/issues/57
[p229]: https://github.com/zerodha/pykiteconnect/issues/229
[oa448]: https://github.com/marketcalls/openalgo/issues/448
[oa2366]: https://github.com/marketcalls/openalgo/issues/2366
[tqna]: https://tradingqna.com/t/nse-website-blocked/177661
[zfaq]: https://support.zerodha.com/category/trading-and-markets/general-kite/kite-api/articles/kite-connect-api-faqs
[zip]: https://support.zerodha.com/category/trading-and-markets/general-kite/kite-api/articles/static-ip
[kf]: https://forum.kite.trade/discussion/16330/notes-from-building-a-kite-connect-intraday-bot-daily-login-static-ip-charge-math-paper-mode
[c134]: https://github.com/cointop-sh/cointop/issues/134
[m152]: https://github.com/mop-tracker/mop/issues/152
[oa272]: https://github.com/marketcalls/openalgo/issues/272
[sh37]: https://github.com/pstadler/ticker.sh/issues/37
[hnf]: https://news.ycombinator.com/item?id=42919378
