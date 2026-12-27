- `run` gets at most 10% of the volume for an order and pays more for a larger one, like a backtest, so that a
  test on paper and its backtest agree. What is left of a buy is cancelled, and a sale goes on at the next open
  ([#510](https://github.com/iamsaquib8/stockwise/issues/510)).
