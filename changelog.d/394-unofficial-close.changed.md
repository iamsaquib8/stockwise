- `run` and `backtest` no longer wait for Yahoo's official close of the last US trading day, which can
  come 10 hours late or more. Until then they use Yahoo's last price of that finished session and say so.
  It is not saved, and the official close replaces it as soon as it is published
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
