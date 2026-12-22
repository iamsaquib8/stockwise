- `order`, `run` and `backtest` now know the quote currency of listings on Xetra, Frankfurt, Milan,
  Madrid, Vienna, Copenhagen, Helsinki, Oslo, Toronto, Sydney, New Zealand, Hong Kong, Tokyo, mainland
  China, Korea, Taiwan, Brazil and Mexico, so those can be paper traded. They use a new `generic-bps`
  cost model: an assumed 0.25% each way plus 0.1% slippage
  ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
