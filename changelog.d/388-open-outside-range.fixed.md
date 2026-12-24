- `backtest` no longer fails on a share or fund because one day in Yahoo's history opens or closes
  slightly outside its own high and low, as for the London fund `CSPX.L`. Up to 1% the range is widened
  ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
