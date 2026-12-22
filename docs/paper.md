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
- With `--limit`, it fills at once only if the live price allows it. See the
  [current limits](backtesting.md#current-limits) for what happens otherwise.
- `--intraday` uses intraday charges for NSE and BSE orders that fill at once.
- `--dry-run` shows the expected fill, slippage, charges and breakeven price. It writes nothing.

## Risk limits

Every order passes a risk check.

```toml
[risk]
max_order_notional = "100000"     # largest value of one order
max_position_weight_pct = "25"    # largest share of the account in one instrument
max_daily_loss = "5000"           # stop adding risk after losing this much today (UTC)
kill_switch_armed = false         # true stops new risk
```

The values above are the defaults. A refused order says why, and `order` exits with code 1.

The daily loss limit counts [today's result](methodology.md#todays-loss) only. A share that fell
last month does not block a new order, and an old gain does not hide today's loss.

The kill switch and the daily loss limit still let an order through if it only reduces a position.
A `--dry-run` is refused while the kill switch is armed in the config file. In the desk, `!` arms
the switch.

Risk limits reduce mistakes. They do not prevent losses.
