- `vault pull`, `backtest` and `run` no longer refuse a whole share because of one day with an impossible open or
  close, as for Vodafone, Barclays and Shell. They leave that day out and name it. If the price is at most 1% outside
  the day's range, they widen the range and say so ([#541](https://github.com/iamsaquib8/stockwise/issues/541)).
