# Backtesting

`stockwise backtest` replays a strategy over daily price history and reports
what it would have made **after trading costs**. It can test one stock, a
portfolio of stocks sharing one pot of capital, every member of an NSE
index, or run a walk-forward test or a purged cross-validation that tunes
parameters on some data and scores them only on data they did not see.
Strategies are small TOML files; the six built-ins are files too.

> Backtests describe the past. They are not predictions and not financial
> advice — see [DISCLAIMER.md](../DISCLAIMER.md).

## Quick start

> **Guide:** [Backtest and practise on past markets](guide-practice.md) walks through a backtest and a replay.

```bash
stockwise backtest INFY -s macd                     # one stock, 2 years, Indian delivery costs
stockwise backtest TCS -s rsi -P oversold=25        # change a parameter
stockwise backtest AAPL -m us -s sma -p 5y          # US stock, US cost model
stockwise backtest portfolio TCS INFY HDFCBANK -s sma --rebalance monthly
stockwise backtest walkforward RELIANCE -s rsi --train 1y --test 3mo
stockwise backtest cpcv RELIANCE -s rsi -p 10y      # purged cross-validation and PBO
stockwise backtest --universe nifty50 -s sma        # every NIFTY 50 member, then all together
stockwise backtest TCS -s rsi --monte-carlo         # P05/P50/P95 bands of the result
stockwise backtest TCS -s rsi --regime "^NSEI: close > sma(200)"  # enter only in an uptrend
stockwise backtest TCS -s rsi --cash-sweep 6.5      # idle cash earns 6.5% a year
stockwise backtest strategies                       # list built-in and your own strategies
stockwise backtest TCS -s file:my_rules.toml        # your own strategy file
stockwise backtest TCS -s rsi --deploy-paper rsi-tcs  # then forward-test it on paper
```

Every form takes `--json`.

## How a backtest trades

- **Data.** Daily bars from Yahoo Finance for `-p` (default `2y`; `5y` for
  walk-forward). A bar missing any of open, high, low or close is dropped,
  never filled in. Prices are split-adjusted; dividends are not credited.
- **Signals at the close, fills at the next open.** Entry and exit rules are
  checked on each bar's close and filled at the **next bar's open** — the
  first price you could actually trade at. `--fill close` fills at the signal
  bar's close instead (how StockWise 0.3 and earlier filled); it peeks at a price that
  only exists once the bar is over, so it flatters results.
