# Strategies and backtesting

A strategy sees one price event at a time and returns orders. `backtest` feeds it saved daily
bars. `run` feeds it new quotes. All signals are educational, not advice.

```bash
stockwise backtest sma-cross --symbols AAPL
```

## Built-in strategies

All three are long only. A buy takes the order size. A sell closes the whole position.

| Name | Buys when | Sells when | Defaults |
|---|---|---|---|
| `sma-cross` | the fast average crosses above the slow one | it crosses below | `fast` 10, `slow` 30 |
| `rsi-reversion` | RSI is at or below `oversold` | RSI is at or above `overbought` | `period` 14, 30, 70 |
| `breakout` | the close is above the prior `lookback` highs | the close is below the prior lows | `lookback` 20 |

The order size is 1 unless a strategy file sets `order_qty`.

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
| `name`, `kind`, `order_qty` | all | Required |
| `fast`, `slow` | `sma_cross` | Window lengths, `fast < slow` |
| `period`, `oversold`, `overbought` | `rsi_reversion` | RSI window and thresholds |
| `lookback` | `breakout` | Channel length |
| `trailing_stop_pct` | all | Sell when a close is this far below the highest close since entry |
| `atr_stop_mult`, `atr_period` | all | The same, measured in ATRs (`atr_period` 14) |

With both stops, the tighter one wins. Unknown keys are an error.

## How a backtest runs

- Bars come from the [vault](data.md). If there are none, daily bars are downloaded first.
- Starting cash is 100,000 in the instrument's currency.
- The [cost model](methodology.md#costs) follows the instrument.
- The [risk limits](paper.md#risk-limits) from your config apply.
- One run cannot mix currencies or cost models. Run US, Indian and crypto symbols separately.

The report shows final equity, return, largest drawdown, Sharpe, Sortino, PSR, trades, wins and
fees. See [Methodology](methodology.md#statistics).

## Checking for luck

| Option | What it does |
|---|---|
| `--walkforward` | Runs the same settings over rolling train and test windows. Needs 40 bars |
| `--monte-carlo <N>` | Resamples the period returns `N` times and prints the 5th, 50th and 95th percentile returns |
| `--cpcv` | Tries nearby settings and reports how often the best in-sample set ranks at or below the median out of sample (PBO), and the deflated Sharpe ratio |

None of these proves a strategy will make money.

## Current limits

This is the one list of what is not built yet. The [roadmap](roadmap.md) says what is planned.

- **Fills are early.** A market order fills at the close of the bar that triggered it, so results
  are slightly optimistic.
- **Refused orders are not explained.** If the risk limits refuse every order, the report can show
  0 trades with no reason.
- **History is short.** `vault pull` and `backtest` fetch at most 500 bars, whatever `--from` says.
  Saved bars are not refreshed by `backtest`.
- **`run` counts quotes as bars.** A 10-bar average in `run` is 10 polls, not 10 days.
- **Only `watch --stream` streams**, for Binance and Coinbase. `run`, `vault record` and the desk
  poll on a timer.
- **Waiting paper orders never fill.** A limit order that does not fill at once is stored and not
  checked again.
- **The order size limit also blocks exits.** A position larger than `max_order_notional` cannot
  be closed in one order, by you or by a stop.
- **Orders cover US, Indian, Binance and Coinbase instruments only.** Other exchanges can be
  watched and backtested, but their currency is not known.
- **No short selling and no risk-based position sizing** in backtests.
- **`run --live` does not trade.** See [Brokers](brokers.md).

## WASM plugins

WASM strategies do not load. Only the built-in names and TOML files work.
