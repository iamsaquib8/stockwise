# Quickstart

From a build to a backtest and a paper trade. No account or API key is needed. Prices come from
the network. Nothing here trades with real money or sends an order to a broker.

## 1. Install

See [Install](install.md).

## 2. Look at prices

```bash
stockwise watch AAPL RELIANCE.NS BTC-USD
stockwise -w AAPL,BTC-USD
```

The first command prints quotes once. The second opens the live desk. Press `q` to quit.
A bare ticker is a US listing. Use `RELIANCE.NS` or `NSE:RELIANCE` for India.

## 3. Backtest a strategy

```bash
stockwise backtest sma-cross --symbols AAPL
```

This downloads 5 years of daily bars into your local vault and replays the strategy with 100,000 of
paper cash. The default size is 1 share, so the return on that cash is tiny. Add `--size 25%` to use
a quarter of the account, and `--report aapl.html` to save a page. Read the
[current limits](backtesting.md#current-limits) before you trust any number.

## 4. Paper-trade

```bash
stockwise order buy AAPL 1 --dry-run
stockwise order buy AAPL 1
stockwise order positions
stockwise order status
```

`--dry-run` shows the expected fill, the charges and the breakeven price. Without it, the order is
written to a paper account on your machine. See [Paper trading](paper.md).

## 5. Connect an AI assistant (optional)

```bash
stockwise connect --list
stockwise connect cursor
```

See [MCP and AI hosts](ai.md).

StockWise is educational software, not financial advice. See the [disclaimer](../DISCLAIMER.md).
