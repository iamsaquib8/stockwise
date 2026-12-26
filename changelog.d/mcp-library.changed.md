- `mcp` uses version 3.17 of the MCP library. Over HTTP, an app that connects again gets only the updates
  it has missed, and a long backtest does not end the session of the app that waits for it
  ([#573](https://github.com/iamsaquib8/stockwise/pull/573)).
