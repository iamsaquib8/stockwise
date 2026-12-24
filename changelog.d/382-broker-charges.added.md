- `broker = "zerodha"` in `stockwise.toml` charges NSE and BSE shares what Zerodha does, such as no
  brokerage on delivery, in backtests, paper orders, `run`, the desk and the MCP server. Backtest
  reports name the charges they used, and JSON and CSV gain `cost_model`
  ([#382](https://github.com/iamsaquib8/stockwise/issues/382)).
