- `--csv`, `tax export`, `export portfolio|watchlist` and the `ipo calibrate`
  dataset write a cell that a spreadsheet would run as a formula (starting
  with `=`, `+`, `-` or `@`) as text with a leading `'`; numbers such as
  `-200.00` are unchanged, and `export` now quotes a field with a comma
  instead of shifting the columns
  ([#129](https://github.com/iamsaquib8/stockwise/issues/129), first proposed in
  [#434](https://github.com/iamsaquib8/stockwise/pull/434)). Thanks
  [@jdotc1](https://github.com/jdotc1).
