# Indian shares locked at their price limit (#622)

Design, not built yet. It waits for #589 (short selling), which changes the same code for fills.

## The rule

A finished daily bar of a share on NSE or BSE counts as locked when all of this holds:

1. Open, high, low and close are the same.
2. Something traded: the volume is above zero.
3. The bar before it is of the last trading day before, without a day missing in between.
4. The change from that close is within one price step of 2, 5, 10 or 20%.

Up is the upper limit: nobody sells, so a buy waits and a sale fills. Down is the other way round. Indices, funds
without a fixed limit, coins and shares of other countries are never locked.

Prices are adjusted for splits on both sides of the change, so a split between two locked days does not matter. A
price step is 0.05 as traded. After a split of 10 to 1 it is 0.005 in adjusted prices, which would make the test
stricter than the exchange was. So the room is the larger of one step and 0.1% of the price.

## Its two errors

| Error | When | What happens |
|---|---|---|
| A locked day is missed | The share traded at other prices first and was locked later that day; the limit was changed or was counted from a price that the exchange had corrected for a dividend; days are missing | The order fills as today |
| A day is named wrongly | A share that hardly trades had one price all day, by chance just at 2, 5, 10 or 20% | The order waits a day although it could have been filled |

Only daily bars show this. For bars of other sizes nothing changes, and the report says so when an Indian share is
tested on them.

When a condition cannot be checked, the order fills as today. The output counts such days only when 1 and 2 hold and
the day before is missing, because nothing else points to a limit.

## Backtest and `run` decide the same

A backtest knows the whole bar when it fills at its open. `run` does not know at the open whether the day will stay
locked. So a paper order of `run`:

- gets its price at the open, as now,
- is not booked while the day has had one price only and that price is at a limit,
- is booked at that price as soon as another price trades, because then the day is not locked,
- goes on waiting when the day ends locked, as in the backtest.

The orders of `run` that the volume limits (#582) already keep a price from the open and book later. This needs one
more reason to wait there, and no new saved field: the high and low of the day come with the prices.

An order for one day only (`Day`) ends unfilled after a locked day. What the backtest does with an order that is left
over follows the rule for volume that exists already.

## What the user sees

- The report names how many orders met a locked day, and which, as it does for orders cut by volume.
- `signal check` uses the test of `backtest`, so it follows by itself. `compare` gives "locked at the limit" as a reason.
- An option brings back the older behaviour. Proposed: `--price-limits off`, with `on` as the default for daily bars.

## Tests, with made-up days

- Up and down at each of the four limits, one step beside them, and clearly beside them.
- One price all day without a change, a day without volume, and a missing day before.
- Several locked days in a row, also with a split in between.
- A buy and a sale that wait from the day before, a stop loss that meets a lower limit, and a basket.
- `run` that stays on, `run --once` and the backtest on the same days, with a day that opens at the limit and trades
  away from it later.
- The same bars as a US share, an index and a coin: nothing changes.

## Open

- Shares with futures and options have no fixed limit. StockWise has no list of them, and they are so large that
  condition 1 does not occur. Nothing is planned for them.
- Whether short sales (#589) at an upper limit need more than "a sale fills".
