- `max_order_notional` and the position limit now use the price an order will really get. A sell limit
  far below the market or a buy stop below it was measured at its own price and could trade many times
  the limit. An order that fills at once is also checked with spread and slippage, so an entry sized
  exactly to the limit can now be refused ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
