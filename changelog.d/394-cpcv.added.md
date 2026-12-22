- `backtest --cpcv` now works: it tries nearby settings of the strategy, cross-validates picking the
  best one, and reports how often that choice fails out of sample (PBO) and the deflated Sharpe ratio
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
