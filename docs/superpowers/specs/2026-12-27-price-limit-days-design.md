# Indian shares locked at their price limit (#622)

Built. The rule is in `crates/stockwise-engine/src/price_limit.rs`, the fills in `sim.rs` and `volume.rs`.

## The rule

A finished daily bar of a share on NSE or BSE counts as locked when all of this holds:

1. Open, high, low and close are the same.
2. Something traded: the volume is above zero.
3. The bar before it is of the last trading day before, without a day missing in between.
4. The price is up or down, and it lies at a limit of 2, 5, 10 or 20%. With the exact limit L, that is the close
   before times 1.02, 1.05 and so on, a price at the upper limit is above L less one price step and at most L.
   At the lower limit it is at least L and below L plus one step. Outside L there is room for 0.01%, and at most
   half a step, because adjusted prices are rounded.

Up is the upper limit: nobody sells, so a buy waits and a sale fills. Down is the other way round. Indices, funds
without a fixed limit, coins and shares of other countries are never locked.

A price that did not change is never at a limit, however cheap the share is. Point 4 takes for granted that the
exchange rounds a limit to the price step inside the percentage. We found no source that says so. If it rounds to the
nearest step instead, some locked days are missed, which is the harmless error.

### The price step

It depends on the day, the exchange and the price:

| Exchange and time | Price in rupees | Step |
|---|---|---|
| NSE until 9 June 2024 | all | 0.05 |
| NSE from 10 June 2024 | below 250 | 0.01 |
| | from 250 | 0.05 |
| NSE from 15 April 2025 | below 250 | 0.01 |
| | 250 to 1,000 | 0.05 |
| | above 1,000 to 5,000 | 0.10 |
| | above 5,000 to 10,000 | 0.50 |
| | above 10,000 to 20,000 | 1 |
| | above 20,000 | 5 |
| BSE until February 2023 | all | 0.05 |
| BSE from March 2023 | below 100 | 0.01 |
| | from 100 | 0.05 |

Sources, read on 27 December 2026: [Zerodha on the steps of NSE from April 2025](https://zerodha.com/marketintel/bulletin/408151/revision-in-tick-size-for-nse-derivatives-and-cash-segment-from-april-15-2025),
which also has those from before, and [Business Standard on June 2024](https://www.business-standard.com/amp/markets/news/nse-lowers-tick-size-to-1-paisa-over-1-300-stocks-to-be-impacted-124052700463_1.html),
which names the earlier step of BSE as well. We have only news reports for BSE, no exact day, and nothing about a later
change there. The rules of the exchanges themselves were not read.

Prices are adjusted for later splits, and the step was that of the price as traded. After a split of 10 to 1 a share
that traded at 2,000 has 200 in the adjusted prices, so the step taken for it can be too large or too small by
the ratio. Too large names a few days more, up to one step inside the limit; too small misses some.

## Its two errors

| Error | When | What happens |
|---|---|---|
| A locked day is missed | The share traded at other prices first and was locked later that day; the limit was changed or was counted from a price that the exchange had corrected for a dividend; days are missing | The order fills as today |
| A day is named wrongly | A share that hardly trades had one price all day, by chance less than one step inside 2, 5, 10 or 20% | The order waits a day although it could have been filled |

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

The orders of `run` that the volume limits (#582) already keep a price from the open and book later. This is one more
reason to wait there. Three optional fields are saved with such an order: that it follows this rule, the day of the last
close, and the one price of the minutes counted so far. The format of the account stays the same. An order that an
older version placed has none of them and fills as it did then.

What is left over follows the rule for volume that exists already: an order that is good until cancelled goes on, a sale
that closes a position goes on whatever its time in force, and any other order ends. So a buy of a strategy is
cancelled after a locked day, because a later price is a new decision.

## What the user sees

- The report names how many orders met a locked day, and which, as it does for orders cut by volume.
- `signal check` uses the test of `backtest`, so it follows by itself. `compare` gives "locked at the limit" as a reason.
- `backtest --price-limits off` brings back the older behaviour. `price_limits` does the same for the AI server.

## Tests, with made-up days

- Up and down at each of the four limits, one step beside them, and clearly beside them.
- Cheap shares at 2 and at 10 rupees, unchanged and one step up and down, with a step of 0.05 and of 0.01.
- The days on which the step changes, and each price range.
- One price all day without a change, a day without volume, and a missing day before.
- Several locked days in a row, also with a split in between.
- A buy and a sale that wait from the day before, a stop loss that meets a lower limit, and a basket.
- `run` that stays on, `run --once` and the backtest on the same days, with a day that opens at the limit and trades
  away from it later.
- The same bars as a US share, an index and a coin: nothing changes.

Short sales need nothing here: #589 refuses them for Indian shares, because in the ordinary market they have to be
closed on the same day.

## Changelog

`backtest` and `run` can give other results for Indian shares than before: a sale can fill some days later, at
another price, and a buy not at all. The entry says that, and that `--price-limits off` gives the old results. Whoever has a
paper run on for weeks should know before the update, so it goes under "Changed".

## Open

- After a holiday StockWise cannot tell it from a missing day, so such a day is never locked. With the calendar of
  #620 it can. Whichever comes second connects the two.
- Shares with futures and options have no fixed limit. StockWise has no list of them, and they are so large that
  condition 1 does not occur. Nothing is planned for them.
- How the exchanges round a limit to the price step, see above.
