- `charges = "zerodha"` in `stockwise.toml` uses Zerodha's price list for NSE and BSE in `order`, `run`,
  the desk, the AI server and `backtest`, so the same trade costs the same in all of them. A waiting
  order keeps the charges it was placed with
  ([#382](https://github.com/iamsaquib8/stockwise/issues/382)).
