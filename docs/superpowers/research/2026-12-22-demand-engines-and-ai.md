# Demand research: backtesting engines and finance AI (2026-12-22)

Stock and ETF users (US, India) come first; **[crypto]** marks crypto-only items. V = verified (read from the linked source or API today), I = inferred. A year after an issue link is when it was opened. +N = thumbs-up.

## Repos

Stars: today (GitHub API) against a Wayback snapshot about 12 months back unless dated (V).

| Repo | Then → now | Latest release | First screen (V) | First result (I) |
|---|---|---|---|---|
| backtesting.py | 7.8k → 9.5k | PyPI 0.6.6, 2026-07-22 | logo, `pip install` | 2 min |
| vectorbt | 6.3k → 10.3k | 2026-11-28 | logo, badges | 5 min |
| nautilus_trader | 16.8k → 32.5k | 2026-08-02 | logo, version table | 15+ min |
| Lean | 14.2k → 23.1k | PyPI CLI, 2026-12-21 | banners | Docker, 15+ min |
| yfinance | 26.2k | not checked | not checked | 2 min |
| backtrader | 24.0k | last push 2024-08-19 | not checked | not checked |
| bt | 3.1k | not checked | not checked | not checked |
| openalgo (India brokers) | 3.2k | not checked | not checked | not checked |
| OpenBB (now openbq-org) | 55.6k → 76.8k | 2026-09-30 | hero image, `pip install` | 3 lines |
| FinceptTerminal | 35.0k | 2026-11-18 | product links | installer |
| TradingAgents | 26.8k → 90.9k (2026-07) → 127k | 2026-12-13 | demo GIF, `curl \| sh` | plus LLM key |
| ai-hedge-fund | 43.4k → 65.2k | 2026-11-09 | screenshot | 2 keys |
| Vibe-Trading | 17.3k (2026-07) → 42.2k | 2026-12-18 | badges, star chart | LLM key |
| alpaca-mcp-server | 444 → 1.2k | 2026-11-04 | logo | broker keys |
| StockWise | 4 | 0.8.2, 2026-11-22 | banner, source build | compile first |
| **[crypto]** freqtrade, hummingbot, jesse, barter-rs, hftbacktest | 45.4k→58.2k, 15.6k→21.8k, 7.0k→8.9k, 1.8k→2.4k, 3.4k→5.3k | 2025-12 to 2026-12 | screenshot, banner, video, badges, text | 15+ min or code |

## Events and growth

