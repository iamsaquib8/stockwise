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
