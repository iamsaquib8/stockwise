- `backtest` fills orders at the next bar's open, so results differ from earlier versions. They used the
  close that gave the signal, a price nobody could still trade; `--fill close` gives the old numbers,
  except that an order whose price with slippage is over `max_order_notional` is now refused
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
