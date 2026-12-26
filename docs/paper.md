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
  charges from the [cost model](methodology.md#costs). It fills whole, whatever its size: only a
  [backtest](backtesting.md#large-orders) limits large orders and makes them cost more.
- With `--limit`, it fills at once only if the live price allows it. Otherwise it waits.
- A waiting order fills while `run` or the desk is open, or the next time you use an `order`
  command; it is then checked against the prices since. `order status` lists it.
- `--intraday` uses intraday charges for NSE and BSE orders that fill at once.
- `--dry-run` shows the expected fill, slippage, charges and breakeven price. It writes nothing.
- Selling more than you hold goes short.
- A buy that the cash in its currency does not pay for, charges included, is refused, unless it only
  closes a short. A waiting buy is cut to what the cash pays for when it fills.

## Currencies

Each currency has its own cash. Orders work for US, NSE and BSE, crypto, Xetra, Milan, Madrid,
Toronto, Sydney, Hong Kong, Tokyo and more, each in its own currency.

London, Paris, Amsterdam, Brussels, Stockholm, Swiss, Singapore, Johannesburg and Tel Aviv list
shares and funds in several currencies under similar tickers. For those the currency comes from the
price feed and is saved with the share. An order is refused while the feed does not name one.

**Prices are always in the main currency.** London quotes most shares in pence: Vodafone at 126.7
pence is 1.267 GBP here, in quotes, orders, charges, dividends, limits, alerts, reports and `--json`.
So type `--limit 1.25`, not `--limit 125`. A limit that is clearly in pence is refused. South African
cents and Israeli agorot work the same way.

**If the feed later names another currency for a share**, or pence instead of pounds, StockWise says
so and refuses orders in that share. Nothing already booked changes, and waiting orders do not fill.

1. Close what you hold at a price of your own: `order sell VOD.L 100 --limit 1.25`. Type it in the
   currency it was booked in.
2. If the change is right, accept it with the code that the refused order names, such as
   `order currency VOD.L GBp`: `GBp` is pence and `GBP` is pounds. Cancel waiting orders in that share first.
   The saved prices of that share move to `vault/set-aside/`, and `run` and `backtest` download new
   ones. Nothing there is used or deleted; remove the folder yourself when you no longer want it.
   Minute prices older than 29 days and recorded ticks cannot be downloaded again. If the command is
   interrupted, run it again.

`run` works with all of these except Tel Aviv, whose trading days and clock changes it does not know.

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

### Compare `run` with its backtest

```bash
stockwise compare sma-cross
```

After some weeks of `run`, this tests the same strategy again on the same days, with the same symbols,
settings and money, and shows both side by side: return, trades, average prices and charges. It only reads
the paper account.

- **A trade** is an order that filled, at least in part. Two trades are the same when the strategy asked for
  them on the same bar.
- **Trades that only one of them made** are listed with the reason, such as "`run` was not on at the close".
  Where StockWise does not know the reason, it says so.
- **Fewer than 30 trades** on either side prove nothing, and the output says that.
- **Restarts** with the same settings count as one run, from the first start to the last sign of life. A
  bar that has not ended yet is left out.
- **The backtest** uses the default options of `backtest`: dividends, and the volume limit, which paper
  trading does not have. The notes say when one of them made a difference. The strategy file and the risk limits
  are those of the last start; a limit that you changed while `run` was on is not known.
- **The return** counts only what `run` traded itself. Both begin with what the account was worth at the first
  start, holdings at cost. Trades by hand or by another strategy change what `run` can do, and are counted
  in a note.
- **Several currencies** give one result each, because each has its own cash.

For this, `run` keeps one small file per start in the folder `run-history` beside `paper.db`: its settings with the
text of the strategy file, the bars it saw, and its orders. Runs from before this command have none and cannot be
compared. You can delete the folder when `run` is off; only `compare` uses it.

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
- Every name of a share is one position: `INFY.NS` and `NSE:INFY`, or `AAPL` and `NASDAQ:AAPL`. The
  same company on another exchange, such as `INFY.BO`, is a different one.
- Coins count per venue: `BTC-USD`, `COINBASE:BTC-USD` and `BINANCE:BTCUSDT` are three positions, each
  with its own limit. A coin under a stock exchange or broker, such as `NASDAQ:BTC-USD`, is refused.
- A holding without a price stops orders that add risk in its currency. If its symbol no longer
  exists, `order sell SYMBOL QTY --limit PRICE` closes it at the price you give. A price more than twice
  what it cost and its last known price is refused (for closing a short, less than half).
- An order that only reduces a position passes the kill switch, the daily loss limit and
  `max_order_notional`.
- A waiting order that was no larger than your holding when you placed it is an exit. If you hold less
  by the time it fills, it closes what is left and the rest is refused. It never opens a position.
- The daily loss limit counts [today's result](methodology.md#todays-loss) only. A share that fell last
  month does not block a new order, and an old gain does not hide today's loss. Where paper trading
  does not know what a holding was worth when the day began, the loss since you bought counts.
- A `--dry-run` is refused for the same reasons as the real order. It needs a current price too.
- `run`, the desk and the AI server read `[risk]` in the settings file again before each order, so a
  stricter limit there works at once, and a looser one once the file has not been written to for a second.
  If the file cannot be read, or a limit that was in it is gone, only orders that reduce a position pass.
  The `order` command itself does not start with a broken file: repair it, or pass `--config` with a valid one.
- In the desk, `!` halts trading too. The desk says whether you, the file or both did; `!` cannot undo
  a halt from the file.

Risk limits reduce mistakes. They do not prevent losses.
