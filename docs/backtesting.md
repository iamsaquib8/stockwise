# Strategies and backtesting

A strategy sees one finished bar at a time and returns orders. `backtest` feeds it saved bars.
[`run`](paper.md#run) feeds it the same kind of bars as they finish. All signals are educational, not advice.

```bash
stockwise backtest sma-cross --symbols AAPL
```

## Built-in strategies

By name, all three only buy first and sell later. A buy takes the strategy's size. A sell closes the whole
position. A strategy file can turn them around, see [selling short](#selling-short).

| Name | Buys when | Sells when | Defaults |
|---|---|---|---|
| `sma-cross` | the fast average crosses above the slow one | it crosses below | `fast` 10, `slow` 30 |
| `rsi-reversion` | RSI is at or below `oversold` | RSI is at or above `overbought` | `period` 14, 30, 70 |
| `breakout` | the close is above the prior `lookback` highs | the close is below the prior lows | `lookback` 20 |

A built-in run by name buys 1 share unless you pass `--size`. A strategy file must set a size.

## Strategy files

```toml
name = "my-sma"
kind = "sma_cross"            # sma_cross, rsi_reversion or breakout
order_qty = "10"              # a string
fast = 5
slow = 20
trailing_stop_pct = "5"       # optional, a string
```

```bash
stockwise backtest ./my-sma.toml --symbols AAPL
```

| Key | For | Meaning |
|---|---|---|
| `name`, `kind` | all | Required, with one [size](#size) key (baskets use weights). `kind` is `sma_cross`, `rsi_reversion`, `breakout`, `rules` or `rebalance` |
| `format_version` | all | Optional, always `1` for now. See [version numbers](stability.md#version-numbers) |
| `fast`, `slow` | `sma_cross` | Window lengths, `fast < slow` |
| `period`, `oversold`, `overbought` | `rsi_reversion` | RSI window and thresholds |
| `lookback` | `breakout` | Channel length |
| `max_extension_atr` | `breakout` | Buy nothing while the close is more than this many `atr(14)` [above its 50-bar average](#breakouts-that-have-run-too-far) (50 days on daily bars), such as `3.0`. Not set by default |
| `trailing_stop_pct` | all but baskets | Sell when a close is this far below the highest close since entry |
| `atr_stop_mult`, `atr_period` | all but baskets | The same, measured in ATRs (`atr_period` 14) |
| `stop_loss_pct` | all but baskets | Sell when a close is this far or more below the price you paid, such as `"8"` |
| `take_profit_pct` | all but baskets | Sell when a close is this far or more above the price you paid, such as `"20"` |
| `exit_after_bars` | all but baskets | Sell after the shares were held for this many bars, such as `10` |
| `wait_after_exit` | all but baskets | After a sale, ignore the buy signals of this many bars, such as `5` |
| `avoid_earnings_days` | all but baskets | Suppress new entries within this many trading days of a known earnings date, such as `3` |
| `exit_before_earnings_days` | all but baskets | Close an open position within this many trading days of a known earnings date, such as `1` |
| `max_positions`, `rank_by` | all but baskets | Hold [at most so many shares](#how-many-shares-at-once) at once, such as `8` |
| `side`, `borrow_rate` | all but baskets | `side = "short"` [sells short](#selling-short), at this cost for a year |
| `max_drawdown_pct` | all | Buy no more once the strategy's money is this many percent [below its best day](#a-limit-on-losses) |

With both stops, the tighter one wins. `exit_after_bars` counts the finished bars of that symbol, from the
one the shares were bought on, and sells at the next open. Whichever exit comes first sells everything. If
the entry conditions still hold then, the next bar buys again. Use a cross or `wait_after_exit` to avoid that.

- **`stop_loss_pct` and `take_profit_pct` count from the average price paid**, without charges. They look at
  closes and sell at the next open, like every stop here. So a target is no limit order, and a stop does not
  promise its price: after a jump the sale can be better or worse.
- **`wait_after_exit` counts the finished bars of that share** from the one it was sold on. It waits
  after every sale of the rule, and not after one by hand. With `1`, only the signal of the day of the sale is
  ignored. Sales are never held back. The report says after how many sales a buy was left out, and `signal check`
  how many days are left.
- **`avoid_earnings_days` and `exit_before_earnings_days` read the local corporate-event calendar** from the
  cache folder (`corporate_events.json`) merged with any local override files (`corporate_events.toml`,
  `corporate_events.csv`, `earnings.toml`, or `earnings.csv`) in your settings or data folder. Everything works
  offline. TOML overrides accept `[[events]]` entries (`symbol`, `date`, optional `kind` and `note`) or an
  `[earnings]` table mapping symbols to arrays of `YYYY-MM-DD` dates; CSV overrides accept
  `symbol,date[,kind[,note]]`. When earnings dates are missing for a symbol, `backtest` prints a warning so
  you know the guardrail did not cover it.

Unknown keys are an error. Ready files are in `examples/strategies/`.

### How many shares at once

A rule that watches a long list buys on its own for each share, until the cash is gone. `max_positions` sets a limit:

```toml
max_positions = 8
rank_by = "return(126)"       # optional: who comes first
```

- Nothing is bought while so many shares are held or ordered.
- **When more shares give a signal on one day than there is room for, the highest `rank_by` comes first.** It takes
  what a [basket](#baskets) takes. Without it, the order of your list decides, and the report says so.
- A sale makes room from the next bar on, as its money does. Sales are never held back.
- The report says how many signals found no room.
- A share that cannot be bought, because it costs too much or a risk limit refuses it, gives its place to the next one.
- `run` waits with its purchases until it has the closing prices of all shares, for up to an hour, and for a minute on
  bars of less than a day. Then it chooses between the others. Sales go at once. All shares must trade in one currency.
- If you stop `run` during that wait, it buys nothing for that day and says so. `run --once` can still decide on it.
- [`signal check`](commands.md#signal) looks at each share alone and does not count this limit.

### Size

Set one of these in a strategy file.

| Key | Meaning |
|---|---|
| `size = "25%"` | Each buy is this share of the account. Above 0%, at most 100% |
| `order_qty = "10"` | Each buy is this quantity |
| `risk_per_trade = "1%"` | A fall to the first stop loses about this share of the account. Needs a stop |

`--size 25%` or `--size 10` replaces the file's size for one run. `size` and `risk_per_trade` round
down to whole shares (8 decimals for crypto) and keep 5% of free cash back, because the order fills
at the next open. After a larger gap up, the part that the cash does not pay for is refused.

### Rules

```toml
name = "my_rules"
kind = "rules"
size = "25%"
entry  = ["sma(20) crosses above sma(50)"]          # all must hold to buy
filter = ["close > sma(200)"]                       # optional, also needed to buy
exit   = [{ any_of = ["rsi(14) > 70", "close < lowest(10)"] }]  # sells everything
trailing_stop_pct = "15"                            # optional
```

A condition is `value compare value`. Compare with `<`, `<=`, `>`, `>=`, `crosses above` or
`crosses below`. Values can use `+ - * /` and brackets. There is no `and`, `or` or `not`: list
conditions, or group them with `any_of`.

| Names | Meaning |
|---|---|
| `open`, `high`, `low`, `close`, `volume` | The current bar |
| `sma(n)`, `ema(n)`, `rsi(n)`, `atr(n)`, `avg_volume(n)` | Include the current bar |
| `turnover(n)` | The average of close times volume over the last `n` bars, in the currency of the symbol |
| `highest(n)`, `lowest(n)` | Highest high and lowest low of the `n` bars before this one |
| `macd`, `macd_signal`, `macd_hist`, each `(fast, slow, signal)` | All three numbers are required |
| `bb_upper(n[, k])`, `bb_lower(n[, k])` | Bollinger bands, `k` is 2 by default |
| `return(n)` | Change of the close over `n` bars (0.10 is 10%) |
| `sharpe(n)` | Rolling mean of bar returns over sample standard deviation for the last `n` bars (`n >= 2`). Not annualized; unknown when volatility is zero |
| `sortino(n)` | Rolling mean of bar returns over downside deviation below zero for the last `n` bars (`n >= 2`). Not annualized; unknown when there are no negative returns |
| `stoch_k(n, k)`, `stoch_d(n, k, d)` | Stochastic oscillator, including the current bar: raw = 100 * (close - LL) / (HH - LL) over the last `n` bars, `stoch_k` is the `k`-bar simple average of raw, `stoch_d` is the `d`-bar simple average of `stoch_k`. Unknown when HH equals LL |
| `dividend_yield` | [Dividends of the last year](#rules-on-dividends) as a part of the close (0.03 is 3%) |
| `revenue_growth`, `earnings_growth`, `roe`, `roce`, `debt_to_equity`, `market_cap`, `earnings_yield`, `book_yield` | [Figures of the company](#rules-on-company-figures) |
| any of these, then `[m]` | The value `m` finished bars ago (`m` is 0 to 1000; `[0]` is the current bar). `highest(5)[1]` is what `highest(5)` was one bar ago. With another symbol, write `[m]` before `of`: `close[1] of ^NSEI` |
| any of these, then `on 1w` | The same on [larger bars](#rules-that-look-at-larger-bars), such as weeks in a test on days |
| any of these, then `of SYMBOL` | The same for [another symbol](#rules-that-look-at-another-symbol) |
| any of these, then `at entry` | In `exit` only: the value on the bar that gave the signal to buy, as in `close < highest(55) at entry`. See [failed breakouts](#breakouts-that-have-run-too-far) |

Conditions are judged on finished bars. While an indicator warms up, its condition is false. Exits
win over entries on the same bar. After a stop, a level such as `close > sma(200)` can buy again on
the next bar; use a cross to avoid that.

### Breakouts that have run too far

A rule that buys strength can buy too late: on the third day of a jump, far above every average. And a breakout can fail, which
means that the price closes back below the level it broke. `examples/strategies/breakout_guarded.toml` has a guard for each:

| Guard | Rule | Why |
|---|---|---|
| Do not chase | `close < sma(50) + 3 * atr(14)` and `close < highest(55) + 1 * atr(14)` | The price is still near its average and near the level. An ATR is the average range of a day, so this means the same for a calm and a wild share |
| A tight base | `highest(20) - lowest(20) < 4 * atr(50)[1]` | The days before were quiet. `highest` and `lowest` leave the current bar out already |
| Sell a failed breakout | `close < highest(55) at entry` in `exit` | The reason for the purchase is gone. Without it, the plain rule waits for a 20-day low |

**`at entry`** is the value of a price or an indicator on the bar that gave the signal to buy. `highest(55)` alone rises with the price after the
purchase; `highest(55) at entry` stays. It works in `exit` of `kind = "rules"`, also behind `[m]`, `on` and `of`. It is unknown, and so no
reason to sell, for a position that you opened yourself, or that is older than the prices `run` loads at its start. The same is true for one that
you approved from the queue of `run --propose`, until you start `run` again. Keep another exit beside it.

`breakout` has the first part of the first guard as a setting: `max_extension_atr = 3.0`.

**None of these is a default, because they did not earn it.** We tested them on 12 large US and 16 large Indian shares, with charges, and wrote down
before the test what would count as better. From 2017 to 2026:

| | Win rate | Average loss | Largest drawdown | Trades | Return a year | Sharpe |
|---|---|---|---|---|---|---|
| US, `breakout.toml` | 43% | -6.3% | 24.2% | 164 | 8.6% | 0.72 |
| US, `breakout_guarded.toml` | 30% | -2.8% | 9.2% | 23 | 0.1% | 0.06 |
| India, `breakout.toml` | 39% | -7.3% | 28.0% | 216 | 6.4% | 0.54 |
| India, `breakout_guarded.toml` | 20% | -1.9% | 8.9% | 59 | 3.4% | 0.66 |

- **The guards do what they say:** a bad trade loses less than half as much, and the largest drawdown is a third.
- **They also leave out most of the good breakouts.** The money is then in cash most of the time, 95% of it in the US test. In the ten years before, the guarded
  file lost a little money in both markets.
- 23 trades in ten years are too few to judge, and the lists hold [companies that did well](#the-trap-of-todays-list).

The cap on a basket was no clear help either: it did better in India and worse in the US. All twelve variants and the rule for deciding are in the
[design](superpowers/specs/2027-01-02-breakout-guards-design.md). To see how far a price has run without changing a rule, look at the
[extension](commands.md#how-far-a-price-has-run) that `signal check` shows.

### Rules that look at larger bars

Put `on` and a bar size behind a price or an indicator. This buys a daily breakout only while the last weekly close is
above its 30-week average:

```toml
entry = ["close > highest(20)"]
filter = ["close on 1w > sma(30) on 1w"]
```

```bash
stockwise backtest examples/strategies/weekly_trend.toml --symbols RELIANCE.NS
```

- **A larger bar counts only for bars that begin after it is over.** From Monday to the last session of the week the rule
  sees the week before, also on Friday's close. So it never knows anything of the future, and `run` decides as a backtest
  does. After a week that ended on a Thursday, the next session is the first that sees it.
- The size must be larger than that of the test: `1w` in a test on days, and `5m`, `15m`, `30m`, `1h`, `1d` or `1w` in
  one on smaller bars. A smaller one is refused.
- Everything behind the name is counted in the larger bars: `close[1] on 1w` is the weekly close of one more week ago.
- With another symbol, write `on` before `of`: `sma(40) on 1w of ^NSEI`.
- Weeks are the same as with [`--resolution 1w`](#bar-sizes). The first one of the prices is left out, because its
  beginning can be missing.
- **It needs many earlier prices.** `sma(30) on 1w` needs 31 weeks from before the test, about seven months. StockWise
  loads them by itself, so a test over one year downloads most of the year before as well.
- It works wherever a rule can look at another symbol, so not in alerts.

### Rules that look at another symbol

Put `of` and a symbol behind a price or an indicator. This buys only while the Nifty 50 is above its
200-day average:

```toml
filter = ["close of ^NSEI > sma(200) of ^NSEI"]
```

```bash
stockwise backtest examples/strategies/market_filter.toml --symbols RELIANCE.NS
```

- The other symbol is not traded, and it may have another currency or exchange. A space or a bracket ends
  its name. Write the exact symbol, such as `^NSEI` or `^GSPC`.
- **A bar of the other symbol counts only once it has ended.** When Mumbai closes, New York has not even
  opened, so a rule on `^GSPC` sees the close of the day before. Shares that close at the same moment as the
  other symbol see that day's close.
- On a day without a bar of the other symbol, its last value stays. Before its indicators are ready, the
  condition is false. The report says so when its earlier bars are too few, or its prices end early.
- Its bars have the size of the test, so with `--resolution 1h` `sma(200)` is 200 hours. They come from the
  default feed, also with `--own-prices`.
- It works in `entry`, `exit`, `filter`, `hold_if` and `rank_by`, not in alerts. [`signal check`](commands.md#signal) decides the
  same, but gives no answer when a price of the other symbol is missing. `--cpcv` tries other windows
  for it too.
- `run` waits up to an hour after the close when the other symbol's bar is late: 20 seconds for minute bars, half an
  hour for bars of 5 minutes to an hour, and two days for weekly ones. Then it decides with the bar before and says so.

### A score of several values

A basket can rank by several values at once:

```toml
name = "trend_and_calm"
kind = "rebalance"
every = "month"
top = 10
keep = 20
rank_by = "score"
hold_if = ["close > sma(200)"]

[score]                           # at the end of the file
"return(126)" = "60%"
"-atr(20) / close" = "40%"        # the minus puts small swings first
```

- **Each part becomes a place.** On the day of the choice, the symbol with the highest value of a part gets 100 and the lowest 0, among all symbols that passed the
  conditions. The score adds the places by their weights, which are 100% together. So one extreme value cannot decide.
- **Without one part there is no score**, and the symbol is not chosen. Nothing is filled in for it.
- **It is a way to sort, and no prediction.** Whether a high score was worth anything is another question, and
  [`screen score`](commands.md#did-a-high-rank-do-better) answers it. The weights are yours, and StockWise does not look for good ones.
- `--cpcv` also tries nearby weights: each part at half of its weight and at one and a half times it.

### Rules on dividends

`dividend_yield` is everything that went ex-dividend in the 365 days up to a bar, divided by its close:

```toml
hold_if = ["dividend_yield > 0.03"]
rank_by = "dividend_yield"
```

- **A dividend counts from its ex-date**, so a test never uses one early. Special dividends count like all others. Paper accounts (`stockwise run` and `run --once`) credit ex-date cash dividends using the same rule.
- **Unknown is not zero.** When the source does not have the dividends of the whole year, the condition does not hold, and the
  backtest names the share. A share that paid nothing has 0.
- **An index or a coin pays none.** A [screen](commands.md#screen) says that the rule does not apply to it, and a backtest never buys it.
- It works in `backtest`, `screen`, `compare`, `run --once` and `compare_paper_run` of the AI server, not yet in a `run` that stays on, `signal check`, alerts and `run_backtest` of the AI server. It takes no
  `[m]`, `on` or `of`. Your own prices and those of a CSV file have no dividends, so it is refused with `--own-prices`.
- **A high figure is often a warning.** It rises when the price falls, and the price falls when people expect a smaller dividend.

### Rules on company figures

Rules can use what a US company filed with the SEC, and for all others what you load from [a file](#company-figures-from-a-file):

```toml
hold_if = ["revenue_growth > 0.15", "roe > 0.15", "debt_to_equity < 1"]
```

| Name | Meaning |
|---|---|
| `revenue_growth`, `earnings_growth` | The last four quarters against the four before (0.15 is 15% more). Earnings are net income |
| `roe` | Net income of the last four quarters divided by the equity |
| `roce` | Operating income of the last four quarters divided by capital employed (total assets minus current liabilities) |
| `debt_to_equity` | Long-term debt with the part that is due soon, and short-term borrowing where it is reported, divided by the equity |
| `market_cap` | Shares of the company times the close |
| `earnings_yield`, `book_yield` | Net income of four quarters, and equity, divided by `market_cap`. 0.05 is a price of 20 times the earnings |

**The SEC wants to know who asks.** Put a mail or web address at the top of your settings. StockWise never fills it in, and sends it to the SEC only:

```toml
sec_contact = "Your Name you@example.com"
```

- **A figure counts from the day after it was filed**, and with the value that it had then. A later correction counts from the day
  after it was filed. So a test never knows a figure early.
- **Missing stays missing.** A condition on it does not hold. That happens often: in a look at 5,536 companies, 79% had a revenue figure for 2025 under
  the usual names and about half a figure for debt. Banks often report no revenue. No figure for debt can mean no debt, but does not say so.
- **No growth from a loss.** When the four quarters before were at zero or below, there is no growth figure. With negative equity there is no `roe` and no
  `debt_to_equity`. With non-positive capital employed there is no `roce`.
- **Several classes of shares**, as Alphabet and Berkshire Hathaway have: the SEC's answer has no single number of shares, so `market_cap` and the two yields are
  missing.
- **A split on the day for which the number of shares was given** is taken to be in that number already. If it is not, `market_cap` is too small and the two
  yields are too large by that split, until the next report.
- **After 400 days without a report** the figures of a company end.
- **Funds, indices and coins** have no such figures. A [screen](commands.md#screen) says that the rule does not apply to them.
- **The list of symbols is that of today.** A company that left the market is not found any more, although its filings are still there. So
  [the trap of today's list](#the-trap-of-todays-list) stays.
- It works in `backtest`, `screen`, `compare`, `run --once` and `compare_paper_run` of the AI server, not yet in a `run` that stays on, `signal check`, alerts and `run_backtest` of the AI server. It takes no
  `[m]`, `on` or `of`.

The SEC's answers are kept in the cache folder. StockWise asks at most five times a second, and for a company only when it may have filed something new.
The figures of a new report can come some time after the report itself. Until then the older ones count, and a run at least 12 hours later asks again.

### Company figures from a file

We found no free source for Indian companies that we may use, so you bring the figures, from a service whose terms allow you to:

```bash
stockwise screen figures import my-figures.csv
```

```csv
symbol,roe,revenue_growth,debt_to_equity,period_end,published
AAA.NS,18%,0.25,0.4,2026-03-31,2026-05-10
BBB.NS,9%,,1.2,2026-03-31,2026-05-28
```

- **Columns:** `symbol`, and at least one of the names in the table above. `published`, `period_end`, `kind` (`company` or `fund`) and `industry` can be left
  out. Other columns are not used, and the command names them. An empty cell, `-` or `n/a` is a missing figure.
- **`published` is the day on which everybody could know the figures**, and they count from the day after. Without this column they count from tomorrow on, and a
  backtest of earlier days does not know them. Exports with today's figures rarely have such a day. Do not fill in the end of the period: the figures came
  out weeks later, and the test would know them early.
- **0.15 or 15%** both mean 15%, and 15 means 1500%. Many services write percents without the sign. When at least half of the values of `roe`,
  `earnings_yield` or a growth column are so large, the command says so and loads the file all the same. It cannot tell for `debt_to_equity`, where 2 is usual: look
  yourself whether 40 stands for 40%. Write 1000000 and not 1,000,000. `market_cap` is in the currency of the share, and stays as it is until the next line.
- **A later line replaces an earlier one** of the same symbol from its day on, also where it is empty. A file adds to what is there; `--replace` forgets everything
  first. When a line has a mistake, nothing of the file is loaded.
- **A fund** has no such figures. A line that calls a company a fund ends its figures from that day on, and its earlier days stay.
- **Never mixed.** A share with figures from your file gets none from the SEC, so a US company in it needs no `sec_contact`.

They are in `figures.json` beside `paper.db`. `stockwise screen figures list` shows them. Nothing of them is sent anywhere.

### Selling short

A strategy that sells short borrows shares, sells them, and buys them back later. It gains when the price
falls. This works in backtests only.

```toml
name = "short_trend"
kind = "sma_cross"
fast = 20
slow = 50
size = "25%"
side = "short"
borrow_rate = "3%"            # what borrowing costs in a year, a string
trailing_stop_pct = "10"      # optional
```

- **Signals are turned around.** `sma_cross` sells short when the fast average crosses below the slow one and
  buys back when it crosses above. `rsi_reversion` and `breakout` work the same way. With `rules`, `entry` and
  `filter` say when to sell short, and `exit` when to buy back.
- **Stops are turned around too.** A trailing stop is above the lowest close since the sale. `stop_loss_pct` is
  above the price of the sale and `take_profit_pct` below it. `exit_after_bars` counts as before.
- **`borrow_rate` is required**, because no rate fits all shares. Large US companies often cost less than 1% a
  year. A share that many want to sell short can cost 50% and more. Your broker shows it.
- **You pay the dividends** of the shares you owe.
- **The account has to cover it.** All shares owed together can be worth at most what the account is worth when
  they are sold. The money of the sale is security and pays for nothing else.
- **A large rise ends it.** When the account is worth less than 30% of the shares it owes at a close, everything is
  bought back, from the next open on. When little is traded that takes several bars, and what is left is still
  owed. A jump can still cost more than the account has. The result is then below
  -100%, as it would be for you. Sharpe, Sortino and the drawdown count no changes below zero, and `--monte-carlo`
  ends at -100%.
- **Every [bar size](#bar-sizes) works.** Borrowing goes by nights and not by bars: a week costs seven, and the hours of
  one day cost nothing. The account is judged at each close, so on weekly bars only once a week. A broker would act
  much sooner, so use daily or shorter bars to see how risky such a strategy is.
- **`--fill close` is refused** for these strategies.
- **Not for Indian shares.** In the ordinary cash market a short sale has to be closed on the same day, so such
  a test would show something that nobody can do. It is refused.

The [formulas](methodology.md#selling-short) are in the methodology. The report shows the cost of borrowing and
how often the account was forced to buy back. Buy and hold still means buying: in a rising market a short
strategy is behind it by design. **Timing** compares it with being short by the same average amount all the time.

### Baskets

Many shares, one account, held at target weights.

```bash
stockwise backtest examples/strategies/quarterly_basket.toml --symbols AAPL,MSFT,JNJ,JPM,XOM
```

```toml
name = "momentum_basket"
kind = "rebalance"
every = "month"                   # week, month, quarter or year
drift = "5%"                      # optional; may also replace `every`
top = 4                           # optional: hold the 4 best by rank_by
rank_by = "return(126)"
hold_if = ["close > sma(200)"]    # optional
min_trade = "0.5%"                # default
```

| Key | Meaning |
|---|---|
| `every` | Rebalance once in each new period |
| `drift` | Also rebalance when a holding is this many points of the account away from its target |
| `weights` | `"equal"` (default), or a `[weights]` table at the end of the file, such as `AAPL = "40%"`. At most 100% in total |
| `hold_if` | A symbol that fails gets weight zero until the next rebalance. Needs `every` |
| `min_turnover` | Hold a symbol only if its average turnover of the last 20 bars is at least this: `{ INR = "50000000", USD = "5000000" }`, an amount for each currency. An index has no turnover, so this does not count for it. Needs `every` |
| `top`, `rank_by` | Hold only the best `top` symbols. Needs `every` |
| `keep` | A symbol that is held can stay down to this place, and is not sold as soon as it leaves the `top`. With `top = 10` and `keep = 20`, one on place 14 stays. It still has to meet the conditions, and no more than `top` are held. This saves trades. At least `top` |
| `screen` | `true` makes `run --once` [follow a changing list](paper.md#a-screen-on-paper) and save each choice. It changes no backtest |
| `score` | What `rank_by = "score"` is [made of](#a-score-of-several-values) |
| `min_trade` | Leave out orders below this share of the account |

Sells fill at the next open. Buys are sized at the close of that day and fill at the open after it.
A buy that is refused is tried again the next day.
All symbols share one currency, and can be [coins and shares together](#coins-and-shares-together). Only whole shares are bought, and coins in fractions, never short. Stops, `exit_after_bars` and
`--size` cannot be used. A target above `max_position_weight_pct` (25% by default) is refused, so an
equal-weight basket needs at least four symbols. Put a long list in a text file and use
[`--file`](commands.md#symbols-from-a-file).

[`stockwise screen check`](commands.md#screen) shows what a basket file with `hold_if`, `min_turnover` or `rank_by` would
choose from a list today, and why.

### Coins and shares together

```bash
stockwise backtest examples/strategies/funds_and_coin.toml --symbols VTI,VXUS,BND,COINBASE:BTC-USD
```

Symbols of one currency can be in one test, also when they pay different [charges](methodology.md#costs). Each
order pays those of its own symbol, and `Fees` in the report shows what each cost model charged. Other currencies
are refused, and a dollar is not a USDT.

Coins trade on weekends and holidays, shares do not. So these rules count, in a backtest and in `run`:

- **A basket decides only on a day on which all of its symbols trade**, once the last of them has its close. For a
  coin that is midnight UTC. A month that begins on a Saturday is rebalanced with the prices of Monday. A weekend
  causes no new order, neither for a share nor for a coin, whatever the coin does. `drift` looks again on Monday too.
- **Each order fills at the next open of its own symbol.** Decided on Friday, a coin fills at midnight UTC and a
  share on Monday. Buys are still sized after the sells, on the next day on which all trade.
- **On a Saturday a share is worth its last close**, which is Friday's.
- **Buy and hold puts the same amount in each symbol**, as for every test, whatever the weights of the basket are. With
  four symbols a quarter is in the coin, so it can rise and fall much more than a basket with 5%.
- **Other strategies look at each symbol alone**, so a rule can buy a coin on a Sunday. `size = "25%"` then counts the
  shares at their last close.

What this does to the results is in the [methodology](methodology.md#coins-and-shares-in-one-test): a weekend counts
for the largest drawdown, and not as two quiet days that would make the Sharpe ratio look better.

Two things are refused for coins and shares together: a basket on weekly bars, and `max_positions`.

## How a backtest runs

- Saved bars come from the [vault](data.md) and are refreshed first. Offline, the saved ones are used.
- A first download takes the last 5 years of daily bars (7 days of minute bars). `--from` and
  `--to` choose the range, and `--resolution` the [bar size](#bar-sizes).
- Averages and other indicators are ready on the first day: earlier bars are loaded and shown to the
  strategy without trading. Without `--from`, the first saved bars do this and the test starts after them:
  four times as many as the strategy needs and at least 250, or only as many as it needs when that
  would take half of the history.
  A crossover still waits for the next cross. If there is too little history, a note says so.
- An order decided on a bar fills at the next bar's open. `--fill close` fills at the signal bar's
  close, the price earlier versions used.
- With several symbols, all of a day's opens and fills come before the first close. Signals of the same
  day are handled in the order of `--symbols`, which matters when the cash is not enough for all.
- [Large orders](#large-orders) cost more, and a bar fills only a part of its volume.
- Backtest and paper trading share one set of rules for orders. `run` has [the same volume
  limit](paper.md#the-size-of-an-order).
- Starting cash is 100,000 in the instrument's currency. `--cash 500000` or [your
  settings](paper.md#choose-the-starting-cash) choose another amount, and the report names it.
- A buy gets what the free cash pays for, charges included. The rest is refused and counted. An
  order that fills the moment it is placed, as with `--fill close` or `order buy` at a live price, is
  refused whole. Money from a sale or a dividend counts from the next bar. Buying back a short always
  works. Charges on a small sale can be more than it brings, so cash can end slightly below zero.
- The [cost model](methodology.md#costs) follows the instrument, or [your
  broker](methodology.md#your-brokers-charges) if your settings name one.
- The [risk limits](paper.md#risk-limits) apply. Refused orders are counted, with the setting to change.
- Symbols in one run share one currency. Each pays [its own charges](#coins-and-shares-together).

### A limit on losses

`max_drawdown_pct = "15"` in a strategy file, or under `[risk]` in the settings for all strategies, stops a strategy
that has lost too much: once its money is 15% below its highest value at a close, **it buys no more**. If both
are set, the smaller number counts. `max_daily_loss` looks at one day only, so a small loss every day never reaches
it.

- **Open positions count at their price**, not only closed trades.
- **Sales go on**, also stops and other exits. Purchases that were decided on at that close are cancelled. With
  `--fill close` they have filled at it already, so the limit counts from the next close on.
- **A basket does not rebalance any more** and keeps its shares. A sale that already waits still fills.
- **A strategy that [sells short](#selling-short)** opens no more short positions and still buys back.
- **It stays stopped** for the rest of the test. `run` does the same until you [let it go
  on](paper.md#stop-after-a-long-loss).

The report names the day, and shows the return without the limit beside it. Look at both. A limit that helped in the
past was not chosen for the future, so do not pick the number that fits best. After a fall, a stopped
strategy also misses a recovery.

It measures the whole money of the test, not only the part that is invested. A strategy that has only 10% of the
account in shares reaches it much later than one that has all of it there.

`signal check` does not use the limit and says so: it answers what the rule says today. `--cpcv` compares the parameter
sets without it, because one that stops early trades in no later period.

### Bar sizes

```bash
stockwise backtest sma-cross --symbols AAPL --resolution 1h
stockwise backtest sma-cross --symbols RELIANCE.NS --resolution 1w --from 2023-01-02
```

| `--resolution` | A bar is | Built from | Without `--from` |
|---|---|---|---|
| `1m` | one minute | saved as it is | 7 days at first |
| `5m`, `15m`, `30m`, `1h` | a part of a session | saved minutes | all saved minutes, at least the last 29 days |
| `1d` (default) | a session, or a UTC day for coins | saved as it is | 5 years at first |
| `1w` | a week | saved days | 5 years at first |

Only minutes and days are saved, so all sizes come from the same prices, splits included.

- **A bar counts only once it is over.** The strategy sees it then, and its orders fill at the open of the next one.
  An hour or a week that is still running, or whose beginning is missing, is left out. So `--to` on a Wednesday
  ends the test with the week before.
- **Hours begin with the session.** In New York they begin at 9:30, 10:30 and so on, in Mumbai at 9:15, in London at
  8:00 and in Sydney at 10:00, on the clock of the exchange. The last one can be shorter: in New York it has
  30 minutes. Coins have hours of UTC.
- **Prices outside of the regular session are left out**, the closing auctions in India, London and Sydney included. The
  last hour can therefore close at another price than the day.
- **A week ends with its last trading day**, for shares Friday or the day before a holiday. The rare session on a
  Saturday or Sunday belongs to the next week. A week of coins goes from Monday to Sunday in UTC.
- **Too little history is refused.** Yahoo keeps minutes for about 30 days, which is about 140 hours of a US share. A
  strategy that needs 200 bars cannot be tested on that, and the message says from when prices exist. Minutes that you
  saved earlier count too, and so do [your own](data.md#your-own-prices). Coins have more: Binance and Coinbase
  keep years of minutes, and `--from` asks for them.
- **Everything counted in bars** follows the size: `sma(20)` on weekly bars is 20 weeks, `exit_after_bars = 10` on
  hourly bars is 10 hours, and the walk-forward windows are bars too. Sharpe and Sortino ratios are turned into
  [yearly figures](methodology.md#statistics) by the number of bars in a year.
- **Volume.** An order gets up to 10% of the volume of its bar, in a backtest and in `run`. On weekly bars that is 10%
  of a week, all at Monday's open. With large orders that is more than anyone could buy then; `--max-volume 2%`
  makes a backtest come close to a day.
- **Baskets** decide once a day on bars shorter than a day, at the end of the day's first bar. On weekly bars they
  decide once a week, and a week belongs to the month in which it ends.
- **Dividends** inside a week go to whoever held the share since the open of that week.

### Large orders

An order gets at most 10% of a bar's volume, and [costs more the larger it
is](methodology.md#large-orders). For 100 shares of a large company this hardly changes
anything.

```bash
stockwise backtest sma-cross --symbols AAPL --size 25% --max-volume 5%
stockwise backtest sma-cross --symbols AAPL --size 25% --slippage fixed
```

`--slippage fixed` is the older model: one slippage for every size, and every order fills whole.
`--fill close` always uses it.

- **A buy** keeps what it got on its bar. The rest is cancelled, because a later price is a new decision.
- **A sell** goes on at the next opens until everything is sold, also when the signal has gone. Until then
  new buy signals are not acted on.
- **A trailing stop** and `exit_after_bars` give such a sell.
- **A basket** tries the rest of a buy again the next day. It spends the money from a long sell as it
  comes. A new rebalance replaces a sell that has not finished, or not even begun, with one for the
  quantity that is right by then.
- **An Indian share that is locked at its price limit** fills no buy at the upper limit and no sale at the lower one. The
  buy ends and the sale goes on, as above, also that of a stop loss or a target. With `max_positions`, a share that
  cannot be sold keeps its place. The report names these orders. StockWise finds such days [from the daily
  prices alone](methodology.md#indian-shares-at-their-price-limit), so it misses some. `--price-limits off` fills
  the orders, as older versions did.
- **Statistics** count all parts of an order as one trade. Each part pays its own charges. With minute bars
  that is too much, because a broker charges some of them once a day.

`Slippage` in the report names the model. `Volume` says how many orders wanted more than they got, how much
of that was cancelled or is still open, which orders met a price limit, and which symbols have no known volume. A basket orders the rest
again, so there the same shares can count more than once. `volume` in the JSON lists the orders.

## The report

It shows return, largest drawdown, Sharpe, Sortino, trades, fees and time invested, next to
buy and hold and the S&P 500 (the Nifty 50 for Indian shares). A line says what dividends added.

**Timing** says whether the strategy did better than [holding the same average
amount](methodology.md#statistics). In a rising market almost any strategy makes money; this line asks
whether its buying and selling added anything. A score below 95 is no proof. A strategy that
buys once and holds gets no score.

```bash
stockwise backtest sma-cross --symbols AAPL --report aapl.html
```

`--report` also saves one HTML page. `--force` replaces a file StockWise did not write. Besides the numbers above it has:

- **Return by month**, with the year at the end. A `*` marks a month of which the test does not cover every weekday,
  such as the first or the last one. The months of a year multiply to the year's return; they do not add up to it. There is
  no such table for weekly bars, because a week can lie in two months.
- **Result by share**, in a test on several: closed trades and their result after charges, what is still held at the last
  price, and how many percentage points of the return the share brought. All of them add up to the final value. The order is
  that of `--symbols`.
- **The five deepest falls** below an earlier high: the first day, the lowest day, the day on which the high was reached
  again or `not recovered`, the depth and the length in calendar days.

- **Buys and sells on the price**: the closing prices of each traded share, with a triangle that points up for a buy and
  one that points down for a sale. In a test on several shares each one is folded, up to 20. A share with more than 1,000
  fills shows the newest ones and says how many are missing. The prices are adjusted for splits, as in the test. The page
  contains prices of a data source, so keep it for your own use. Shares with prices from
  [Massive](data.md#a-second-source-for-daily-us-prices) get no chart, because its terms do not allow passing them on.
- **Why positions were closed**: the number of sales for each reason, how many had a gain, and their result after charges.
  The reasons are the exit rule, the trailing stop, the ATR stop, `stop_loss_pct`, `take_profit_pct`, the number of bars, a
  rebalance, and what is still open at the end. One order counts once, however many bars it took. When several meet on one
  bar, the fixed stop is named first, then the stop that follows the price, the target, the number of bars and the exit rule.
- **Beside each trade** stands the condition that caused it, such as `close < lowest(10)`. A sale also says how far the
  closing prices went up and down from the average purchase price while the position was held.

`--json` has the numbers under `breakdown`. [`compare`](commands.md#compare) names the condition behind each trade that only `run` or
only the backtest made. A `run` of an older version did not note it.

## Checking for luck

| Option | What it does |
|---|---|
| `--walkforward` | Runs the same settings over rolling train and test windows |
| `--monte-carlo <N>` | Resamples the returns `N` times and prints the 5th, 50th and 95th percentiles |
| `--cpcv` | Tries nearby settings and reports how often the best in-sample set ranks at or below the median out of sample |

None of these proves a strategy will make money.

### Compare several strategies

```bash
stockwise backtest sma-cross breakout ./my-sma.toml --symbols AAPL --cpcv
```

Give several strategies to test them side by side: the same bars, the same first day, the same cash and
costs, each in its own account. The first day is the one that suits the strategy that needs the most
earlier bars, so without `--from` it can be later than in a test of one strategy alone.

**The more you try, the better the best one looks by luck.** So every check counts all of them:

| Part | How it counts |
|---|---|
| `Highest` (always shown) | The strategy with the highest Sharpe ratio, and its [deflated Sharpe](methodology.md#statistics) for the number of strategies compared |
| `--walkforward` | Also chooses the strategy with the highest Sharpe ratio in each train window, and shows what that choice earned in the test window after it |
| `--monte-carlo <N>` | Draws the same bars for all, and shows how often each strategy came first |
| `--cpcv` | Puts the nearby settings of all strategies in one list. The overfitting figure and the deflated Sharpe count every one of them |

This table counts only what is in the command. The tests you made before are counted
[apart from it](#what-you-tested-before).

Each strategy needs its own `name`. `--size` sets the size of all of them, so it does not work with a basket.
`--report` saves one strategy only. In `--json`, `strategies` holds the full result of each.

### What you tested before

Try thirty settings on thirty evenings, and the best of them looks good by luck, just as if you had compared
them in one command. So StockWise keeps a list of your backtests, and a new one says how many **other settings**
you tested before on the same symbols and an overlapping period. It also gives the deflated Sharpe ratio for all of
these tries. `stockwise tested` [shows the list](commands.md#tested).

- **The same settings again count once.** Other rules, another size or another bar size make another try. Other
  costs, another volume limit, `--price-limits`, dividends or a new name do not.
- **The symbols have to be the same ones.** A test on `AAPL` does not count for one on `AAPL,MSFT`.
- **A test with [prices of Massive](data.md#a-second-source-for-daily-us-prices)** is in the list without its results, because nothing with these prices is
  kept outside their own folder. It still counts as a try, but not for how much the results of the tries differ.
- **Tests by an AI app count too**, when it uses the same data folder.
- **A new symbol starts anew.** After [`order rename`](paper.md#new-symbols), tests under the old symbol stay in the
  list and do not count for the new one.
- **It does not know everything.** Tests made on another computer or with another program are missing. So are the
  nearby settings that `--cpcv` tried, which its own figures count.
- **The figure is left out** when the strategy did not trade, or when all other tests have one-minute bars and this
  one does not, or the reverse.

It only counts. Nothing looks for better settings.

## The trap of today's list

Say you test a strategy on the companies that are in the Nifty 50 today, over the past five years. An index
keeps the companies that did well and drops those that did badly. So you test on shares that you can only
know today to have done well, and simply holding them already looks good. That says nothing about the strategy.

Every report on several symbols says this, because StockWise cannot see how you chose them. It does not know
who was in an index in the past, and it has no list of today's members.

- **Compare the strategy with buy and hold of the same symbols**, not only with the index. Both have the same
  fault, so the difference between them says more about the strategy. The index itself does not have it.
- **Use the members of the first day of the test** if you can find that list, with those that left later. A
  company that left the market often has no prices at Yahoo, so part of the fault stays.
- **Do not test the symbols that a screen chose on the days before.** `screen check --out` writes those that rose
  most, for example, so a test of the months in which they rose looks good whatever the rule is worth. `backtest` warns
  when such a file is used for earlier days. Test the basket file on the whole list instead.
- **A test on paper from today on does not have this fault.** `stockwise run` starts with today's list
  and only sees what comes after it.

## Parameter grid search (`--grid`)

Sweep multiple parameter combinations in parallel without hiding how many tries were made:

```bash
stockwise backtest sma-cross --symbols AAPL --from 2020-01-01 --grid "fast=10,20,30;slow=50,100,200" --max-pbo 0.5 --report grid.html
```

Or define a `[grid]` block inside a strategy `.toml` file:

```toml
name = "sma-grid"
kind = "sma_cross"
size = "25%"
fast = 10
slow = 50

[grid]
fast = [10, 20, 30]
slow = [50, 100, 200]
```

Every evaluated combination is logged in `stockwise tested`, scored with a **Deflated Sharpe Ratio (DSR)**
corrected for the full trial count, and evaluated with **CPCV / PBO** across purged and embargoed splits.
Outputs show **Best raw in-sample** side by side with **Best luck-adjusted / lowest-PBO** so overfitting is
obvious. Passing `--max-pbo <THRESHOLD>` flags combinations and rejects grids whose PBO exceeds the
threshold. `--report <file.html>` saves a self-contained offline HTML report with a parameter heatmap and
ranked table; `--json` and `--csv` emit machine-readable rows for every combination.

## Current limits

This is the one list of known gaps. The [roadmap](../ROADMAP.md) says what is planned. To see what the
differences between `run` and a backtest did to your own strategy, use
[`stockwise compare`](paper.md#compare-run-with-its-backtest).

- **Dividends are simplified.** A backtest pays them as cash on the ex-date for the shares held over
  the close before, before tax and not reinvested. `--dividends off` leaves them out. US shares are
  compared with the S&P 500 with dividends, Indian shares with the Nifty 50 without; the names say so.
  Not counted on paper. Amounts from before some Indian demergers are a few percent too high. Bars
  saved by an older version are downloaded once more.
- **The daily loss limit starts again at midnight UTC**, not when the exchange opens. It counts only
  [today's loss](methodology.md#todays-loss), dividends included. Paper trading counts the loss since
  purchase where it does not know a day's starting price, so it can refuse an order that a backtest fills.
- **When the cash is not enough for every order of a day, `run` and a backtest can still differ in rare
  cases.** Both fill orders in the order they were placed, and count money from a sale from the next bar.
  But `run` waits only a minute for a share without a first price. After an interruption it uses the
  first minute each share traded, and money from a sale a minute earlier counts. While only the desk is
  open, orders fill as prices arrive. And when the closing prices of two shares come minutes apart, `run`
  keeps the cash back that an earlier buy could need at most, so a later one can get less.
- **A basket of coins and shares cannot use weekly bars**, in a backtest or in `run`. The week of a coin ends on Sunday
  and that of a share on Friday, so there is no day on which all of them have a close. A backtest refuses it. `run`
  does not and never trades, and warns of that when it starts.
- **`max_positions` with coins and shares together works in `run` only.** In summer New York closes four hours before
  the day of a coin is over, and `run` then chooses between the shares without it. A backtest would know both, so
  it refuses this, and `run` warns when it starts.
- **When `run` of a basket of coins and shares starts between their closes**, such as on a Friday evening in New York, it
  can decide on that day. The backtest of [`compare`](paper.md#compare-run-with-its-backtest) has no price of the shares
  yet and refuses their first orders, and later quantities differ too. Start it after midnight UTC to compare both.
- **With coins and shares together there is no index to compare with**, only buy and hold of the same symbols. And
  `run` looks at [`max_drawdown_pct`](#a-limit-on-losses) an hour after the shares have closed and once more when the
  coins have, a backtest only then.
- **With markets that open at different hours in one backtest**, a fill can be checked against an older
  price of another symbol, never against a later one.
- **With several symbols, a decision can already see that a limit order filled later that day**, at a
  price from after the close it decides on. No built-in strategy uses limit orders.
- **When a market closes while `run` is loading**, `run` asks for that close again and decides once Yahoo
  answers.
- **A backtest does not say when Yahoo has no closing price for a day.** `run` does. A day with
  [impossible prices](data.md#days-with-impossible-prices) is named only when it is downloaded.
  [`stockwise vault check`](data.md#missing-days-and-odd-jumps) finds such days later, but
  only where another saved symbol of the same market traded.
- **A first download on the day of an early close** in London, Paris, Toronto, Sydney or another market
  outside the US saves every day as if it ended early. This matters only in a test with several symbols.
  Move the `vault` folder away and download again on a full trading day.
- **An order that you place yourself on paper is not cut for the volume.** It costs more the larger it is, by the
  rule of a backtest, but only the cash can cut it.
- **`run` can fill an order of a coin or a thinly traded share a little differently than a backtest.** It adds up
  the volume of the minutes until an order is covered. When a venue later lowers the volume of that day, the
  backtest can cut an order that `run` filled.
- **On minute bars, a `run` that was off while an order waited** counts each minute it missed on its own, as a
  backtest does. On daily bars it counts the whole day.
- **When the bars of one day end at different times**, an order decided when the first one ends can already
  know how much of another share was bought that morning. That quantity depends on the other share's volume
  for the whole day. Bars that end together have no such gap.
- **A split that is not known looks like a large move**, and larger orders cost too much for 20 days after it. That
  can happen with a share that is only on BSE: its ratios are not published where StockWise reads them. You get a warning.
- **Buy and hold ignores volume too**: it buys whole on the first day, at the fixed slippage.
- **The volume of coins from Yahoo is in money, not in coins**, so the volume limit is wrong for them. It is
  right for Binance and Coinbase.
- **A list of today's shares leaves out those that failed** and left an index or the market, so a backtest on
  it looks better than it was. The report says so, but cannot correct it. See
  [the trap of today's list](#the-trap-of-todays-list).
- **Company figures come from the SEC for US companies, and for all others from a file of yours.** [Many are missing](#rules-on-company-figures). Those of the SEC were checked against one real answer of the
  SEC, and the list of symbols only against an imitation. Banks and insurers need other figures than these.
- **A screen reads daily prices** of Yahoo, Binance and Coinbase and never uses the second source. A list of 500 symbols took about 6 seconds each the first time in our try, which is most of an hour.
- **A basket in `run` needs the closing prices of all its symbols**, and a share that you take out of the list while the basket holds it is not sold, unless the file
  has [`screen = true`](paper.md#a-screen-on-paper).
- **Rules on dividends and company figures** work in `backtest`, `screen`, `compare`, `run --once` and `compare_paper_run` of the AI server, not in `signal check`, alerts, `run_backtest` of the AI server and a `run` that stays on.
- **Bars of 5 minutes to an hour reach back only about a month** for shares, because the free sources keep
  no older minutes. Exchanges whose hours StockWise does not know to the minute, such as those in Tel Aviv,
  Auckland, São Paulo and Mexico, are refused for these sizes. A weekly bar works everywhere.
- **On weekly bars the [daily loss limit](paper.md#risk-limits) counts a whole week** when a backtest decides, because there
  are no prices of the days between. `run` counts the last day only, so it can place an order that the backtest refuses.
- **On weekly bars, a week of [another symbol](#rules-that-look-at-another-symbol) that ends before a holiday can count
  later in `run`.** That is so when the other symbol's exchange closes later than that of the share, such as New York and
  Mumbai. A backtest uses that week. `run` does too when the holiday is
  [in its list](paper.md#run). When it is not, `run` decides on Friday with the week before, because the other
  exchange could still open.
- **After an early close the last hour of a backtest is dated to its usual end.** Its prices are right, and its
  orders fill at the next open as always.
- **Without `--from`, the period depends on what is already saved.** Give the dates to repeat a test.
- **Paper positions follow splits only as well as Yahoo names them.** A spin-off changes nothing, and
  when Yahoo names no ratio StockWise only [says so](paper.md#splits-and-bonus-issues). No cash is paid for
  fractions of a share.
- **Strategies sell short in backtests only.** `run`, signals and alerts refuse such a file, because the paper
  account knows neither the cost of borrowing nor when a broker would end it. `order sell` can sell short, without
  those costs. Not known in a backtest: whether the shares could be borrowed at all, rates that change, a lender
  who wants them back, a ban on short sales, and interest on the money of the sale. A broker may also ask for more
  security than 30%. The account is checked at each close, not during the day.
- **`run` does not trade Tel Aviv listings.** Its trading days and clock changes are not known here.
  `order` and `backtest` work.
- **Local taxes are charged only for India and the UK.** Those of other countries, such as France, are not.
  The [UK stamp duty](methodology.md#uk-stamp-duty) also counts for ETFs and AIM shares, which pay none.
- **The AI server cannot do everything `backtest` can.** `run_backtest` takes several symbols,
  strategies, baskets and all bar sizes, but it has no `--fill close` or `--report`.
- **`run --live` does not trade**, and the [broker connectors](brokers.md) are unverified.
- **WASM strategies do not load.**
