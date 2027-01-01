- `backtest` and `run` know two more settings of a basket: `keep` holds on to a symbol down to a lower place than `top`, as long as
  there is room and it meets the conditions, and `min_turnover` leaves out what trades too little. Rules know `turnover(n)`
  ([#682](https://github.com/iamsaquib8/stockwise/issues/682)).
