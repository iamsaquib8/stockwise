- `run` warns at its start, and in `run --status`, when coins and shares are in one strategy that trades them in
  another way than a backtest: a basket on weekly bars never trades, and `max_positions` can choose before the day of a
  coin is over ([#681](https://github.com/iamsaquib8/stockwise/issues/681)).
