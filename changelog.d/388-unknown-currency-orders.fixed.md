- `order`, `run`, the TUI ticket and MCP order tools now refuse instruments whose quote currency
  is unknown (such as `VWRL.L` or `HKEX:700`) instead of booking them in your configured currency;
  an existing position can still be closed ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
