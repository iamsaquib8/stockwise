- `watch` shows the change since the previous close (24 hours for crypto) and the currency.
  `--json` and `--csv` gain `currency`, `prev_close` and `change_pct`; the table drops the spread
  column, which stays in both ([#338](https://github.com/iamsaquib8/stockwise/issues/338)).
- A symbol that fails while others succeed now appears in `watch --json` and `--csv` with an
  `error` and empty prices ([#338](https://github.com/iamsaquib8/stockwise/issues/338)).
