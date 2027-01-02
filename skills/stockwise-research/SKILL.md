---
name: stockwise-research
description: Use for looking up prices and data with StockWise - live quotes, order books, price history for US and Indian shares, ETFs, indices or crypto, watchlists, status bars, and downloading, checking or exporting the local market-data vault.
license: MIT
---

# StockWise Research

See the `stockwise` skill for symbols, currencies and config.

## MCP Tools

- Only read: `get_quote`, `get_bars`, `get_orderbook`, `find_symbol`, `list_venues`, `vault_list`, `vault_verify`, `vault_export`, `list_watchlists`
- Change local data: `vault_pull`, `create_watchlist`, `add_to_watchlist`, `remove_from_watchlist`, `delete_watchlist`

`get_bars` answers questions about prices. Give `from` and `to` (`YYYY-MM-DD`) for
certain days, and `summary: true` for a long period, such as "the high of 2024".
`vault_export` returns saved records only: use it for CSV or `ticks`. When `cut` is
set, the answer is not complete: say so, or ask for the next part with the `skip` it
names.

`get_bars` and the vault tools that only read still create an empty vault if there
is none, and bring one from an older version up to date.
`list_venues` says which venues have keyring credentials and never shows secrets.
`vault_pull` takes `from` and `to` (`YYYY-MM-DD`), downloads only what is missing
and keeps finished bars only. A series whose prices changed at the venue (a
split) is replaced.

## CLI

```bash
stockwise watch INFY.NS TCS.NS AAPL --json
stockwise watch AAPL --stream
stockwise vault pull RELIANCE.NS --from 2024-01-01
stockwise vault ls
stockwise vault verify
stockwise vault export AAPL --format csv
stockwise statusbar -w INFY.NS,AAPL,BTC-USD --pct-only
```

- `stockwise statusbar --format` takes `tmux`, `waybar`, `sketchybar` or
  `starship`. It prints a cached quote line with the change since the previous close.
- `stockwise vault record` saves live events for 10 seconds. Set `--duration-secs`
  to the time the user asked for.
- `stockwise venue ls` lists venues and keyring status.

## The Vault

`stockwise vault ls` prints where it is. `catalog.db` (SQLite) tracks
instruments, scales, resolutions and checksums. Data sits in
`segments/<venue>/<symbol>/<kind>/<YYYY-MM>.swv`: little-endian binary files with
a 32-byte `SWV1` header and a CRC32.

## Reporting What You Found

- Say where a price came from and that it can be delayed (about 15 minutes on
  NSE/BSE). Missing data stays missing: never fill a gap or estimate a price.
- Never invent buy/sell calls, price targets, stop losses or forecasts. This is
  research, not financial advice.
