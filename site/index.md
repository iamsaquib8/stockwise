<div class="sw-hero">
<div>
<h1 id="stockwise">Know if your trading idea beats doing nothing.</h1>
<p>StockWise watches, backtests and paper-trades US and Indian shares in your terminal. One program, on your computer, with no account and no API key.</p>
<p><a class="sw-go" href="install.html">Install StockWise</a> <a href="quickstart.html">Quickstart</a></p>
</div>
<figure>
{{#include assets/chart.svg}}
<figcaption>A real backtest: the built-in <code>sma-cross</code> strategy on AAPL, December 2021 to December 2026, with 25% of the account in each trade. Holding invests all of it.</figcaption>
</figure>
</div>

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh
stockwise watch AAPL RELIANCE.NS
stockwise backtest sma-cross --symbols AAPL --size 25% --report aapl.html
```

Windows, Linux packages and Docker are under [Install](install.md).

## What do you want to do?

<div class="sw-tasks">

- **[Watch prices](commands.md#watch)**\
  A live desk, a status bar, alerts
- **[Test a strategy](backtesting.md)**\
  A built-in one, or your own rules in a small file
- **[Trade on paper](paper.md)**\
  Orders and strategies with typical charges, without money
- **[See what your shares earned](returns.md)**\
  Next to the same money in the Nifty 50
- **[Open your day in one page](commands.md#dashboard)**\
  A private page in your browser
- **[Ask your AI app](ai.md)**\
  Claude, Cursor, VS Code and others

</div>

## What it looks like

![A tour of the StockWise desk: prices of US and Indian shares, a search for a share, its candle chart with buys and sells marked, a live order book, and a paper order and its fill. Then a backtest that lost to buy and hold and to the S&P 500.](assets/demo.gif)

The desk of version 0.9.0, then a backtest, recorded on a Saturday: only coins had moving prices. Holdings and trades are made up.

![The StockWise dashboard: the day's change with one bar for each holding, a list of what needs attention, and the paper account's limits](assets/dashboard.gif)

`stockwise dashboard` in version 0.9.0. Only your computer can open the page, and it can only read.

## Two things to know first

- **StockWise does not trade with real money.** `run --live` is refused. The only orders it can send to a broker go to an
  [Alpaca practice account](brokers.md#your-alpaca-practice-account), and you confirm each one.
- **Backtests flatter.** Read the [current limits](backtesting.md#current-limits) before you trust a number.

StockWise is educational software, **not financial advice**. See the [disclaimer](disclaimer.md).
