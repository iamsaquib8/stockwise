- `order`, `run` and `backtest` now work with London, Paris, Amsterdam, Brussels, Stockholm, Swiss,
  Singapore, Johannesburg and Tel Aviv listings. The currency comes from the price feed and is saved
  with the share; without one the order is refused. `run` leaves out Tel Aviv
  ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
