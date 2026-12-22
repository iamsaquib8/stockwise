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
| `in-delivery` | NSE/BSE | Brokerage (lower of 20 or 0.1%), STT 0.1% each side, exchange, SEBI, stamp duty, GST 18%, DP charge 15.93 per sell | 5 basis points |
| `in-intraday` | NSE/BSE with `--intraday` | Brokerage (lower of 20 or 0.03%), STT 0.025% on sells, exchange, SEBI, stamp duty, GST | 5 basis points |

`order --dry-run` prints each charge. Real charges depend on your broker and can change.

## Statistics

- **Sharpe, Sortino**: from one return per timestamp, annualised as 252 periods a year for every
  market and bar size. With minute bars the annual figure is therefore not comparable.
- **PSR**: the probability that the true Sharpe ratio is above zero (Bailey and López de Prado).
- **PBO**: from `--cpcv`. The history is cut into 8 groups, giving 70 train and test splits, with
  purge and embargo gaps. PBO is the share of splits where the best in-sample settings ranked at or
  below the median out of sample.
- **Deflated Sharpe**: PSR adjusted for the number of settings tried.
- **Monte Carlo**: a bootstrap of period returns with a fixed seed, so reruns match.

These describe the past data you tested. They do not predict returns.
