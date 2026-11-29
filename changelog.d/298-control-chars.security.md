- `news`, `today`, `events`, `ask`, `report` and `backtest` strip terminal
  control characters from outside text (headlines, filings, AI answers,
  plugin names) before printing, so an escape sequence cannot rewrite the
  screen or write the clipboard
  ([#133](https://github.com/iamsaquib8/stockwise/issues/133)).
