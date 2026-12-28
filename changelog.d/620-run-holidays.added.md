- `run`, `run --once`, and `run --status` now use the built-in holiday lists (NSE and BSE
  2026–2027, NYSE 2027 including plain US symbols such as `AAPL`) and `[[holidays]]` from
  `stockwise.toml`: they name known holidays without waiting or retrying, trade listed weekend
  sessions, end weekly bars after the last listed session when Friday is a holiday, let a regular
  price win over the list, leave crypto untouched, and note once per market after a list ends
  (part of [#620](https://github.com/iamsaquib8/stockwise/issues/620)).