- **Long only, whole shares, by default.** An entry buys as many whole
  shares as the cash allows after costs; an exit sells them all. Cash earns
  nothing (`--cash-sweep PCT` or `[cash]` changes that). If the capital
  can't buy one share the entry is skipped and counted. A strategy file can
  change each of these: see
  [Position sizing, shorts, cash and tax](#position-sizing-shorts-cash-and-tax).
- **Entry and exit on the same bar** cancel: no new position is opened, and
  an open one is closed.
- **Stops and targets** (`stop_loss_pct`, `take_profit_pct` in a strategy
  file) are measured from the entry price and checked against each bar's low
  and high. A gap through the level fills at the open. If one bar touches
  both, the stop is assumed to have hit first. Trailing stops work the same
  way, from the best price since entry.
- **The last bar.** A position still open at the end is sold at the last
  close, with costs, and listed as `still open`.

## Costs

Costs are on by default. `--costs auto` (the default) uses the crypto model
for coins (`-m crypto`, `BTC-USD`), the FX model for currency pairs (`-m fx`,
`USDINR=X`), India delivery for INR stocks, and the US model for everything
else. The Indian presets are refused for coins and currency pairs.

| `--costs` | What it charges |
|-----------|-----------------|
| `in-delivery` | Brokerage ₹20 or 0.1% per order, whichever is lower · STT 0.1% on buys and sells · exchange 0.00297% · SEBI ₹10/crore · GST 18% on brokerage + exchange + SEBI · stamp duty 0.015% on buys · DP charge ₹15.93 per sell |
| `in-intraday` | Brokerage ₹20 or 0.03%, lower · STT 0.025% on sells · exchange, SEBI and GST as above · stamp duty 0.003% on buys · no DP charge |
| `us` | Commission-free; slippage only |
| `crypto` | 0.1% exchange fee per order; 10 bps slippage |
| `fx` | No commission; 2 bps slippage for the spread |
| `none` | Nothing — the gross result |

The stock presets add **5 bps of slippage** per fill: buys fill 0.05% above
the price, sells 0.05% below. Override with `--slippage-bps`, and
brokerage with `--brokerage`: `20` (flat per order), `0.03%` (percent of the
order), or `20,0.03%` (whichever is lower). A Zerodha delivery account is
`--brokerage 0`. Rates are NSE equity rates as of 2025; check your broker's
contract note.

**Worked example** (delivery): buy 100 shares at ₹1,000 and sell at ₹1,100.

| | Buy (₹1,00,000) | Sell (₹1,10,000) |
|---|---:|---:|
| Brokerage | 20.00 | 20.00 |
| STT | 100.00 | 110.00 |
| Exchange | 2.97 | 3.27 |
| SEBI | 0.10 | 0.11 |
| GST | 4.15 | 4.21 |
| Stamp duty | 15.00 | — |
| DP | — | 15.93 |
| **Total** | **142.22** | **153.51** |

The ₹10,000 gross profit keeps ₹9,704.26 — before slippage. A unit test
checks these numbers.

Every report shows the **net** return (after costs), the **gross** return
(the same rules with `--costs none`), and the money paid in costs.

## What the numbers mean

| Metric | Meaning |
|--------|---------|
| Net / gross return | Change in portfolio value with / without costs |
| Buy & hold | The price change over the period (for a portfolio: weighted by the starting weights, no costs) |
| Alpha | Net return minus buy & hold |
| CAGR | Compound annual growth rate; shown for three months of data or more |
| Max drawdown | Largest fall from a peak, on the daily equity curve |
| Sharpe / Sortino | From daily returns of the equity curve, annualised with √252 (√365 for crypto, √260 for FX), risk-free rate 0 |
| Exposure | Average share of the portfolio invested rather than in cash |
| Win rate, avg win / loss | Per round trip, after costs |
| Profit factor | Money made on winners ÷ money lost on losers, after costs |
| Probabilistic Sharpe | The probability that the true Sharpe ratio is above 0, given the number of daily returns and their skewness and kurtosis (Bailey & López de Prado, 2012) |
| Deflated Sharpe | The same probability against the Sharpe ratio that the best of N random parameter sets would show by luck, where N is the number of parameter sets tried (Bailey & López de Prado, 2014). With no grid, N is 1 and it equals the Probabilistic Sharpe |

Both Sharpe probabilities describe this historical sample. They are not a
forecast. The trials behind the Deflated Sharpe are every `[grid]`
combination, plus the reported parameters when they are not one of them,
each run over the same bars with the same costs. A combination that never
trades counts as a trial with a Sharpe ratio of 0. A parameter fixed with
`-P` counts as one value. Trying ideas outside the grid (other
strategies, other symbols) also inflates results, and the number cannot see
those; [CPCV](#purged-cross-validation-cpcv) measures selection bias from
another angle.

### Monte Carlo

`--monte-carlo` (with `backtest SYMBOL`, `portfolio`, `walkforward` and
`--universe`) asks how much of the result was the order and mix of good and
bad days. It draws 2,000 alternative histories from the backtest's own
results, with replacement and a fixed seed (394), so the bands are the same
on every run:

- **Daily returns**: each path draws as many daily returns of the equity
  curve (after costs) as the backtest had.
- **Trades**: each path draws as many closed trades as the backtest had,
  each as its net P&L after tax over the account's value at the close
  before it opened. Interest on idle cash is left out, and drawdown is
  measured from trade to trade, so it is coarser than the daily one.

For each, the report shows P05, P50 and P95 of the final equity, CAGR (when
the backtest spans three months or more) and maximum drawdown, and the share
of paths that end below the starting capital. The draws are independent, so
streaks and volatility clusters are broken up; the bands show the spread
that luck and order alone could give the same edge, not a forecast.

## Portfolio backtests

```bash
stockwise backtest portfolio TCS INFY HDFCBANK RELIANCE -s sma
stockwise backtest portfolio TCS INFY -s rsi --weights 0.7,0.3
stockwise backtest portfolio AAPL MSFT NVDA -m us -s macd --weights inverse-vol --rebalance monthly
```

Each symbol gets a sleeve of the capital — its weight — and trades the
strategy on its own; a flat sleeve holds cash. The report adds a per-symbol
table: trades, win rate, net P&L, **contribution** (sleeve P&L as a percent of
starting capital; the contributions add up to the total return), and how
often the symbol was held.

- `--weights equal` (default), explicit weights (`0.5,0.3,0.2`, normalised,
  one per symbol), or `inverse-vol`: weight ∝ 1 ÷ volatility of the last 63
  daily returns, computed at each rebalance from data before that day.
  `inverse-vol` needs `--rebalance`.
- `--rebalance none|monthly|quarterly`: on the first trading day of each
  month or quarter, at the open, overweight positions are trimmed, cash is
  moved between sleeves, and underweight positions are topped up, so every
  sleeve is back at its weight. Drifts under 1% are left alone. Trades pay
  costs as usual.
- Symbols are aligned by date; a symbol with no bar on a day keeps its last
  price. Every symbol must trade in the same currency and use the same cost
  model (stocks and coins can't share a portfolio backtest unless you pass
  one `--costs`).

## Walk-forward

A single backtest picks parameters with hindsight. Walk-forward avoids that:

```
history:  |----- train 1 -----|- test 1 -|
                    |----- train 2 -----|- test 2 -|
                              |----- train 3 -----|- test 3 -|
```

For each window, every parameter combination in the strategy's `[grid]` is
backtested on the train window; the one with the best Sharpe (among those
that traded) trades the following test window. Only test windows count. The
test windows are chained with compounding capital into one out-of-sample
equity curve, after costs.

Positions carry across windows: the chosen parameters trade from the start of
their train window, so a position they would already hold is open when the
test window starts, and a position open at a window's end is valued, not
sold — only the last window sells at the final close. A trade is listed in
the window it closes in. A trade opened before that window is counted from
the window's start: its entry is the close before the window, and only its
exit costs count, so the out-of-sample win rate, average win and loss hold no
in-sample gain. Trade money scales with each window's capital, like the
equity curve. Switching parameters between windows is assumed to cost
nothing.

```bash
stockwise backtest walkforward RELIANCE -s rsi --train 1y --test 3mo -p 10y
```

- `--train` / `--test` take `90d`, `13w`, `6mo`, `1y`, counted in daily bars:
  for stocks a week is 5, a month 21 and a year 252 trading days; crypto
  trades every day (7, 30, 365); FX years are 260 weekdays. Train needs 20
  bars or more, test 5.
  Windows step forward by the test length; a short final test window is kept
  if it has at least half the test length.
- The report lists each test window with the chosen parameters, in-sample
  return and Sharpe, and out-of-sample return and Sharpe, then the stitched
  out-of-sample result and an **overfitting check**:
  - *Walk-forward efficiency*: out-of-sample annualised return ÷ the average
    in-sample annualised return.
  - **Verdict**: `inconclusive` with fewer than 2 windows or no
    out-of-sample trades; `no edge` if it loses money even in-sample;
    `likely overfit` if out-of-sample loses money, keeps under 30% of the
    in-sample return, or its Sharpe is more than 1.0 lower; `degraded` under
    60% or a Sharpe gap over 0.5; otherwise `robust`.
- A strategy without a `[grid]` has nothing to tune; walk-forward then checks
  how stable fixed parameters are across periods.
- The report ends with the Probabilistic and Deflated Sharpe of the stitched
  out-of-sample curve. The trials are the grid combinations, each run over
  the whole history.

## Purged cross-validation (CPCV)

Walk-forward gives one out-of-sample path: one ordering of history.
Combinatorially purged cross-validation (López de Prado, *Advances in
Financial Machine Learning*, 2018, ch. 12) gives many:

```bash
stockwise backtest cpcv RELIANCE -s rsi -p 10y
stockwise backtest cpcv TCS -s trend_pullback --groups 10 --test-groups 3 --embargo 20
```

1. History after the strategy's warm-up is cut into `--groups` N contiguous
   groups (default 6) of near-equal size, at least 20 bars each.
2. Every choice of `--test-groups` k of them (default 2) is a **split**: those
   k groups are tested, the other N − k train. That makes C(N, k) splits (15
   by default; at most 1,000).
3. Every parameter set of the strategy's `[grid]` is backtested once over
   the whole history, after costs. In each split the set with the best
   Sharpe ratio on the train bars is chosen, and its Sharpe ratio on the test
   bars is out of sample. Sharpe ratios here are annualised from the daily
   returns of the bars in the set; a set that never traded there scores 0.
4. **Purge and embargo.** The `--purge` train bars (default 5) just before
   each test group are dropped, because a position opened there is still open
   inside the test group. The `--embargo` train bars just after each test
   group (default 1% of the bars, rounded up) are dropped too, because their
   returns still depend on positions and indicator values from the test
   group.
5. **Paths.** Each group is tested in C(N − 1, k − 1) splits. Taking the j-th
   of those for every group stitches φ = k/N · C(N, k) complete out-of-sample
   paths through the history (5 by default), each traded with parameters
   chosen without seeing that stretch. The report shows P05, P50 and P95 of
   their Sharpe ratios and returns, and how many have a Sharpe ratio above 0.
6. **Probability of backtest overfitting (PBO)** (Bailey, Borwein, López de
   Prado and Zhu, *The Probability of Backtest Overfitting*, 2017): in each
   split, the chosen set's out-of-sample rank among all sets gives ω = rank ÷
   (sets + 1) and the logit λ = ln(ω / (1 − ω)). PBO is the share of splits
   with λ ≤ 0: the in-sample winner ranked in the bottom half out of sample.
   Near 0, the selection carries over to unseen data; 50% or more, picking
   the best backtest is no better than picking at random. With `--test-groups`
   equal to half of `--groups` this is the paper's CSCV estimate. A strategy
   without a `[grid]` has nothing to select, so it has no PBO.

The report lists each split with its test groups, the chosen parameters, and
the in- and out-of-sample Sharpe and rank. `--csv` prints the splits.
Positions switching parameters between groups of a path is assumed to cost
nothing.

## Universe backtests

```bash
stockwise backtest --universe nifty50 -s sma
stockwise backtest --universe banknifty -s rsi -p 5y --csv
```

`--universe` runs the strategy over every member of an NSE index (`nifty50`,
`niftynext50`, `nifty100`, `banknifty`, `niftyit`, `nifty500`, `midcap150`,
`smallcap250`; members from NSE, as in `screen --universe`). The BSE-wide
`bse` and `all` are refused: thousands of stocks are too many to fetch for a
backtest.

- **Each member alone.** Every member is backtested on its own with the
  whole capital, exactly as `backtest SYMBOL` would. The report lists them
  best first, with net and buy-and-hold return, Sharpe, max drawdown, trades
  and win rate, and sums them up: the share of members that made money and
  that beat buy and hold, the median and mean return, the median buy-and-hold
  return, Sharpe and drawdown.
- **All together.** The members then trade as one equal-weight portfolio
  through the same engine as `backtest portfolio ... --weights equal`: each
  gets a sleeve of capital ÷ members and trades its own signals, without
  rebalancing. With whole shares, a sleeve smaller than one share's price
  skips its entries (counted); raise `--capital` for a large index.
- Members with fewer bars than the strategy needs, no price history, or
  prices in another currency are skipped and listed.
- **Survivorship bias.** The member list is today's. Stocks that left the
  index or were delisted during the period are not in it, so results lean
  towards survivors.

`--csv` prints one row per member. `--monte-carlo` applies to the
equal-weight portfolio.

## Paper deployment and drift

A backtest tells you how a strategy did. `--deploy-paper NAME` keeps trading
it **on paper** from now on, so you can see whether it still behaves like its
backtest before any real money is involved.

```bash
stockwise backtest TCS -s rsi --deploy-paper rsi-tcs   # backtest, then deploy on paper
stockwise worker start                                 # advances it after each close
stockwise sim deploy run                               # ...or advance every deployment now
stockwise sim deploy list
stockwise sim deploy show rsi-tcs
stockwise sim drift rsi-tcs                            # live results vs the backtest
```

- **What is copied.** The strategy's rules (the TOML text itself, so editing
  the file later changes nothing), the `-P` values, the symbols and market,
  `--fill`, the cost model with `--costs`, `--brokerage` and
  `--slippage-bps`, `--capital`, and for `backtest portfolio` the weights and
  rebalancing. The backtest's closed bars are kept to warm up the
  indicators. `backtest walkforward` can't be deployed (its parameters change
  every window), and WASM plugins can't yet.
