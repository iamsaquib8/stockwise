- `run`, `signal check` and `backtest` use the closing price of an Indian share only from 16:00 Indian time on. Before,
  they could take a price from before the end of the closing auction for the official close
  ([#605](https://github.com/iamsaquib8/stockwise/issues/605)).
