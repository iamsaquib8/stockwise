# Methodology

The rules behind the numbers. StockWise gives no buy or sell recommendation of its own: a signal
is the output of a strategy you chose. See the [disclaimer](disclaimer.md).

## Signals

The three [built-in strategies](backtesting.md#built-in-strategies) are fixed rules on prices.
The same input gives the same orders.

## Money

Prices, quantities, cash and fees use exact decimals. Indicators, chart positions and ratios use
floating point.

## Costs

The model follows the instrument. Percentages are of the order value.

| Model | Used for | Charges | Slippage |
|---|---|---|---|
| `us-zero` | US stocks, ETFs and indices | none | 5 basis points |
| `generic-bps` | Other exchanges (an assumption, not a broker's tariff) | 0.25% each way, no local taxes | 10 basis points |
| `crypto-bps` | Crypto | 10 basis points | 10 basis points |
| `in-delivery` | NSE/BSE | Brokerage (lower of 20 or 0.1%), STT 0.1% each side, exchange 0.00297% (NSE) or 0.00375% (BSE), SEBI, stamp duty, GST 18%, DP charge 15.93 per sell | 5 basis points |
| `in-intraday` | NSE/BSE with `--intraday` | Brokerage (lower of 20 or 0.03%), STT 0.025% on sells, the same exchange rates, SEBI, stamp duty, GST | 5 basis points |
| `zerodha-delivery` | NSE/BSE with `broker = "zerodha"`, and `order check` (CNC) | No brokerage, STT 0.1% each side, exchange 0.00307% (NSE) or 0.00375% (BSE), SEBI, stamp duty, GST 18%, depository 15.34 on every sell | 5 basis points |
| `zerodha-intraday` | The same with `--intraday`, and `order check` (MIS) | Brokerage (lower of 20 or 0.03%), STT 0.025% on sells, the same exchange rates, SEBI, stamp duty, GST | 5 basis points |

The Zerodha rates and the BSE exchange rate are from
[Zerodha's price list](https://zerodha.com/charges), read on 23 December 2026. It dates the BSE rate
from 1 December 2022. BSE charges 0.1% for groups X, XT, Z and ZP and 1% for SS and ST. A symbol does
not show its group, so StockWise uses the ordinary rate for every share.

[`broker`](commands.md#configuration) picks whose charges Indian shares pay. Backtests, paper orders,
`run`, the desk and the MCP server then use the same ones. In a test with shares of both exchanges,
each pays its own exchange's rate. A waiting paper order keeps the charges it was placed with,
so a changed `broker` counts for new orders only.

`order --dry-run` prints each charge. Real charges depend on your broker and can change.

## Today's loss

`max_daily_loss` is compared with the account's value now less its value when the UTC day began, in
the order's currency. Fees count. Deposits do not.

- A holding is measured from its last price before the day began, so an overnight gap belongs to the
  new day. A position opened today is measured from what it cost.
- Selling does not change the figure: only what the holding lost today counts.
- A daily bar counts for the day it opened on.
- A waiting order can be filled by a bar from yesterday that only arrives today. What it gained
  yesterday does not count today; a loss on it does.
- For US and Indian shares paper trading takes the start from the venue's previous close, which comes
  with the quote. It also keeps the last price it saw of each holding in `paper.db`, for every
  program that uses the file.
- Without a previous close, the last price counts as the start only if it was made after the previous
  weekday's close (for crypto, at midnight UTC). Otherwise a rise or fall may have been missed: the
  start is not known. Crypto and other markets have no usable previous close, so this is the usual
  case there. The loss then counts from the highest of the
  cost, that price and today's first one (the lowest for a short), and a gain on that holding is
  ignored. So the limit is never looser there than one that counts from the purchase. After a holiday
  or a session that closed early, this holds until the venue has a quote from the new day.
- With no earlier price at all, as on the first day after an update, the cost takes its place. Live
  orders always count holdings from before today this way, because a broker's balances do not say
  what a holding was worth at midnight.

- **Wrong clock.** When the account shows that the computer's clock is or was wrong, for example
  because it is more than two minutes behind a day it showed before, or a quote is dated more than two
  minutes after it, it is not sure what happened today. Paper orders
  then take the worse of today's result and the older rule: the losses realised today plus the whole
  loss since purchase, gains left out. This lasts until a day after the latest day that the clock or a
  share quote has shown. If that day is far away, only a [new paper account](paper.md) ends it sooner.
  `order`, `run`, the desk and the AI server warn. Live orders may only reduce a position while the clock is
  behind an earlier order. An order that only reduces a position always passes.

- In a backtest a dividend counts on its ex-date, together with the price drop it explains.

Three gaps remain. In each nothing tells the program that something is missing, so it judges the order
as on any other day:

- **Clock ahead.** An order sent while the computer's clock shows a later day is judged for that day, so
  losses already realised today are missed. This shows only once an order is sent with the right
  clock before that later day. If none is, trades made ahead count for the later day.
- **Clock behind, and nothing shows it.** A sale made while the clock shows yesterday is booked on
  yesterday. If no share quote is dated later than the clock, for example while the market is closed or
  with crypto only, nobody can know the real day, and the loss is missing from today.
- **Live restart.** Live orders only count what was realised since the program started. After a restart,
  losses already taken that day are forgotten; those on open positions still count. This has to be
  solved, by storing the day's result, before live orders are enabled. Today they cannot be sent.

## Statistics

- **Sharpe, Sortino**: from one return per timestamp, annualised as 252 periods a year for every
  market and bar size. With minute bars the annual figure is therefore not comparable.
- **PSR**: the probability that the true Sharpe ratio is above zero (Bailey and López de Prado). It is
  in the JSON output only: on random prices that rise 15% a year, about 4 in 10 strategies without
  skill reach 0.95.
- **Timing**: the same probability for what is left after taking away holding. A strategy that moved
  with the shares as if 30% of the account was invested is compared with 30% held all the time. On random
  prices about 4 in 100 reach 0.95, with or without that rise. It counts one try; trying many settings still finds lucky ones.
  There is no score when nothing traded after the first buy: buying once and holding is no timing.
- **PBO**: from `--cpcv`. The history is cut into 8 groups, giving 70 train and test splits, with
  purge and embargo gaps. PBO is the share of splits where the best in-sample settings ranked at or
  below the median out of sample. On random prices it is below 50% almost half of the time.
- **Deflated Sharpe**: the probability that the true Sharpe ratio is above what the luckiest of the
  settings tried would reach without skill. With `--cpcv` it is given for the best of them.
- **How the figures for random prices were measured**: the three built-in strategies with their default
  settings and 20% of the account in each buy, on made-up daily prices without a pattern: eleven years
  that move 1.5% a day, once without a trend and once rising 15% a year. 1,000 series for each strategy
  and trend, 300 for PBO. `how_often_random_prices_look_good` in
  `crates/stockwise-engine/tests/honest.rs` repeats it.
- **Monte Carlo**: a bootstrap of period returns with a fixed seed, so reruns match.

These describe the past data you tested. They do not predict returns.