- OpenBB: [Show HN 2021-02-25, 1,422 points](https://news.ycombinator.com/item?id=26258773), [HN 2023, 182](https://news.ycombinator.com/item?id=35028262) (V). [Company-to-open-source post, 2026-08](https://news.ycombinator.com/item?id=49438450) (V).
- NautilusTrader: [HN 2025-08-06, 208 points](https://news.ycombinator.com/item?id=44810552) (V); it predates the measured year, so it does not explain that doubling.
- TradingAgents: v0.2.4 (2026-04-25) added more model providers; a star surge around then is reported only by [secondary sources](https://www.tmtpost.com/7977510.html). Cause: I.
- Fincept: [Show HN 2025-02, 6 points](https://news.ycombinator.com/item?id=42949949). Most repos here show no large HN hit (V for the searches run). Breakout growth came with LLM agents (I).

## What stock users ask for

- **Many stocks at once**: backtesting.py's top request, +21, open since 2019 ([backtesting.py#20](https://github.com/kernc/backtesting.py/issues/20) (2019)); cross-sectional tests (vectorbt [discussion 620](https://github.com/polakowo/vectorbt/discussions/620)); large universes (nautilus [1415](https://github.com/nautechsystems/nautilus_trader/discussions/1415)). V.
- **Corporate actions**: dividends and reinvestment unclear ([vectorbt#243](https://github.com/polakowo/vectorbt/issues/243) (2021)); dividends added raw to split-scaled prices ([Lean#10284](https://github.com/QuantConnect/Lean/issues/10284) (2026)). V.
- **Benchmarks**: alpha, beta, information ratio ([nautilus_trader#4229](https://github.com/nautechsystems/nautilus_trader/issues/4229) (2026), closed); SPY hardcoded for non-US tickers ([TradingAgents#628](https://github.com/TauricResearch/TradingAgents/issues/628) (2026)). V.
- **Data that keeps working**: yfinance's top issues are Yahoo breakage, +260 ([yfinance#1407](https://github.com/ranaroussi/yfinance/issues/1407) (2023)) and +56 ([#1729](https://github.com/ranaroussi/yfinance/issues/1729) (2023)). StockWise also relies on Yahoo. V.
- **Calendars**: holiday errors are filed as bugs ([Lean#10310](https://github.com/QuantConnect/Lean/issues/10310) (2026)). V, low volume.
- **Walk-forward and robustness**: +95 ([Lean#7031](https://github.com/QuantConnect/Lean/issues/7031) (2023)), Monte Carlo ([freqtrade#2821](https://github.com/freqtrade/freqtrade/issues/2821) (2020)), forward validation ([#7190](https://github.com/freqtrade/freqtrade/issues/7190) (2022)). StockWise has the checks. V.
- **Non-US markets**: A-shares ([ai-hedge-fund#182](https://github.com/virattt/ai-hedge-fund/issues/182) (2025), +12); Indian stocks +1 ([OpenBB#4247](https://github.com/openbq-org/OpenBB/issues/4247) (2023)), and openalgo, built for Indian brokers, has 3.2k stars ([openalgo#448](https://github.com/marketcalls/openalgo/issues/448) (2025)). V.
- **Seeing results**: nautilus's top discussion is visualisation ([245](https://github.com/nautechsystems/nautilus_trader/discussions/245)); bt's top issue is reporting ([bt#235](https://github.com/pmorissette/bt/issues/235) (2020)). V.
- **Fundamentals**: history and point-in-time data matter ([Lean#4890](https://github.com/QuantConnect/Lean/issues/4890) (2020), +17; [OpenBB#7809](https://github.com/openbq-org/OpenBB/issues/7809) (2026); paid data keys annoy ([ai-hedge-fund#365](https://github.com/virattt/ai-hedge-fund/issues/365) (2025)). **Screeners**: title matches are mostly OpenBB bug reports with 0-1 reactions. V.
- **Abandonment as an opening**: backtrader has 24.0k stars and no push since 2024-08 (V); its users may want a successor (I).

## Love, leave, trust

- **Love** (I, from issue praise and growth): quick install, working charts, many integrations.
- **Leave**: broken plots ([backtesting.py#803](https://github.com/kernc/backtesting.py/issues/803) (2022)), perceived abandonment ([#1146](https://github.com/kernc/backtesting.py/issues/1146) (2024); TradingAgents [1706](https://github.com/TauricResearch/TradingAgents/discussions/1706)), crash on first launch ([FinceptTerminal#252](https://github.com/Fincept-Corporation/FinceptTerminal/issues/252) (2026)), random output ([TradingAgents#178](https://github.com/TauricResearch/TradingAgents/issues/178) (2025)).
- **Trust**: no look-ahead, honest fills and costs, out-of-sample scoring ([practitioner post](https://dev.to/tradevodata/how-to-detect-lookahead-bias-in-a-backtest-a-practical-checklist-2cb6), search summary only). For LLM backtests, training-data leakage ([TradingAgents#805](https://github.com/TauricResearch/TradingAgents/issues/805) (2026), [#33](https://github.com/TauricResearch/TradingAgents/issues/33) (2025)). StockWise's ROADMAP admits same-bar-close fills: fix before promoting trust.
- **Shared publicly**: equity curves against a benchmark (ai-hedge-fund README), exportable PDF and CSV reports (Vibe-Trading and TradingAgents READMEs), community leaderboards ([QuantConnect](https://www.quantconnect.com/docs/v2/cloud-platform/community/strategies)). Reddit and X behaviour: not verified.

## AI agents placing trades

- Paper first: ai-hedge-fund offers paper and backtest modes; one request titled "connect with a real wallet" proposes a demo wallet in its body ([ai-hedge-fund#115](https://github.com/virattt/ai-hedge-fund/issues/115) (2025), ). V.
- Destructive tools must be labelled so clients ask first ([alpaca-mcp-server#127](https://github.com/alpacahq/alpaca-mcp-server/issues/127) (2026)); secrets written into `.env` angered a user ([#47](https://github.com/alpacahq/alpaca-mcp-server/issues/47) (2026)). V.
- Prompt injection is a stated concern ([Unite.ai](https://www.unite.ai/agentic-ai-finance-mcp-security-risks/), search summary only).
- [HN commenters on Nautilus](https://news.ycombinator.com/item?id=44810552) joked about losing money automatically. Sentiment: I.

## StockWise findings that block stars

- **The latest release is a different product.** At tag v0.8.2 (2026-11-22) the README sells portfolio review and capital-gains tax. It predates the [2026-12-17 redesign](https://github.com/iamsaquib8/stockwise/blob/main/docs/superpowers/specs/2026-12-17-stockwise-algo-engine-design.md). V.
- v0.8.2 code has monthly and quarterly rebalancing and dividend-inclusive bars (`src/backtest/`); the current engine replays several symbols, but those two were not found. `docs/backtesting.md` still describes them. V for the search.
- So releasing current code removes features stock users want: port them, or say so in the release notes.
- `install.sh` is documented in `docs/install.md`; the README shows only a source build. V.
- `assets/` has `backtest.svg`, `tui.svg`, `demo.tape`; the README shows none. V.

## Needs

| Need | Evidence | Who | Strength | In README? |
|---|---|---|---|---|
| Install and see a result in a minute | [Fincept#252](https://github.com/Fincept-Corporation/FinceptTerminal/issues/252) | all | high | claimed; source build only |
| Multi-stock, portfolio, rebalancing tests | [backtesting.py#20](https://github.com/kernc/backtesting.py/issues/20), [vectorbt 620](https://github.com/polakowo/vectorbt/discussions/620) | stock | high | no |
| Trustworthy fills, walk-forward, overfit check | [Lean#7031](https://github.com/QuantConnect/Lean/issues/7031), [TradingAgents#805](https://github.com/TauricResearch/TradingAgents/issues/805) | all | high | checks yes |
| Visual, shareable report | [nautilus 245](https://github.com/nautechsystems/nautilus_trader/discussions/245), [bt#235](https://github.com/pmorissette/bt/issues/235) | all | medium | no |
| Benchmark comparison | [nautilus#4229](https://github.com/nautechsystems/nautilus_trader/issues/4229), [TA#628](https://github.com/TauricResearch/TradingAgents/issues/628) | stock | medium | no |
| Splits and dividends handled, stated | [vectorbt#243](https://github.com/polakowo/vectorbt/issues/243), [Lean#10284](https://github.com/QuantConnect/Lean/issues/10284) | stock | medium | no |
| Reliable, sourced data, long history | [yfinance#1407](https://github.com/ranaroussi/yfinance/issues/1407) | stock | high | partly; history capped at 500 bars |
| Safe, labelled AI order tools | [alpaca#127](https://github.com/alpacahq/alpaca-mcp-server/issues/127), [#47](https://github.com/alpacahq/alpaca-mcp-server/issues/47) | AI users | medium | paper-only yes |
| Indian market support | [OpenBB#4247](https://github.com/openbq-org/OpenBB/issues/4247), [openalgo](https://github.com/marketcalls/openalgo) | India | medium | yes |
| Local or any LLM | [TradingAgents#26](https://github.com/TauricResearch/TradingAgents/issues/26) (+5) | AI users | low | via MCP hosts |

## Candidates, ranked for stock users (stars per effort, I)

"Roadmap" means [ROADMAP.md](https://github.com/iamsaquib8/stockwise/blob/main/ROADMAP.md) already has it: move it up.

1. **Release the current code, lead with install.sh** (roadmap: packaging): a user could now install the README's product with one line. Small.
2. **Demo GIF and result image at the top** (roadmap #23): a user could now judge StockWise before installing. Small.
3. **`backtest --report out.html`** with equity curve, drawdown, costs and PBO verdict: a user could now share an honest result. Medium.
4. **Buy-and-hold and SPY/NIFTY benchmark** (check v0.8.2 first): a user could now see whether a strategy beat doing nothing. Small.
5. **Next-open fills and paged history** (roadmap 0.9, fills decided): a user could now trust a ten-year stock backtest. Small to medium.
6. **Port portfolio backtests with rebalancing from v0.8.2**: a user could now test a monthly-rebalanced basket. Medium.
7. **Port dividend-inclusive total return from v0.8.2**: a user could now compare returns that include dividends. Medium.
8. **"Is my backtest overfit?" MCP demo** (tool exists): a user could now ask their AI and get the PBO verdict. Small.
9. **State the AI safety contract in the README** (annotations exist in `server.rs`): a user could now see which tools change anything before connecting. Small.
10. **Import daily bars from CSV** (absence not checked): a user could now backtest when Yahoo breaks. Small.

## Not found among the sampled top-reacted issues

1. A new built-in screener.
2. Unattended AI live trading.
3. Survivorship-bias handling (title search across seven repos only).

## Not verified

Reddit and X threads; monthly star curves (stargazer API returned 404; [OSS Insight's API shut down](https://ossinsight.io/blog/ossinsight-is-shutting-down)); install times (not run); causes of growth; survivorship demand beyond titles; Yahoo's adjustment behaviour in StockWise.
