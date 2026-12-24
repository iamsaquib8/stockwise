- `backtest` fills at most 10% of a bar's volume, and the report says how much of the orders was cut
  and why. `--max-volume` changes the share. No order fills any more on a day when nothing traded,
  except with `--slippage fixed`
  ([#383](https://github.com/iamsaquib8/stockwise/issues/383)).
