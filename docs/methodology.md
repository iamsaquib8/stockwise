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
| `us-zero` | US and other stocks | none | 5 basis points |
| `crypto-bps` | Crypto | 10 basis points | 10 basis points |
| `in-delivery` | NSE/BSE | Brokerage (lower of 20 or 0.1%), STT 0.1% each side, exchange, SEBI, stamp duty, GST 18%, DP charge 15.93 per sell | 5 basis points |
| `in-intraday` | NSE/BSE with `--intraday` | Brokerage (lower of 20 or 0.03%), STT 0.025% on sells, exchange, SEBI, stamp duty, GST | 5 basis points |

`order --dry-run` prints each charge. Real charges depend on your broker and can change.

## Today's loss

`max_daily_loss` is compared with the account's value now less its value when the UTC day began, in
the order's currency. Fees count. Deposits do not.

- A holding is measured from its last price before the day began, so an overnight gap belongs to the
  new day. A position opened today is measured from what it cost.
- Selling does not change the figure: only what the holding lost today counts.
- A daily bar counts for the day it opened on.
- Paper trading keeps the last price it saw of each holding in `paper.db`, for every program that
  uses the file. It only sees prices when it places an order or runs a strategy.
- If that price is older than the previous session (the weekday before, or the day before for
  crypto), a rise or fall may have been missed. The loss then counts from the highest of the
  cost, that price and today's first one (the lowest for a short), and a gain on that holding is
  ignored. So the limit is never looser there than one that counts from the purchase. The day after
  a holiday is treated this way too.
- With no earlier price at all, as on the first day after an update, the cost takes its place. Live
  orders also count from the cost unless this run saw a price in the previous session, because a
  broker's balances do not say what a holding was worth at midnight.

## Statistics

- **Sharpe, Sortino**: from one return per timestamp, annualised as 252 periods a year for every
  market and bar size.
- **PSR**: the probability that the true Sharpe ratio is above zero (Bailey and López de Prado).
- **PBO**: from `--cpcv`. The history is cut into 8 groups, giving 70 train and test splits, with
  purge and embargo gaps. PBO is the share of splits where the best in-sample settings ranked at or
  below the median out of sample.
- **Deflated Sharpe**: PSR adjusted for the number of settings tried.
- **Monte Carlo**: a bootstrap of period returns with a fixed seed, so reruns match.

These describe the past data you tested. They do not predict returns.
