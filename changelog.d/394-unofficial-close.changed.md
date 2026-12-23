- `run` and `backtest` no longer wait for Yahoo's official close of the last US trading day, which can
  come 10 hours late or more. Until Yahoo lists the next session they use Yahoo's last price of that finished
  session and say so. It is not saved, and the next time prices are loaded the official close is used if it
  is there. A `run` that has already decided on the day keeps its price until you restart it
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
