- `stockwise holdings income` tracks trailing 12-month passive income, yield-on-cost, current yield,
  monthly payouts, and upcoming ex-dividend dates separated by currency, with CSV/TOML distribution
  overrides for Indian REIT/InvIT payouts and OpenAlgo fallback for stale Yahoo `.NS` quotes;
  `stockwise run` and `run --once` now credit ex-date cash dividends into paper accounts matching
  `backtest` ([#705](https://github.com/iamsaquib8/stockwise/issues/705)).
