- `run` stops buying when a strategy has lost too much since its best day: `max_drawdown_pct = "15"` in a strategy
  file or under `[risk]`. Sales go on, and you decide when it goes on. `backtest` does the same and shows the
  result without the limit ([#632](https://github.com/iamsaquib8/stockwise/issues/632)).
