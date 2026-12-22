- An order that only reduces a position may now exceed `max_order_notional`, so a stop can close a position
  that has outgrown the limit. New entries, orders that would reverse the position, and a second exit for
  units already being sold are still blocked ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
