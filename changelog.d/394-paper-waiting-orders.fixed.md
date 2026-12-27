- Paper trading uses the backtest's rules for orders: waiting orders count towards the position
  limit, unfilled `Ioc` and `Fok` orders are cancelled, and a `paper.db` from a newer version is refused
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
