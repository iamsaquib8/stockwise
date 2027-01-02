# Breakout guards: design and test plan

Issue: [#721](https://github.com/iamsaquib8/stockwise/issues/721). Written before any backtest of it was run.

## Why

The setups that buy strength do not look at how far a price has already run, and they hold a breakout that failed
until a 20-day low. The user wants to buy near the start of a move, not after it, and to leave quickly when a breakout fails.
These are filters, judged by backtests. None of them promises that a breakout holds.

## What the code does today

Every claim of the issue was checked against `15e283b`:

| Claim | Found |
|---|---|
| `BreakoutStrategy` has no cap, base or early exit | True. It compares the close with the highs and lows of the `lookback` bars before |
| `breakout.toml` buys any close above `highest(55)` on volume | True. Its only exit is `close < lowest(20)` |
| `momentum_basket.toml` and `screen_near_high.toml` do not look at the distance from an average | True |
| The risk gate does not look at it either | True, and it stays so |
| All proposals can be written with today's rule words | **Not the exit.** See below |

- `highest(n)` and `lowest(n)` already leave the current bar out. So `highest(20) - lowest(20)` on the breakout bar is the
  range of the 20 bars before it. Writing `[1]` there would leave out the newest bar of the base. `atr(50)` includes the
  current bar, so the base is measured with `atr(50)[1]`, and a wild breakout bar cannot make the base look tight.
- **A rule has no memory.** `highest(55)` moves up with each bar after the purchase, because the breakout bar itself becomes part of it. "Back below the breakout level" needs the value from the bar of the signal.
- The existing stops count from the highest close or from the price paid, not from the level or the base.

## Approaches

1. **Only TOML.** Cap and base work. The exit could only be imitated, such as `close < highest(55)[5]`, which is a
   different level on every day. Rejected, because it is not what the user asked for.
2. **Options for everything on `kind = "breakout"`.** Four or more new settings that work for one strategy and not for the
   rules that users write. Rejected.
3. **One new rule word, and one option for the preset. Chosen.** `highest(55) at entry` is the value of `highest(55)` on
   the bar that gave the buy signal. It works for any price or indicator, so users can write their own version.
   `max_extension_atr` is the one option of `kind = "breakout"`, as the issue asks.

## Design

**`at entry`**, after a price or an indicator and after `[m]`, `on` and `of`:

- It works in `exit` of `kind = "rules"`. Everywhere else it is refused with a message: nothing is held there.
- The strategy notes the values on each bar on which it asks to buy. That is a finished bar, so nothing looks ahead. The order fills
  at the next open, as always. A gap at that open does not change the level, and cannot be refused, because the decision is over.
- While nothing is held the value is unknown, so an exit that uses it is false and cannot block a purchase.
- When a position ends, the values are forgotten.
- After a restart, `run` and `run --once` show the strategy the earlier bars and the fills of the account, and it notes the same
  values again. Those bars are adjusted for splits, so the level is too. For a position that is older than these
  bars, or that the user opened by hand, the value is unknown and the other exits still work.

**`max_extension_atr`** of `kind = "breakout"`: no purchase while the close is more than this many `atr(14)` above `sma(50)`. For a
short strategy, below it. Not set, nothing changes. Until 50 bars are known nothing is bought. It is listed in `SINCE_0_9_0`.

**Extension** is `(close - sma(50)) / atr(14)`, one function in the engine. `signal check`, `screen check` and the page of a share
in the dashboard show it. Fewer than 50 bars, or an ATR of zero, give no number.

**Examples.** `breakout_plain.toml` is today's file. `breakout.toml` has the guards that pass the plan below, and the two ranked
examples get the `hold_if` if it passes. What does not pass ships as an example to opt in to.

**Edge cases.** Without volume, `volume > 1.5 * avg_volume(20)` is unknown and nothing is bought, as today. With a short history
every condition is unknown and nothing is bought.

## Test plan, fixed before the results

**Lists.** StockWise ships no list. The ones of the earlier backtests of this project are used:

- US: AAPL, MSFT, JNJ, JPM, XOM, KO, PG, WMT, GE, IBM, INTC, CSCO
- India: RELIANCE, INFY, TCS, HDFCBANK, ICICIBANK, ITC, SBIN, HINDUNILVR, LT, BHARTIARTL, SUNPHARMA, MARUTI, ONGC, NTPC,
  TATASTEEL, WIPRO (all `.NS`)

They contain companies that are known today to have survived, so every return is too good. Only differences between variants count.

**Periods.** Early: 2007 to 2016. Late: 2017 to 2026. **The late one decides.** The walk-forward runs over all 20 years.
The numbers in the rules are those of the issue and are never changed after a result.

**Costs.** The default model for the US and the charges of `groww` for India, default slippage and volume limit, dividends on,
500,000 of cash, position limit 26%. Each purchase is 25% of the account.

**Variants.** Twelve settings, all reported:

| Group | Variant | Difference |
|---|---|---|
| 55-day rules | plain | Today's `breakout.toml` |
| | cap | `close < sma(50) + 3 * atr(14)` and `close < highest(55) + 1 * atr(14)` |
| | base | `highest(20) - lowest(20) < 4 * atr(50)[1]` |
| | failed | Also sell on `close < highest(55) at entry` |
| | guarded | cap, base and failed |
| | guarded + stop | and `atr_stop_mult = 4`, about the height of the base |
| Preset, 20 days | plain, cap | `max_extension_atr = 3` |
| `momentum_basket` | plain, cap | `hold_if` with `close < sma(50) + 3 * atr(14)` |
| `screen_near_high` | plain, cap | The same |

**Rule for deciding.** A guard becomes a default only when all of this holds, in both markets:

1. Late period: the Sharpe ratio is at least 0.05 higher and the largest drawdown is no more than 1 point deeper. **Or** the Sharpe ratio
   is within 0.05, the yearly return is at most 0.5 points lower, and the largest drawdown is at least 1 point smaller.
2. Early period: the Sharpe ratio is not more than 0.05 lower.
3. Walk-forward: the average Sharpe ratio of the test windows is not more than 0.05 lower.
4. The late period has at least 30 closed trades with the guard. With fewer there are too few to judge, and it is opt-in.

Otherwise it ships as an opt-in example. For `breakout.toml` the guards are judged one by one and together. The deflated Sharpe ratio
and the grid search of #720 are not used for the decision.

## Results

Run on 2 January 2027 with the plan above, unchanged. "Average loss" is the mean result of the losing sales after charges, as a part of what
the shares cost. "Invested" is the average part of the account in shares.

**US. Late period, 2017 to 2026, which decides**

| Variant | Win rate | Average loss | Largest drawdown | Trades | CAGR | Sharpe | Invested |
|---|---|---|---|---|---|---|---|
| 55-day plain | 43% | -6.3% | 24.2% | 164 | 8.6% | 0.72 | 62% |
| 55-day, cap | 50% | -5.4% | 12.4% | 38 | 3.8% | 0.59 | 20% |
| 55-day, base | 37% | -5.9% | 20.1% | 79 | 1.2% | 0.19 | 32% |
| 55-day, failed | 31% | -3.1% | 23.0% | 203 | 7.2% | 0.68 | 46% |
| 55-day, guarded | 30% | -2.8% | 9.2% | 23 | 0.1% | 0.06 | 5% |
| 55-day, guarded + stop | 30% | -2.8% | 9.3% | 23 | -0.3% | -0.14 | 4% |
| Preset plain | 49% | -5.7% | 16.6% | 340 | 18.0% | 1.19 | 82% |
| Preset, cap | 47% | -5.6% | 15.1% | 306 | 14.6% | 1.01 | 79% |
| Momentum plain | 77% | -6.3% | 34.4% | 227 | 17.1% | 0.86 | 96% |
| Momentum, cap | 65% | -7.3% | 34.9% | 231 | 14.6% | 0.81 | 88% |
| Near high plain | 65% | -5.7% | 12.6% | 274 | 4.7% | 0.75 | 42% |
| Near high, cap | 49% | -5.7% | 9.7% | 163 | 1.2% | 0.32 | 22% |

**India. Late period, 2017 to 2026, which decides**

| Variant | Win rate | Average loss | Largest drawdown | Trades | CAGR | Sharpe | Invested |
|---|---|---|---|---|---|---|---|
| 55-day plain | 39% | -7.3% | 28.0% | 216 | 6.4% | 0.54 | 71% |
| 55-day, cap | 44% | -6.2% | 14.6% | 88 | 4.2% | 0.50 | 42% |
| 55-day, base | 40% | -6.9% | 21.3% | 134 | 5.7% | 0.56 | 54% |
| 55-day, failed | 22% | -3.6% | 25.3% | 323 | 6.1% | 0.54 | 57% |
| 55-day, guarded | 20% | -1.9% | 8.9% | 59 | 3.4% | 0.66 | 14% |
| 55-day, guarded + stop | 20% | -1.9% | 8.5% | 59 | 1.9% | 0.43 | 12% |
| Preset plain | 35% | -6.9% | 26.4% | 380 | 9.8% | 0.75 | 85% |
| Preset, cap | 38% | -7.3% | 26.8% | 330 | 11.7% | 0.86 | 83% |
| Momentum plain | 68% | -6.1% | 25.1% | 260 | 14.0% | 0.84 | 94% |
| Momentum, cap | 58% | -5.6% | 26.3% | 275 | 17.2% | 1.07 | 91% |
| Near high plain | 57% | -4.6% | 14.6% | 310 | 4.0% | 0.57 | 41% |
| Near high, cap | 49% | -4.7% | 8.6% | 195 | 2.3% | 0.52 | 22% |

**US. Early period, 2007 to 2016**

| Variant | Win rate | Average loss | Largest drawdown | Trades | CAGR | Sharpe | Invested |
|---|---|---|---|---|---|---|---|
| 55-day plain | 40% | -4.8% | 30.1% | 164 | 2.2% | 0.26 | 55% |
| 55-day, cap | 34% | -6.1% | 26.9% | 53 | -2.6% | -0.42 | 20% |
| 55-day, base | 43% | -4.6% | 15.0% | 88 | 1.9% | 0.28 | 37% |
| 55-day, failed | 27% | -2.3% | 24.6% | 211 | -2.4% | -0.27 | 37% |
| 55-day, guarded | 14% | -1.6% | 8.7% | 43 | -0.8% | -0.35 | 6% |
| 55-day, guarded + stop | 14% | -1.6% | 8.2% | 43 | -0.8% | -0.32 | 6% |
| Preset plain | 44% | -5.1% | 39.8% | 335 | 4.8% | 0.41 | 75% |
| Preset, cap | 44% | -5.1% | 36.5% | 313 | 6.1% | 0.52 | 74% |
| Momentum plain | 69% | -7.1% | 44.9% | 221 | 6.1% | 0.43 | 89% |
| Momentum, cap | 55% | -6.2% | 40.7% | 231 | 5.6% | 0.41 | 83% |
| Near high plain | 52% | -4.4% | 14.9% | 230 | 1.3% | 0.22 | 41% |
| Near high, cap | 44% | -5.1% | 11.7% | 179 | 0.3% | 0.09 | 25% |

**India. Early period, 2007 to 2016**

| Variant | Win rate | Average loss | Largest drawdown | Trades | CAGR | Sharpe | Invested |
|---|---|---|---|---|---|---|---|
| 55-day plain | 41% | -8.4% | 31.6% | 192 | 6.7% | 0.47 | 64% |
| 55-day, cap | 41% | -7.5% | 26.4% | 80 | 6.4% | 0.56 | 45% |
| 55-day, base | 36% | -9.3% | 37.8% | 122 | 4.3% | 0.38 | 50% |
| 55-day, failed | 24% | -4.3% | 28.7% | 279 | 5.6% | 0.44 | 49% |
| 55-day, guarded | 20% | -2.8% | 15.2% | 61 | -1.1% | -0.23 | 11% |
| 55-day, guarded + stop | 19% | -2.8% | 20.2% | 62 | -2.0% | -0.51 | 8% |
| Preset plain | 37% | -10.3% | 38.0% | 362 | 13.3% | 0.75 | 83% |
| Preset, cap | 35% | -10.2% | 37.9% | 330 | 15.9% | 0.88 | 82% |
| Momentum plain | 61% | -7.5% | 48.5% | 246 | 10.6% | 0.57 | 92% |
| Momentum, cap | 51% | -7.4% | 52.4% | 272 | 4.6% | 0.32 | 90% |
| Near high plain | 57% | -5.9% | 13.9% | 272 | 1.5% | 0.22 | 32% |
| Near high, cap | 46% | -5.9% | 12.9% | 155 | 0.3% | 0.09 | 17% |

**Walk-forward over 20 years: average Sharpe ratio of the two test windows**

| Variant | US | India |
|---|---|---|
| 55-day plain | 0.63 | 0.71 |
| 55-day, cap | 0.34 | 0.48 |
| 55-day, base | 0.19 | 0.59 |
| 55-day, failed | 0.44 | 0.70 |
| 55-day, guarded | -0.09 | 0.71 |
| 55-day, guarded + stop | -0.36 | 0.61 |
| Preset plain | 0.95 | 1.22 |
| Preset, cap | 0.67 | 1.11 |
| Momentum plain | 0.91 | 1.10 |
| Momentum, cap | 0.78 | 1.24 |
| Near high plain | 0.73 | 0.70 |
| Near high, cap | 0.34 | 0.64 |

### Decision for each guard

The numbers are the guard minus the plain version in the late period.

| Guard | US: Sharpe, CAGR, drawdown | India: Sharpe, CAGR, drawdown | Passes | Decision |
|---|---|---|---|---|
| 55-day, cap | -0.12, -4.8, -11.8 | -0.04, -2.2, -13.4 | Neither | Opt in, in `breakout_guarded.toml` |
| 55-day, base | -0.53, -7.5, -4.0 | +0.02, -0.7, -6.6 | Neither | Opt in, in `breakout_guarded.toml` |
| 55-day, failed | -0.04, -1.4, -1.2 | +0.00, -0.3, -2.7 | India only | Opt in, in `breakout_guarded.toml` |
| 55-day, guarded | -0.66, -8.5, -15.0 | +0.12, -3.0, -19.0 | Neither | Opt in: `breakout_guarded.toml` |
| 55-day, guarded + stop | -0.86, -9.0, -14.9 | -0.11, -4.5, -19.4 | Neither | Not shipped. Worse than without the stop |
| Preset, cap | -0.18, -3.4, -1.4 | +0.12, +1.9, +0.4 | Neither | Opt in: `max_extension_atr`, not set by default |
| Momentum, cap | -0.04, -2.5, +0.5 | +0.23, +3.2, +1.2 | Neither | Opt in: a line in a comment of the file |
| Near high, cap | -0.42, -3.6, -2.9 | -0.05, -1.7, -6.0 | Neither | Opt in: a line in a comment of the file |

**No guard passes in both markets, so no default changes.** `breakout.toml` stays as it is and there is no `breakout_plain.toml`, which would be
the same file twice. The guards ship as `breakout_guarded.toml`.

- The guards do what they are for: the average loss falls by more than half and the drawdown by about two thirds. They cost more than that,
  because they also leave out the breakouts that went on.
- The guarded file has 23 closed trades in the US in ten years, which are too few to judge.
- **A stop near the base low** is not in the file. A close below the base low is always below the breakout level too, so the exit of a failed breakout
  sells first. The trailing stop of 4 ATR, which is about that distance, only ended good trades earlier.
- The cap on the momentum basket helped in India in the late period and hurt there in the early one. That looks like luck and not like a rule.
- Today's lists contain survivors, so all returns are too high.
- With 25% for each purchase, the account holds at most four shares. When more give a signal, the order of the list decides, for all
  variants alike. Another order would give other numbers.

**Check of the numbers.** A separate script without the engine recomputed the conditions from the exported bars for each of the purchases and sales of the
first five variants in both periods: none was wrong, and no exit came later than its condition. The grid search of #720 was not used. That change only made
helpers of the validation visible to it, and did not touch the walk-forward.
