# Troubleshooting

## Where is my data?

Run `stockwise folder`. Unless you [chose a folder](commands.md#one-folder-for-everything), it is in
`stockwise/` inside your OS data directory: `~/.local/share` on Linux,
`~/Library/Application Support` on macOS. It holds `paper.db`, `signals.db`, `alerts.db` and `vault/`. The config file is
described under [Configuration](commands.md#configuration).

## The config file is refused

`failed to load config`: StockWise 0.9 does not read 0.8.2 configs. Move the old file away, or
pass `--config <file>`. Unknown keys are errors.

## A quote fails

- Check the spelling. Use `.NS` or `.BO` for India.
- `unknown exchange prefix`: use a supported prefix, or the Yahoo ticker such as `VOD.L`.
- Network errors and rate limits come from the free feeds. Wait and try again. Until then `watch` and
  `statusbar` show the last good price and its age. Orders are refused.

## A price looks old

Look at the row's state on the desk: live, polled, stale, failing or closed. A closed market shows
its last price. `stockwise watch` shows the time of each price, or its date if it is not from today.

## The stream is unavailable

The Yahoo stream is unofficial and can stop working. StockWise then has to poll, and the row says so.
Try again later.

## The first NSE load is very slow

Exchange files are downloaded one at a time. A long range can take an hour or more. You can stop it
and run the same command again; it resumes.

## A backtest shows 0 trades or a tiny return

The default size is 1. Add `--size 25%`. If orders were refused, the report says why and which
setting to change under [risk limits](paper.md#risk-limits).

## A backtest refuses to run

- `cannot mix instruments`: run each market separately.
- `insufficient bars`: the symbol has fewer than 5 daily bars.
- `--walkforward requires at least 40 bars`: use a longer history or drop the option.

## A backtest gives old numbers

`backtest` refreshes saved bars first. Offline, or if the download fails, it uses what is saved.

## An order is refused

The message names the limit. See [Risk limits](paper.md#risk-limits). If it says the quote
currency is not known, the price feed did not name one or orders are not supported for that exchange.

## Some days of a share are missing

A `left out` note names them. Yahoo gave a price for those days that nobody can have traded at. See
[Days with impossible prices](data.md#days-with-impossible-prices). `stockwise vault check` with the symbol
finds missing days in what is saved.

## A London price looks 100 times too small

Prices are in pounds, not in pence. See [Currencies](paper.md#currencies).

## `keyring-unavailable`

StockWise cannot reach your OS keyring. On Linux, check that a Secret Service is running and
unlocked. Quotes, backtests and paper trading do not need it.

## The AI host does not see the tools

Run `stockwise connect --list`, connect again, then restart the host. See
[MCP and AI hosts](ai.md).

## A limit order stays unfilled

It fills while `run` or the desk is open, or the next time you use an `order` command. See
[orders and fills](paper.md#orders-and-fills).

## Still stuck

[Open an issue](https://github.com/iamsaquib8/stockwise/issues) with the command, the output and
`stockwise --version`. Remove keys and account details.
