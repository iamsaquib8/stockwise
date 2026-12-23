- Backtests have their indicators ready on the first day. Bars before `--from` are
  loaded and shown to the strategy without trading, so a 200-day average no
  longer sits out the first 200 days while buy and hold is invested. The same
  goes for every `--walkforward` fold, and folds never split a day between
  symbols. Results change for most tests of slow averages; without `--from`,
  the test now starts after the first warm-up bars
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
