- `screen check` and `backtest` know `dividend_yield` in rules: the dividends of the last year for the price. Each counts from its
  ex-date, and an unknown one is never taken for zero ([#682](https://github.com/iamsaquib8/stockwise/issues/682)).