- **Its own paper account.** Each deployment trades its own capital, apart
  from `sim start` sessions, replays and your portfolio. **No order is ever
  sent to a broker**: the deployment code cannot reach broker or `trade`
  code, and a test checks its imports.
- **Point in time.** A daily bar is used only once its session has closed:
  at the exchange's close for NSE, NYSE and the global exchanges, 24 hours
  after the bar opens for crypto and FX. A session still trading, or a bar
  dated after now, is never seen. Signals are checked at each live bar's
  close and fill by the backtest's rule — the next bar's open (or the signal
  bar's close with `--fill close`) — with the same slippage and charges. The
  first order can come only from the first bar that closes after you deploy.
- **Advancing.** The worker (`stockwise worker start`) looks every 10
  minutes, and each cron pass (`stockwise worker run --once`) looks once; a
  deployment is advanced once a new bar of its own has closed.
  `stockwise sim deploy run [NAME]` does it now. Bars are stored once and the paper account is
  recomputed from them, so running twice over the same bars changes nothing
  and never fills twice, and a later revision at the data source can't
  rewrite a past fill. A deployment whose worker was off catches up bar by
  bar. One exception: when the source starts quoting the stored days more
  than 10% away from what was stored (a split or bonus issue), the stored
  history is restated by that factor, the way a broker adjusts a position;
  `sim deploy show` lists each restatement.
- **Live bars are as traded.** A dividend paid after deploying is not
  credited to the paper account.
- `stockwise sim deploy stop NAME` stops a deployment and keeps its account
  for `show` and `drift`; `stockwise sim deploy remove NAME` deletes it.

### Drift

`stockwise sim drift NAME` compares the live paper account with the
backtest:

| Metric | Degraded when |
|---|---|
| Return | below the backtest's P05 equity cone at this many bars |
| Sharpe | below P05 |
| Max drawdown | deeper than P95 |
| Win rate | below P05 (after 5 closed live trades) |
| Avg slippage | above P95 (after 5 signal fills) |

The ranges come from 2,000 bootstrap paths that redraw the backtest's daily
returns, after costs, for as many bars as the live sample has, so a short
live sample gets a wide range. Win rate and slippage redraw the backtest's
trades and fills the same way. The seed is fixed (406), so the ranges are
the same on every run; the equity cone for the first 252 bars is computed
once, when deploying, and stored with the deployment. Slippage here is
decision-to-fill: the fill price after modelled slippage against the signal
bar's close, in basis points, positive when it cost you, so overnight gaps
count.

Under 20 live bars there is no verdict: `sim drift` says there is not enough
live data instead of guessing. With notifications set up (see
[guide-alerts.md](guide-alerts.md)), the worker sends one notice when a
deployment turns degraded, and another only after it has recovered and
degraded again. A degraded verdict says live results fall outside what the
backtest saw — often a change of market regime. It is a statistical flag,
not a signal to buy or sell.

## Strategy files

`-s` takes:

1. A built-in: `rsi`, `macd`, `sma` (`sma_crossover`), `bb` (`bollinger`),
   `vwap`, `mr` (`mean_reversion`).
2. The name of a file in your strategies folder: `-s trend_pullback` loads
   `trend_pullback.toml` from
   - `strategies/` next to your config file — `stockwise config path` shows
     where that is (`~/Library/Application Support/stockwise/` on macOS,
     `~/.config/stockwise/` on Linux, `%APPDATA%\stockwise\` on Windows), or
   - `$STOCKWISE_HOME/strategies/` when `STOCKWISE_HOME` is set.

   `stockwise backtest strategies` prints the folder it uses.

   Built-in names win over files of the same name. A `NAME.wasm` plugin in
   the folder is found too (after `NAME.toml`).
3. A path: `-s file:path/to/rules.toml` (or any path ending in `.toml`).
4. A WASM plugin: `-s wasm:path/to/strategy.wasm` — see
   [WASM plugins](#wasm-plugins). Needs a build with `--features wasm-plugins`.

The built-ins live in [`examples/strategies/`](../examples/strategies/) next to
three more examples (`trend_pullback`, `breakout`, `trend_trail`) — copy one to start.
`stockwise backtest strategies` lists everything and checks your files;
`stockwise backtest strategies FILE...` checks specific files. Both exit 1 if
a file has errors.

### Format

```toml
name = "trend_pullback"                 # optional; defaults to the file name
description = "Buy RSI dips above the 200-day average"
entry = ["close > sma(200)", "rsi(14) < $dip"]   # all must hold
exit = "rsi(14) > 70 or close < sma(200)"
stop_loss_pct = 8                       # optional, from the entry price
take_profit_pct = 15                    # optional

[params]                                # numbers, used as $name
dip = 35

[grid]                                  # optional: values walk-forward tries
dip = [30, 35, 40]
```

| Key | |
|-----|---|
| `entry` | A condition, or a list of conditions that must all hold. Required |
| `exit` | Same. Optional when `stop_loss_pct`, `take_profit_pct` or a trailing stop is set |
| `stop_loss_pct` | Exit when the price falls this far below the entry (0–100) |
| `take_profit_pct` | Exit when the price rises this far above the entry |
| `[params]` | Default parameter values; override with `-P name=value` (repeatable). A `-P` value also fixes that parameter for walk-forward |
| `[grid]` | For each parameter, the values walk-forward tries (at most 500 combinations) |
| `trailing_stop_pct`, `trailing_atr_mult`, `atr_period`, `[position]`, `[cash]`, `[tax]` | Optional; see [below](#position-sizing-shorts-cash-and-tax) |
| `[regime]` / `[[regime]]` | Optional entry filters on another symbol or a weekly timeframe; see [Regime filters](#regime-filters) |

Unknown keys are errors, so a typo like `stop_los_pct` is caught.

### Position sizing, shorts, cash and tax

All of these are optional. A file that sets none of them trades exactly as
before: long, all of the cash, whole shares, no interest, no tax.
[`examples/strategies/trend_trail.toml`](../examples/strategies/trend_trail.toml)
uses most of them.

```toml
trailing_stop_pct = 10        # exit 10% below the highest high since entry
trailing_atr_mult = 3         # or: 3 × ATR below it (a Chandelier exit)
atr_period = 14               # ATR length for trailing_atr_mult and atr-risk

[position]
side = "short"                # "long" (default) or "short"
sizing = "atr-risk"           # "all-in" (default), "fixed-fraction" or "atr-risk"
# fraction_pct = 25           # fixed-fraction only: share of the sleeve per entry
risk_pct = 1                  # atr-risk: share of the sleeve lost on an adverse move ...
atr_mult = 2.5                # ... of atr_mult × ATR (default 2)
fractional = true             # buy fractions of a share, down to 0.000001
borrow_rate_pct = 3           # short only: yearly fee on the value borrowed

[cash]
yield_pct = 6.5               # yearly interest on idle cash

[tax]
country = "in"                # "in", "us" or "uk": rates from `stockwise tax`
short_term_pct = 20           # or set the rates yourself (these override country)
long_term_pct = 12.5
long_term_days = 365          # days held before a gain is long-term
```

| Key | |
|-----|---|
| `trailing_stop_pct` | Exit when the price falls this percent from the highest high since entry (rises from the lowest low, for a short). 0–100 |
| `trailing_atr_mult` | Exit at the highest high since entry minus this many ATRs (plus, for a short). The ATR is the one known at the previous close |
| `atr_period` | ATR length, 1–1000. Default 14 |
| `[position] side` | `long` (default) or `short`: an entry signal sells short and an exit buys back |
| `[position] sizing` | `all-in` (default): all of the sleeve's cash. `fixed-fraction`: `fraction_pct` percent of the sleeve's value. `atr-risk`: shares = sleeve value × `risk_pct` ÷ (`atr_mult` × ATR), capped by the cash |
| `[position] fractional` | `true` allows fractional quantities (US shares, ETFs, crypto). Default `false`: whole shares |
| `[position] borrow_rate_pct` | Yearly fee for borrowing shares, charged each calendar day on the previous close's value. Needs `side = "short"` |
| `[cash] yield_pct` | Yearly interest on cash not in a position, compounded per calendar day. `--cash-sweep PCT` sets it from the command line (and replaces the file's) |
| `[tax] country` | Short- and long-term rates and holding period from StockWise's tax engine: India 20% / 12.5% after 12 months, US 37% / 20% after 12 months, UK 24% |
| `[tax] short_term_pct`, `long_term_pct`, `long_term_days` | Your own rates and holding period; they override `country`. Without `country`, both rates are needed and `long_term_days` defaults to 365 |

How they trade:

- **Trailing stops** move only after a bar closes: the bar that makes a new
  high is checked against the level from before it. A gap through the level
  fills at the open. With a fixed stop as well, whichever level is tighter
  applies; the exit reason is `trailing-stop` or `stop-loss`.
- **ATR sizing** uses the ATR at the signal bar's close. Until the ATR has
  `atr_period` bars, entries are skipped and counted. The size is a risk
  budget only; set a stop (for example `trailing_atr_mult` equal to
  `atr_mult`) for the exit.
- **Shorts** are fully backed by cash: a sleeve can short at most its own
  value, with no leverage. The sale proceeds stay in the sleeve and earn no
  interest. Equity marks the short to the close each day. Stops sit above the
  entry and targets below it. Costs are charged as for a sell on entry and a
  buy on exit. Borrow fees count as costs, in the trade's `costs` and in
  `costs.borrow`. `--rebalance` is refused for a short strategy.
- **Cash interest** is credited before each day's open for the calendar days
  since the last bar, so weekends count. It shows as *Interest on Idle Cash*
  and in JSON as `cash_interest`. It is not part of any trade's P&L.
- **Tax** is taken from cash when a round trip closes with a gain after
  costs. A loss is kept and set off against later gains in the same symbol;
  the holding period runs from the first buy to the final sale. Allowances
  and exemptions (such as India's ₹1.25 lakh) are left out, so this is an
  upper bound on the drag. The trade's `net_pnl` stays before tax; its `tax`
  field and `tax_paid` in JSON hold the tax.
- **Gross return** leaves out trading costs, borrow fees and tax. Interest
  stays in.

### Regime filters

A regime filter is a condition that must hold at a bar's close for that
bar's entry signal to count. It never blocks an exit. One `[regime]` table,
or several `[[regime]]` tables that must all hold:

```toml
[[regime]]
symbol = "^NSEI"                   # NIFTY 50 above its 200-day average
condition = "close > sma(200)"

[[regime]]
symbol = "^INDIAVIX"               # and India VIX below 25
condition = "close < 25"

[[regime]]
timeframe = "weekly"               # and the stock's own weekly trend is up
condition = "close > sma($weeks)"
```

| Key | |
|-----|---|
| `condition` | A condition in the [usual language](#conditions), evaluated on the regime series. `$params` from `[params]` work, and `[grid]` tunes them like any other |
| `symbol` | The symbol whose daily bars the condition reads, e.g. `^NSEI`, `^INDIAVIX`, `^GSPC`, `NIFTY` (resolved as on the command line). Leave it out to read the traded symbol's own bars |
| `timeframe` | `daily` (default) or `weekly`: weekly bars (Monday to Sunday) built from the daily ones |

- **Daily**: a day sees the regime symbol's bar of the same date, or its last
  bar before that date when it did not trade that day. With the default
  next-open fills, the order is placed after both closes. With `--fill
  close` a regime symbol that closes later than the traded one (a US index
  for an Indian stock) is a few hours of look-ahead.
- **Weekly** (multi-timeframe confirmation): a day sees the last *finished*
  week, never the week in progress, so a weekly condition confirms a daily
  entry with no look-ahead. A weekly look-back counts as five daily bars.
- Until a regime series has enough bars for its indicators, the filter is
  off and entries are blocked. The regime symbol's history is fetched for a
  longer period than `-p` (2y → 5y, 5y → 10y, longer → max) so a 200-day
  average has a value from the start. Its prices are as traded, not adjusted
  for dividends.
- `--regime FILTER` (repeatable) adds filters from the command line:
  `"CONDITION"` reads the traded symbol, `"SYMBOL: CONDITION"` another one,
  and `weekly` before the colon picks weekly bars: `--regime "^NSEI: close >
  sma(200)" --regime "weekly: close > sma(10)"`.
- The report shows the filters and how many entry signals they blocked
  (`regime_blocked_entries` in JSON). Walk-forward, CPCV and `--universe`
  apply them to every parameter set and member.
- `--deploy-paper` takes filters on the traded symbol only, and not from
  `--regime` (the deployment copies the strategy file); `intraday -s` too.

### Conditions

A condition compares two values:

| Operator | True on a bar when |
|----------|--------------------|
| `<` `<=` `>` `>=` | the comparison holds |
| `a crosses_above b` (or `crosses above`) | `a > b` on this bar and `a <= b` on the previous one |
| `a crosses_below b` (or `crosses below`) | `a < b` on this bar and `a >= b` on the previous one |

Combine conditions with `and`, `or`, `not` (or `&&`, `||`) and parentheses.
Values can be numbers, `$params`, the series below, and `+ - * /` between
them: `close < sma(20) * (1 - $band_pct / 100)`. Keywords and indicator names
are case-insensitive; parameter names are not. One condition can have up to
256 numbers, names, operators and parentheses; split a longer one into several
entries of `entry` or `exit`.

| Series | |
|--------|---|
| `close` `open` `high` `low` `volume` | The bar's prices and volume |
| `sma(n)` `ema(n)` | Moving averages of the close |
| `rsi(n)` | Wilder RSI of the close |
| `atr(n)` | Average true range |
| `macd` `macd_signal` `macd_hist` | MACD(12, 26, 9) line, signal line, histogram; or `macd_hist(fast, slow, signal)` |
| `bb_upper(n)` `bb_middle(n)` `bb_lower(n)` | Bollinger Bands, 2 standard deviations; `bb_upper(n, k)` for k |
| `vwap` | Volume-weighted average price from the first bar |
| `highest(n)` `lowest(n)` | Highest high / lowest low of the previous `n` bars (not including this one) |

These are the indicators of `src/technical.rs`; a test checks that every value
matches. Periods are whole numbers from 1 to 1000 and may be `$params`.

While an indicator is warming up it has no value, and a condition that uses
it is neither true nor false — so nothing fires, even under `not`. Division
by zero behaves the same way.

The file is checked before anything runs, with messages that name the file
and the condition:

```
Error: rules.toml: entry "rsx(14) < 30": unknown indicator `rsx`. Available: close, open, ...
Error: rules.toml: `$dip` is used in a condition but not defined under [params]
Error: strategy `rsi` has no parameter `oversld` (it has: overbought, oversold, period)
```

## Strategies in the intraday bot

```bash
stockwise intraday 50000 1.5 -s trend_pullback
```

`intraday -s` adds a strategy file as one more signal next to the bot's nine:
a **Long** vote (strength 70) when its entry rule holds on the latest daily
bar, a **Short** vote (strength 60) when its exit rule holds. The rule gets
its own daily history (one year, or more for slow indicators), so the
built-in signals are unchanged. The vote shows as `Custom rule` in the plan's
strategy list.

Not yet: `daemon intraday` and `sim start` don't take `-s`.

## WASM plugins

**Experimental.** When a strategy needs state or logic that TOML conditions
can't express — a custom indicator, a regime filter, a model — write it in
any language that compiles to WebAssembly and load it with `-s wasm:PATH`:

```bash
cargo install stockwise --features wasm-plugins

cd examples/wasm-strategy-rsi
cargo build --target wasm32-unknown-unknown --release   # rustup target add wasm32-unknown-unknown
cd -

P=examples/wasm-strategy-rsi/target/wasm32-unknown-unknown/release/wasm_strategy_rsi.wasm
stockwise backtest RELIANCE -s wasm:$P -P oversold=25
stockwise backtest portfolio TCS INFY HDFCBANK -s wasm:$P
stockwise backtest walkforward TCS -s wasm:$P
stockwise intraday 50000 1.5 -s wasm:$P
stockwise backtest strategies $P        # check a plugin: name, ABI, parameters
```

A plugin works everywhere a TOML strategy does: single, portfolio and
walk-forward backtests, `-P` overrides, `[grid]`-style tuning, and the
intraday bot's extra vote. Copy it into your strategies folder as
`NAME.wasm` to run it as `-s NAME`; `backtest strategies` lists it with its
declared name and ABI version. `-s wasm:FILE.wat` also loads WebAssembly
text, handy for tiny experiments.

[`examples/wasm-strategy-rsi`](../examples/wasm-strategy-rsi/) is a complete
plugin in Rust with no dependencies: RSI mean reversion with exactly the
built-in `rsi` strategy's signals (a test checks every grid combination).
[`src/backtest/fixtures/level.wat`](../src/backtest/fixtures/level.wat) is the
smallest complete one, in WebAssembly text.

### Sandbox

- **No imports.** A plugin gets no host functions: no WASI, files, network,
  clock or randomness. A module that imports anything is refused at load
  (build for `wasm32-unknown-unknown`, not `wasm32-wasip1`).
- **Fuel.** Each call runs on a budget of about one unit per instruction:
  10 million for a `stockwise_on_bar` call, 50 million for instantiation
  and each setup call. An endless loop stops with an error at the first bar.
- **Memory.** 64 MB of linear memory per instance, one memory, plugin files
  up to 16 MB, and wasmi's strict limits on module structure (functions,
  globals, tables, data segments).
- **Errors, not crashes.** A trap (a Rust panic, an out-of-bounds access,
  division by zero, stack overflow), running out of fuel or memory, or a
  return value outside the ABI ends the command with exit code 1 and a
  message naming the plugin, the call and the bar:

  ```
  Error: loop.wasm: `stockwise_on_bar` on bar 1 of 496 (2024-10-23): ran past its budget of 10000000 instructions for one call — an endless loop?
  Error: src/backtest/fixtures/level.wat: the plugin rejected {"level":0.0} (`stockwise_init` returned 1): level must be a whole number above 0
  ```
- **No look-ahead.** The plugin sees bars one at a time, oldest first, so a
  signal can only depend on the bars before it — the same guarantee as TOML
  rules. Signals take effect as usual: at the next bar's open by default.

### ABI (version 1)

A plugin is a WebAssembly module with these exports. Integers are `i32` /
`i64`; strings cross as UTF-8 in the plugin's exported `memory`, returned as
one `i64` packing `(pointer << 32) | length`.

| Export | Signature | |
|--------|-----------|---|
| `stockwise_abi_version` | `() -> i32` | Required. Returns `1` |
| `stockwise_on_bar` | `(time: i64, open: f64, high: f64, low: f64, close: f64, volume: f64) -> i32` | Required. One call per daily bar, oldest first; returns the signal at that bar's close |
| `memory` | memory | Required by the exports below |
| `stockwise_meta` | `() -> i64` | Optional. Packed pointer/length of the metadata JSON |
| `stockwise_alloc` | `(len: i32) -> i32` | With `stockwise_init`. A buffer of `len` bytes for the parameters |
| `stockwise_init` | `(ptr: i32, len: i32) -> i32` | Optional; required when `params` are declared. Receives the parameters; returns `0`, or anything else to refuse them |
| `stockwise_error` | `() -> i64` | Optional. Packed pointer/length of a message explaining the last refusal or error |

**Signals.** `stockwise_on_bar` returns `0` (nothing), `1` (entry), `2`
(exit) or `3` (both: an exit while holding, nothing when flat — as when a TOML
strategy's entry and exit rules both hold). A negative value is an error
reported by the plugin (with `stockwise_error`'s message); anything else is
refused as bad output. `time` is the bar's start in Unix seconds (UTC);
`volume` may be 0.

**Lifecycle.** At load, StockWise instantiates the module once to check the
exports and their signatures, call `stockwise_abi_version` and read
`stockwise_meta`. Then every price series — each symbol, each parameter set
in walk-forward, each stock the intraday bot scans — gets a **fresh
instance**: `stockwise_alloc(len)`, the parameters written there,
`stockwise_init(ptr, len)`, then `stockwise_on_bar` for each bar. Keep state
in globals; it never leaks between series. Parameter defaults and every
`grid` combination are tried through `stockwise_init` at load, so a plugin
can refuse values up front.

**Metadata** (`stockwise_meta`), every key optional, unknown keys refused:

```json
{
  "name": "rsi-wasm",
  "description": "RSI(14) mean reversion as a WASM plugin",
  "params": { "period": 14, "oversold": 30, "overbought": 70 },
  "grid": { "oversold": [25, 30, 35], "overbought": [65, 70, 75] },
  "lookback": 15,
  "stop_loss_pct": 8,
  "take_profit_pct": 15
}
```

`name` defaults to the file name. `params` and `grid` follow the TOML rules
(names of letters, digits and `_`; at most 500 grid combinations); `-P` sets
a parameter and fixes it for walk-forward. `lookback` (default 0, at most
10,000) is how many bars the plugin needs before its first signal: backtests
refuse shorter histories and the intraday bot fetches enough.
`stop_loss_pct` and `take_profit_pct` work as in TOML.

**Parameters** reach `stockwise_init` as compact JSON: one flat object of
every parameter, names sorted, numbers as JSON numbers —
`{"overbought":70.0,"oversold":25.0,"period":14.0}`. Keys never contain
`,` `:` or quotes, so a small hand-written reader is enough (the example
does this).

### Runtime

Plugins run in [wasmi](https://github.com/wasmi-labs/wasmi) 2.x, a pure-Rust
WebAssembly interpreter. It was chosen over wasmtime because:

- **Size and build time.** With the feature, the release binary grows by
  2.4 MB (12.9 → 15.3 MB on aarch64 macOS): 1.5 MB for wasmi and 0.9 MB for
  the WAT text parser. Its crates add about 35 s of CPU time to a release
  build, mostly in parallel with the rest. wasmtime with Cranelift is several
  times larger, slower to compile, and pulls in a much bigger dependency
  tree.
- **MSRV.** wasmi 2.0 builds on Rust 1.86, well inside StockWise's 1.97.
  wasmtime requires the newest compilers (wasmtime 50 needs 1.97, and each
  monthly release moves that up), which would tie StockWise's MSRV to
  wasmtime's release train.
- **Limits.** wasmi meters fuel deterministically per instruction and
  enforces memory, table and module-structure limits — what a plugin sandbox
  needs. wasmtime's extra features (JIT speed, epoch interruption, WASI) are
  unneeded: a plugin does a few hundred instructions per bar, and has no
  host access.
- **No unsafe host surface.** No imports are linked, the module is validated
  before it runs, and an interpreter cannot jump to plugin-generated machine
  code.

The feature is off by default, so default builds and binaries are unchanged.

## JSON output

`--json` prints one object. Percentages end in `_percent`; money is in the
stock's currency.

- **`backtest SYMBOL`**: `symbol, currency, strategy, period, interval, bars,
  start, end, fill, capital`, the metrics (`start_value, end_value,
  total_return_percent, cagr_percent, max_drawdown_percent, sharpe, sortino,
  exposure_percent, trade_count, win_rate_percent, avg_win_percent,
  avg_loss_percent, profit_factor, costs_paid`), `gross_return_percent,
  buy_hold_return_percent, alpha_percent, skipped_entries`, `costs`
  (`brokerage, stt, exchange, sebi, gst, stamp, dp, slippage, total`),
  `cost_model`, `rules` (the strategy as loaded, with `-P` applied; it has
  an `execution` object when the file sets any v2 option),
  `trades: [trade]`, `equity: [{date, value}]` and `sharpe_test`
  (`{probabilistic_sharpe, deflated_sharpe, trials, expected_max_sharpe,
  skewness, kurtosis, observations}`; probabilities are 0–1 and
  `expected_max_sharpe` is annualised). `cash_interest` and `tax_paid` appear
  when the strategy has `[cash]` or `[tax]`, and `costs.borrow` when it
  shorts with a borrow fee.
  A trade is `{symbol, entry_date, exit_date, qty, entry_price, exit_price,
  gross_pnl, costs, net_pnl, pnl_percent, bars_held, exit_reason}` with
  `exit_reason` one of `signal, stop-loss, trailing-stop, take-profit,
  rebalance, end-of-data`. `qty` is a whole number unless the strategy uses
  `fractional = true`; a trade has a `tax` field when it paid tax.
- **`backtest portfolio`**: the same, with `symbols, weights, rebalance,
  rebalances` and `per_symbol: [{symbol, weight, pnl, contribution_percent,
  trades, win_rate_percent, costs, exposure_percent}]`.
- **`backtest walkforward`**: `symbol, currency, strategy, period, interval, fill,
  capital, cost_model, rules, train_days, test_days, combos`,
  `folds: [{params, in_sample, out_of_sample}]` (each window `{start, end,
  bars, return_percent, annualised_percent, sharpe, max_drawdown_percent,
  trade_count}`), `out_of_sample` (the metrics), `out_of_sample_gross_return_percent,
  out_of_sample_annualised_percent, in_sample_annualised_percent,
  in_sample_sharpe, efficiency, verdict, verdict_reason, sharpe_test, trades,
  equity`.
- **`backtest cpcv`**: `symbol, currency, strategy, period, interval, fill,
  capital, cost_model, rules, groups, test_groups, purge_bars, embargo_bars,
  start, end, bars, combos`, `splits: [{test_groups, params, train_bars,
  test_bars, in_sample_sharpe, out_of_sample_sharpe, out_of_sample_rank,
  logit}]` (test groups numbered from 1; rank 1 is the worst; `logit` is null
  with one parameter set), `paths: [{sharpe, return_percent,
  max_drawdown_percent}]`, `path_sharpe` and `path_return_percent` (each
  `{p05, p50, p95}`), `positive_paths_percent` and `pbo` (0–1, null with one
  parameter set). Sharpe ratios are annualised.
- **`backtest --universe`**: `universe, strategy, period, interval, fill,
  capital, cost_model, rules, members, skipped: [{symbol, reason}]`,
  `summary` (`{symbols, profitable_percent, beat_buy_hold_percent,
  median_return_percent, mean_return_percent, median_buy_hold_return_percent,
  median_sharpe, median_max_drawdown_percent, trade_count}`), `per_symbol:
  [{symbol, start, end, bars, total_return_percent, cagr_percent,
  max_drawdown_percent, sharpe, trade_count, win_rate_percent,
  buy_hold_return_percent, alpha_percent, costs_paid, skipped_entries,
  regime_blocked_entries}]` (the `--csv` columns) and `portfolio` (the
  equal-weight portfolio's metrics, `buy_hold_return_percent, alpha_percent,
  skipped_entries, costs, equity`).
- **New keys, only when used** (every form above that runs a backtest):
  `regime_blocked_entries` (entry signals the regime filters turned off;
  `backtest SYMBOL` and `portfolio`) when the strategy has a regime filter,
  `rules.regime: [{symbol, timeframe, condition}]`, and with `--monte-carlo`,
  `monte_carlo: {seed, paths, daily, trades}` where `daily` and `trades` are
  each `{draws, final_equity, cagr_percent, max_drawdown_percent,
  loss_probability_percent}` (bands are `{p05, p50, p95}`; `cagr_percent` is
  null under three months; `trades` is null without trades). `--cash-sweep`
  shows as `rules.execution.cash_yield_pct` and the interest as
  `cash_interest`.
- **`sim deploy show`** and **`sim drift`** (paper deployments): see the
  shapes in [commands.md](commands.md#scripting-with---json-and---csv).
- **`backtest strategies`**: `{builtin: [{aliases, strategy}], directory,
  user: [{path, ok, strategy | error}], skipped_plugins: [path]}`.
  `skipped_plugins` lists `.wasm` files a build without `wasm-plugins` did
  not load.

For a WASM plugin, `rules` (and `strategy` above) has empty `entry` and
`exit`, the plugin's `params` and `grid`, and `plugin: {abi_version,
lookback}`.

```bash
for s in rsi macd sma bb vwap mr; do
  stockwise backtest INFY -s "$s" --json | jq -r '"\(.strategy)\t\(.total_return_percent)"'
done
```

## Limits

- Shorts are cash-backed only: no leverage, margin calls or F&O. A short
  strategy cannot be rebalanced, and one strategy is long or short, not both.
- Sizing modes `vol-target` and `half-kelly`, portfolio exposure caps, and
  board-lot rounding are not modelled yet.
- Daily bars only. Intraday costs (`--costs in-intraday`) can be applied, but
  positions are still held from one daily bar to another. Weekly bars exist
  only inside a `timeframe = "weekly"` regime filter; signals and fills stay
  daily.
- Regime conditions read one series each; a condition that mixes two
  symbols (`^NSEI` above its average *and* VIX below 25) is written as two
  filters. Point-in-time fundamentals are not in the condition language.
- `--universe` takes today's NSE index members (survivorship bias), Indian
  stocks only. There is no empirical base-rate atlas to compare a result
  with yet.
- Dividends are not credited; symbols that were delisted are not in Yahoo's
  data (survivorship bias).
- WASM plugins are **experimental** and opt-in (`--features wasm-plugins`);
  the ABI may change in a later version, which bumps `abi_version`.
