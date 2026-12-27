- `backtest` and `run` of several shares with a size in percent no longer buy too little when the trading days of the
  shares end at different times, such as around a US half day: a buy that had filled was still counted as money to be
  spent. Results of such backtests can change ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
