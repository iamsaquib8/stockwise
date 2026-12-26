- `vault import` loads daily or one-minute bars from your own CSV file, and `backtest --own-prices` tests
  on them. They are kept apart from downloaded prices, and bad rows are refused with their line number
  ([#514](https://github.com/iamsaquib8/stockwise/issues/514)).
