- A waiting exit larger than `max_order_notional` can no longer open a position when the one it was
  placed for has shrunk: it now closes what is left and the rest is cancelled. The same goes for a
  waiting order stopped by the short selling, kill switch or daily loss rule. An entry accepted within
  the limits still fills if the price jumps before it does, however far. `paper.db` moves to format 2,
  which older versions refuse to open ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
