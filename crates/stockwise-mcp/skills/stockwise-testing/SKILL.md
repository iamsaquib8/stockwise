---
name: stockwise-testing
description: Use for testing a trading strategy with StockWise - backtests on US or Indian shares, ETFs, indices or crypto, writing strategy files, walk-forward, Monte Carlo and CPCV cross-validation, and avoiding overfitting and lookahead.
license: MIT
---

# StockWise Testing

## MCP Tools

- Only read: `list_strategies`, `check_strategy`
- Change local data: `run_backtest`, `compare_paper_run`

`run_backtest` first downloads missing or stale bars into the vault, then replays
one `symbol`, or several `symbols` such as `AAPL,MSFT,JNJ,JPM` in one account. It
takes `from`, `to`, `size`, `walkforward`, `cpcv` and `monte_carlo`, compares with buy
and hold and the market index, and says why orders were refused or never placed.

To compare strategies, give all of them in one call: `compare_with` takes the others,
such as `breakout,rsi-reversion`. The answer has one report for each under
`strategies`. Do not test them one by one and pick the best yourself, because then
nothing counts how many you tried. `highest_sharpe` names the best and gives
`deflated_sharpe`, the chance that it is better than the luckiest of `tries` without
skill. Below 0.95 say that it is no proof. With `cpcv`, `walkforward` and
`monte_carlo`, the results `cpcv`, `walk_forward_choice` and `monte_carlo_first_pct`
count all strategies together. The best of a few is not a recommendation.

When the user describes a rule of their own, write it as the text of a strategy file
(see "Strategy Files") and give the text itself as `strategy`; you need no file.
`check_strategy` comes first: it downloads nothing and says under `understood` when the
rule buys and sells, its size and its stops. Tell the user that in your own words and
correct what they did not mean. An error names the line. In `compare_with` put a line
with `---` before and after a text. Do not add conditions that the user did not ask for.
The answer returns the text as `strategy_text`, for the user to save for `stockwise run`.

`tested_before` counts the other `settings` that were tested on the same symbols
before, by the user or by you, and gives the `deflated_sharpe` for all `tries`. When
`settings` is not 0, say both with the result. It is missing when the user turned the
list off. `stockwise tested` shows the list.

`compare_paper_run` tests a strategy that `stockwise run` has traded on paper over the
same days, with the same settings, and lists the trades that only one of them made. Give
it the strategy as the user gave it to `run`. When `too_few_trades` is set, say it before
the numbers. Name the `reason` of a difference as it is given, and say that it is not
known when it is `null`. A run that did better than its backtest is no sign that it goes
on.

## CLI

```bash
stockwise compare sma-cross --symbols AAPL,MSFT --json
stockwise backtest sma-cross --symbols RELIANCE.NS,TCS.NS --walkforward --monte-carlo 200
stockwise backtest rsi-reversion --symbols AAPL --from 2022-01-01 --size 25% --report report.html
stockwise backtest sma-cross breakout --symbols AAPL --cpcv
```

- Built-in strategies: `sma-cross`, `rsi-reversion`, `breakout`. A TOML strategy
  file path works too.
- `--from` and `--to` (`YYYY-MM-DD`) pick the range; bars the vault lacks are
  downloaded first.
- `--resolution` is `1m`, `5m`, `15m`, `30m`, `1h`, `1d` (default) or `1w`. Hours
  begin with the exchange's session, and weeks end with their last trading day.
  Free sources keep about a month of minutes, from which `5m` to `1h` are built. If
  that is too little, the test is refused: say so, and offer `1d`.
- `--report FILE` also writes an HTML report. `--size` sets the size of each buy.
- A buy gets what the free cash pays for, charges included; the rest is refused as
  "not enough cash". If that happened often, say so: the test traded less than
  the rules asked for.
- Earlier bars get the indicators ready, so a slow average can trade on the first
  day. Without `--from`, the first saved bars are used for that and the test
  starts after them. Report the dates the result gives.
- The user's `[risk]` limits apply. If orders were refused, report why.
- Do not mix currencies or cost models in one run: test each market separately.

## Strategy Files

`kind` is `sma_cross`, `rsi_reversion`, `breakout`, `rules` (your own `entry`,
`exit` and `filter` conditions, such as `close > sma(200)`) or `rebalance` (a
basket held at target weights; give it `symbols`, at least four with the default
limits). `list_strategies` returns the schema.

