- `backtest` fills orders at the next bar's open, so results differ from earlier versions. They used the
  close that gave the signal, a price nobody could still trade; `--fill close` gives the old numbers,
  except where `max_order_notional` or the position limit now refuses an order because of its real price:
  slippage included, and the market's price for a sell limit below it or a buy stop below it
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
