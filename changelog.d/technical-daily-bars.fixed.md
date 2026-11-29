- `technical` (and the MCP `technical` tool) computes its indicators from daily
  bars for every period from `1mo` up: from `-p 1y` it used weekly or monthly
  bars under daily labels (an "SMA 50" was 50 weeks). `stoploss` does the same
  for its ATR. The output names the bars used, and a bar with a missing high or
  low is dropped whole instead of shifting the series against each other.
