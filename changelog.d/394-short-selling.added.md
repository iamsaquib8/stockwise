- `backtest` tests strategies that sell short: `side = "short"` with `borrow_rate` in a strategy file. It counts the
  cost of borrowing, dividends owed and the security a broker asks for. `run` and Indian shares are refused
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
