- `backtest` and `run`: a basket sell that is still waiting on a rebalance date, because nothing traded,
  gets the quantity that is right on that date. It used to sell the old quantity
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
