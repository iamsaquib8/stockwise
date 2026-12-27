- `backtest` and `run`: rules can look at another symbol, such as `close of ^NSEI > sma(200) of ^NSEI`. A bar
  of the other symbol counts only once it has ended, also across time zones
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