```toml
name = "my-sma"
kind = "sma_cross"
order_qty = "10"
fast = 20
slow = 50
trailing_stop_pct = "5"
```

## Check for Overfitting

A good backtest of settings picked after trying several is weak evidence. Before
reporting one, cross-validate it: `run_backtest` with `"cpcv": true`, or
`stockwise backtest sma-cross --symbols AAPL --cpcv --json`. It replays nearby
parameter sets and reports under `cpcv`:

- `pbo.pbo`: probability of backtest overfitting, 0 to 1. Above 0.5, the
  settings that did best in-sample usually trail the median out of sample.
- `best_dsr`: deflated Sharpe, a probability from 0 to 1 (not a Sharpe ratio)
  that the best set's Sharpe is more than luck across the sets tried. Near or
  below 0.5 is weak evidence, not proof of luck: the best of that many sets
  without skill would often do as well. Closer to 1 is stronger evidence.
- `pbo.median_oos_sharpe`: median out-of-sample Sharpe across the splits.
- `trials`: every set tried. `best_params` can differ from the set you asked for.

Both numbers correct only for the sets in that run, not for other strategies or
symbols you tried yourself, so say how many you tried. If cross-validation is
refused (too little history, or fewer than two sets traded), report that rather
than the plain backtest alone. Use an earlier `from` for more history.

## Avoid Lookahead

- A replay shows a strategy one bar at a time and fills its orders at the next
  bar's open, plus slippage. `stockwise backtest sma-cross --symbols AAPL --fill close`
  gives the older, more optimistic fills.
- Large orders cost more, and all orders on a bar get at most 10% of its volume
  (`--max-volume 5%`, `max_volume` for `run_backtest`). `fill_model` names the
  model. `volume.cut` lists the orders that wanted more, with `qty` and `filled`;
  `volume.unknown` lists symbols without volume, whose orders filled whole. When
  much did not fill, say so: the order is large for that share, and a smaller
  size is the honest fix. A basket orders the rest again the next day, so there
  the same shares can be in the list more than once. `--slippage fixed` fills everything at one
  cost; do not switch to it to make a result look better. `stockwise run` always
  has the default limit of 10% and the cost that grows with the size of the order.
  A paper order placed by hand has that cost too when it is a market order and the
  volume is known, and the volume does not limit it.
- `volume.locked` lists orders for Indian shares that did not fill because the share was
  locked at its daily price limit, found from daily prices alone. Some such days are missed.
  `--price-limits off` (`price_limits` for `run_backtest`) fills them, which nobody could have
  done; do not switch to it to make a result look better.
- `side = "short"` in a strategy file sells short, in backtests only, and needs
  `borrow_rate`, the cost of borrowing for a year. Do not make a rate up: ask the
  user for the one of their broker. Indian shares are refused. `short` in the JSON
  has the cost and the forced purchases; name both when you report a result. Say
  that a short sale can lose more than the account has.
- Dividends are paid as cash on the ex-date to the shares held over the close
  before, in full and not reinvested; buy and hold gets the same. `dividends` in
  the JSON says how much they added or that none were available: say which when
  you report a return. `--dividends off` leaves them out. Paper trading does not
  count them, nor does `--source nse` or `bse`.
- `index.includes_dividends` tells a total return index (`^SP500TR`) from a price
  index (`^NSEI`, `^GSPC`). Do not present a return with dividends as beating an
  index without them.
- Do not choose settings, symbols or strategies by their result and then present
  that same history as an independent test.
- `--walkforward` compares the same settings on earlier and later windows; it
  does not replace `--cpcv`.

## Reporting Results

`timing_confidence` (0 to 1) says how sure it is that buying and selling did better
than holding the same average amount. Below 0.95 there is no proof, however good
the return looks: in a rising market almost any strategy makes money. It counts one
try only. It is `null` when nothing traded after the first buy. Prefer it to `psr`, which only asks whether money was made.

Metrics (Sharpe, Sortino, PSR, DSR, Monte Carlo percentiles) describe historical
samples only and are not forecasts or guarantees. Explain them exactly as
returned. Never invent buy/sell calls, price targets, stop losses or forecasts,
and do not turn a backtest into a recommendation. This is not financial advice.
