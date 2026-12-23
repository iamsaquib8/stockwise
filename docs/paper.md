# Paper trading and risk limits

Paper trading is the default. Orders from `order`, the desk, `run` and MCP are written to a local
paper account. No broker is involved.

```bash
stockwise order buy AAPL 1 --dry-run
stockwise order buy AAPL 1
stockwise order sell AAPL 1
stockwise order positions
stockwise order status
```

## The paper account

It is a SQLite file, `stockwise/paper.db`, in your OS data directory (`~/.local/share` on Linux,
`~/Library/Application Support` on macOS). Each currency starts with 100,000 the first time you
trade in it. There is no reset command; remove the file to start again.

## Orders and fills

- Without `--limit`, the order is a market order. It fills from a live quote, with slippage and
  charges from the [cost model](methodology.md#costs).
- With `--limit`, it fills at once only if the live price allows it. Otherwise it waits.
- A waiting order fills while `run` or the desk is open, or the next time you use an `order`
  command; it is then checked against the prices since. `order status` lists it.
- `--intraday` uses intraday charges for NSE and BSE orders that fill at once.
- `--dry-run` shows the expected fill, slippage, charges and breakeven price. It writes nothing.
- Selling more than you hold goes short.

## Currencies

Each currency has its own cash. Orders work for US, NSE and BSE, crypto, Xetra, Milan, Madrid,
Toronto, Sydney, Hong Kong, Tokyo and more, each in its own currency. London, Paris, Amsterdam,
Stockholm, Swiss and Singapore listings can be quoted but not ordered.

## Run

```bash
stockwise run sma-cross --symbols AAPL,RELIANCE.NS
```

`run` paper-trades a strategy on the same finished bars that `backtest` uses (`--resolution 1d` or
`1m`) and fills on live quotes.

- It first shows the strategy its past bars, without placing orders. A strategy that would already
  hold a position starts flat and waits for its next signal.
- Positions and open orders carry on after a restart. Missed bars are never traded late.
- It decides when a bar ends, so a daily run must be on at the market's close.

## Risk limits

```toml
[risk]
max_order_notional = "100000"     # largest value of one order
max_position_weight_pct = "25"    # largest share of the account in one instrument
max_daily_loss = "5000"           # stop adding risk after losing this much today (UTC)
kill_switch_armed = false         # true stops new risk
```

The values above are the defaults. A refused order says why, and `order` exits with code 1.

- Limits are checked when an order is placed. The kill switch and the daily loss are checked again
  when it fills.
- An order that only reduces a position passes the kill switch, the daily loss limit and
  `max_order_notional`.
- A waiting order that was no larger than your holding when you placed it is an exit. If you hold less
  by the time it fills, it closes what is left and the rest is refused. It never opens a position.
- The daily loss limit counts [today's result](methodology.md#todays-loss) only. A share that fell last
  month does not block a new order, and an old gain does not hide today's loss. Where paper trading
  does not know what a holding was worth when the day began, the loss since you bought counts.
- A `--dry-run` is refused while the kill switch is armed in the config file. In the desk, `!` arms it.

Risk limits reduce mistakes. They do not prevent losses.
