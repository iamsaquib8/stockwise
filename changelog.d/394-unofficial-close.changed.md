- `run` and `backtest` no longer wait for Yahoo's official close of the last US day, which can come 10 hours late. Until
  Yahoo lists the next session they use its last price of that day, say so and do not save it. A `run` that has decided
  on that price keeps it until you restart it ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
