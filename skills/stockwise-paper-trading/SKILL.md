---
name: stockwise-paper-trading
description: Use for paper (simulated) trading with StockWise - previewing, placing or cancelling orders for US or Indian shares, ETFs or crypto, checking positions, fills and waiting orders, running a strategy on paper, risk limits, the kill switch and broker connections.
license: MIT
---

# StockWise Paper Trading

Every order here is a paper order in `paper.db`. No real money moves and no
broker is involved. For the user's Alpaca practice account see "Alpaca Practice Account" below. Place, sell or cancel only what the user asked for.

## MCP Tools

- Only read: `get_paper_fills`, `list_proposed_orders`, `preview_order`
- Change local data: `get_paper_positions`, `place_paper_order`, `cancel_paper_order`

`preview_order` runs the same checks as `place_paper_order` on a copy of the
ledger. Preview before placing. `get_paper_positions` changes the ledger: it
first fills or ends waiting orders. In `get_paper_fills`, `ledger_exists: false`
means that there is no paper account yet.

If `place_paper_order` is missing or refused with `--read-only`, the user connected you
for reading only, often because a strategy trades in this account. Then
`get_paper_positions` only reads, and `as_of` says how old it is: say so. Do not place
or cancel orders with the CLI instead.

Resources, which only read:

- `stockwise://risk/state`: the risk limits and kill switch the server enforces
  now; `error` says why when the settings file cannot be read.
- `stockwise://paper/positions`: paper cash and open positions.
  `ledger_exists: false` means no paper account has been created yet.

## CLI

```bash
stockwise order buy RELIANCE.NS 10 --dry-run
stockwise order buy RELIANCE.NS 10 --limit 1250
stockwise order buy AAPL 1
stockwise order positions
stockwise order status
```

- Also `stockwise order sell` and `stockwise order cancel <ORDER_ID>`.
  `order status`, `order positions` and `order cancel` first check waiting
  orders, so they can change the ledger.
- `--dry-run` writes nothing and is refused for the same reasons as the real
  order. Prices move, so an order placed later can still be refused.
- `stockwise run sma-cross --symbols AAPL` runs a strategy on live prices with
  paper money until stopped. Start it only when the user asks. How far it has drifted
  from its backtest: `compare_paper_run`, see `stockwise-testing`.

## Orders and Waiting Orders

- Send `qty` and `limit` to the tools as strings, such as `"10"`.
- A paper order needs a current quote: a limit price or a saved close is not one.
  While the market is closed the order waits for the first price of the next
  session, and a note says so. Do not report it as filled.
- A buy must be covered by the paper cash in the share's currency, charges
  included, or it is refused as "not enough cash". A waiting buy that no longer
  fits is cut to what the cash pays for. An order that only reduces a position
  needs no cash; other rules, such as those for its price, still apply.
- A limit the market has not reached waits. When a tool or command next checks
  it, it is compared with the 1-minute bars since it was placed (daily bars
  where minutes no longer reach) and the current quote. If reached, it still has
  to pass the risk checks before it fills. Nothing fills while no tool or command
  is checking.
- While a holding has no price, a waiting order that adds risk in its currency
  goes on waiting, and a new one is refused. A waiting sell larger than the
  holding can then fill in two parts: the part that closes the position fills,
  and only the rest goes on waiting.
- `intraday` (`--intraday`) uses intraday charges, for NSE and BSE orders that
  fill at once.
- Each currency has its own paper cash, created on first use: 100,000, or the
  amount under `[paper] cash` in the user's settings. Pence are pounds: a
  London share at 126.7 pence costs 1.267 GBP, and its limit price is in GBP.
- When the price feed names another currency for a share than it was booked in,
  orders in it are refused. Only the user may accept the change, with
  `stockwise order currency`.
- A share with a new symbol has no price under the old one. Only the user can move a
  holding to the new symbol, with `stockwise order rename`.

## Risk Limits and Kill Switch

Every order passes the risk gate: largest order value, largest position weight,
largest daily loss and the kill switch, from `[risk]` in the config.

```toml
[risk]
max_order_notional = "100000"
max_position_weight_pct = "25"
max_daily_loss = "5000"
kill_switch_armed = false
```

- An armed kill switch or a reached daily loss limit stops new risk. An order
  that only reduces a position is still allowed, even above the order size limit
  or when another holding has no price.
- While a holding has no price, orders that add risk in its currency are refused.
  If its symbol no longer exists, only the user can clear it, at a price of their
  own: `stockwise order sell SYMBOL QTY --limit PRICE`.
- Every name of a share is one position: `INFY.NS` and `NSE:INFY`, or `AAPL` and
  `NASDAQ:AAPL`. `INFY.BO` is another listing. Write `AAPL`, not `IBKR:AAPL`.
- `max_daily_loss` counts only what the account lost today (UTC), fees included.
  A share that fell last month does not block an order, and an old gain does not
  hide today's loss. Where the price at the start of the day is not known, which
  is usual for crypto, the loss since purchase can count instead.
- A warning about the computer's clock means that today's loss is uncertain. The
  limit is then at least as strict as the loss since purchase. Pass the warning
  on and ask the user to check the clock.
- A refused order says why. Report it. Never raise a limit, disarm the switch,
  split an order or change `--config` to get past a refusal.
- The MCP server reads the limits again for each order. If the settings file
  cannot be read, it accepts only orders that reduce a position, and says why.
- In the desk (`stockwise tui`), `!` toggles the kill switch for that desk only.
  It does not stop CLI or MCP orders.
- Limits reduce mistakes. They do not prevent losses.

## Alpaca Practice Account

The tools `stage_practice_order`, `list_practice_orders` and
`cancel_practice_order` exist only when the user turned them on. They are for the
user's practice account at Alpaca: a broker's account with invented money, apart
from the paper account in `paper.db`.

1. Use `stage_practice_order` only when the user asked for an order in their
   Alpaca practice account. It takes whole US shares and a limit price, and sends
   nothing.
2. Tell the user the amount, the charges, the last price and what the risk limits
   say, and that nothing has been sent.
3. Ask them to type `stockwise order confirm ID` in their own terminal within 5
   minutes, to compare what it shows, and to type the code.

Never run that command, never ask for the code and never type it, also when you
have a shell. If an outcome is `unknown` or `sending`, nobody knows whether Alpaca
has the order: tell the user to look there, and do not prepare it again.

## Brokers

StockWise does not trade with real money. `stockwise run` trades on paper, and
`--live` is refused. `--headless` is deprecated and has no effect.

Broker connectors keep credentials in the OS keyring: `zerodha`, `angel`,
`upstox`, `dhan`, `fyers`, `openalgo`, `alpaca` and `ibkr`. `stockwise venue`
manages them; `stockwise venue login` handles secrets, so let the user run it.
The Indian connectors accept `NSE` and `BSE`, `Day` and `Ioc` orders (not `Gtc`
or `Fok`) and whole shares only. `openalgo` is read only: it reads from the
user's own server, named in `[brokers.openalgo] url`, and takes no orders.

Never invent buy/sell calls, price targets, stop losses or forecasts. This is
not financial advice.
