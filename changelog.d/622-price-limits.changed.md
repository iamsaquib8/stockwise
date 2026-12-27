- `backtest` and `run` can give other results for Indian shares than before. On daily bars, a buy no longer fills on a
  day when the share was locked at its upper price limit, nor a sale at the lower one. The report names these orders.
  `backtest --price-limits off` gives the old results
  ([#622](https://github.com/iamsaquib8/stockwise/issues/622)).
