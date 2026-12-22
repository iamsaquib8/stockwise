- `backtest` can test a basket: a strategy file with `kind = "rebalance"` holds several symbols at target
  weights and restores them every week, month, quarter or year, or when a weight drifts. It can filter
  symbols and keep the strongest ones, for example by the new `return(126)`. Two examples are in
  `examples/strategies/` ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
