# StockWise

**A trading engine for your terminal, for crypto, US and Indian (NSE/BSE)
markets.** Live quotes, a local market-data vault, strategy backtests, paper
trading and an MCP server in one binary. Market data needs no API key.

This image is a mirror of `ghcr.io/iamsaquib8/stockwise`: the same
multi-arch image (linux/amd64, linux/arm64), built from the
[Dockerfile](https://github.com/iamsaquib8/stockwise/blob/main/Dockerfile)
on every release.

```bash
docker run --rm -v stockwise-data:/data iamsaquib8/stockwise watch AAPL RELIANCE.NS
docker run --rm -v stockwise-data:/data iamsaquib8/stockwise vault pull AAPL
docker run --rm -v stockwise-data:/data iamsaquib8/stockwise backtest sma-cross --symbols AAPL
docker run --rm -it -v stockwise-data:/data iamsaquib8/stockwise -w AAPL,BTC-USD tui
```

- The market-data vault and the paper-trading ledger live in `/data`; mount a
  volume to keep them.
- Runs as a non-root user on a distroless base (no shell).
- Tags: `latest`, `<major>.<minor>` and the exact version, e.g. `0.9.0`.
- MCP server over stdio:
  `docker run --rm -i -v stockwise-data:/data iamsaquib8/stockwise mcp`

Documentation: <https://iamsaquib8.github.io/stockwise/> ·
Source: <https://github.com/iamsaquib8/stockwise> · MIT licensed.

> **Not financial advice.** StockWise is for education and information. See the
> [disclaimer](https://github.com/iamsaquib8/stockwise/blob/main/DISCLAIMER.md).
