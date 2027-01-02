- `holdings returns`, TUI charts, and MCP `get_bars` support historical daily AMFI mutual fund NAVs
  under `--features personal` via `DownloadNAVHistoryReport_Po.aspx` (≤90-day chunks + `NAVAll.txt`
  forward appends), stored in `Bars1d` segments and labeled honestly as a daily NAV line with missing
  weekdays and source metadata ([#736](https://github.com/iamsaquib8/stockwise/issues/736)).
