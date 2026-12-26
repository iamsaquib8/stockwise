- `vault pull`, `backtest` and `run` download a damaged or deleted price file again instead of failing
  for that symbol. The damaged file is kept in `set-aside/`, and `vault record` carries on beside it
  ([#278](https://github.com/iamsaquib8/stockwise/issues/278)).
