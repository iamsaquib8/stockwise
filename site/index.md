<p align="center">
  <img src="assets/banner.svg" alt="StockWise — trading engine, market-data vault and terminal desk" width="760">
</p>

# StockWise

**A local trading engine for crypto, US and Indian (NSE/BSE) markets.** It shows live quotes in a
terminal desk, stores price history on your machine, backtests simple strategies, trades on paper
behind risk limits, and serves an MCP server for AI assistants. One binary. No account or API key.

```bash
stockwise watch AAPL RELIANCE.NS BTC-USD
stockwise backtest sma-cross --symbols AAPL
stockwise order buy AAPL 1 --dry-run
```

Start with [Install](install.md) and the [Quickstart](quickstart.md).

Two things to know first. `run --live` is refused: StockWise does not trade with real money. Backtests have
[current limits](backtesting.md#current-limits) that make results optimistic.

StockWise is educational software, **not financial advice**. See the [disclaimer](disclaimer.md).
