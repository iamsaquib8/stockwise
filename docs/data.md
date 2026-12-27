# Data and vault

## Where prices come from

No API key is needed. With one, there is a [second source](#a-second-source-for-daily-us-prices) for daily US prices.

| Instrument | Source |
|---|---|
| `BINANCE:` symbols and symbols ending in `USDT` | Binance |
| `COINBASE:` symbols and symbols ending in `-USD` | Coinbase |
| Everything else, including US and Indian stocks | Yahoo Finance |

These are free public feeds. They can be delayed, rate limited, wrong or unavailable.

`watch --stream` and the desk stream US shares and ETFs from Yahoo's unofficial feed (about 2 seconds
behind, often about one price a second) and crypto from Binance and Coinbase. Everything else is
polled, and indices are in effect polled. The desk marks each row live, polled, stale, failing or
closed. No live price means no order.

`watch`, `statusbar` and `backtest` name the source and the time of their prices. With `--json` they are
`source` (`yahoo`, `binance`, `coinbase`, `nse` and `bse` for exchange files, `massive` for the [second source](#a-second-source-for-daily-us-prices), or `own` for your own file) and
`time`; a backtest has `last_bar`, the newest day it used, instead of `time`. With several sources in one test, `source` lists them
with commas.

### When a source fails

`watch`, `watch --portfolio`, `statusbar` and `dashboard` show the last good price, marked as old. A portfolio
total leaves out a price that could not be refreshed for more than 5 minutes. `backtest` uses the saved bars and
says up to which day.

Orders, `run` and the risk checks never use such a price. Without a current price from the source, an order is
refused and a waiting order goes on waiting.

### A second source for daily US prices

When Yahoo fails, `backtest` and `signal check` can take the daily prices of US shares and funds from
[Massive](https://massive.com) (formerly Polygon) instead, with your own API key. Without a key nothing changes,
and Massive is only asked after Yahoo has failed. It was built from Massive's public documentation and tested
against a local imitation. **It has not been tried with a real key.**

```bash
stockwise venue login massive    # paste {"api_key": "..."}, then Ctrl+D
stockwise venue test massive     # reads the last close of AAPL
```

- **When it takes over.** Yahoo cannot be reached, is too slow, refuses, or answers with an error. Not when Yahoo
  says that it does not know a symbol.
- **What you see.** The report names Massive, the reason and the newest day. With `--json`, `source` is
  `massive`; a backtest also has `instead`, with the symbol, the reason and the day, and a signal has
  `source_note`.
- **Never mixed.** All prices of a share, and its dividends, then come from Massive. They are adjusted for splits
  and not for dividends, like Yahoo's. In a test of several shares, one can be from Massive and another from
  Yahoo; the report says which.
- **Two years.** StockWise asks only for what the free plan has. A test that needs older prices, also by your saved
  ones, is not shortened: it says so and names the earliest `--from`. `signal check` tests five years unless you
  give `--from`. When you give no `--from` and have no saved prices, a backtest uses the two years and says so.
- **Five requests a minute**, also on a larger plan. A share needs two, so ten shares take about four
  minutes the first time. Your other programs with the same key count at Massive too.
- **Results can differ.** A day at Massive can include trades before and after the regular session, and since
  7 December 2026 also at night. So its open, high and low can be others than Yahoo's.
- **Not used** for quotes, orders, `run`, `compare`, `vault pull`, the reports on your holdings, the market index,
  or by the AI server.
- **Your licence.** Massive's [terms](https://massive.com/legal/market-data-terms-of-service) apply to you: personal
  use only, and you must delete its prices within 30 days after your plan ends. They are in the folder `massive/`
  of the vault folder and nowhere else, so deleting that folder is enough. `stockwise folder` shows where the
  vault is.

The last good prices are kept in `stockwise/` in your OS cache directory (`~/.cache` on Linux,
`~/Library/Caches` on macOS), or in `cache/` in
[your own folder](commands.md#one-folder-for-everything). You can delete them at any time.

## The vault

Bars and recorded quotes are stored on your machine in `stockwise/vault/` in your OS data
directory (`~/.local/share` on Linux, `~/Library/Application Support` on macOS).

- `segments/`: binary `.swv` files, each with a CRC32 checksum.
- `catalog.db`: a SQLite index of those files.
- `set-aside/`: files that were damaged, or saved in another currency. StockWise does not read them.

```bash
stockwise vault pull AAPL --from 2016-01-01
stockwise vault pull BTC-USD --resolution 1m
stockwise vault record AAPL --duration-secs 60
stockwise vault ls
stockwise vault verify
stockwise vault export AAPL --out aapl.csv
```

`pull` takes `1d` or `1m`. It downloads the range, resumes, and later fetches only what is new.
Without `--from`, a first pull takes 5 years of daily bars or 7 days of minute bars. Yahoo keeps
about 30 days of minute bars. Prices are split-adjusted. `record` saves every streamed price (10
seconds by default). `export` writes daily bars.

Yahoo lists some Indian holidays as a day with yesterday's price and no volume. For Indian shares such
days are left out, also when yesterday itself [was left out](#days-with-impossible-prices).

### Damaged files

`vault verify` finds damaged and deleted files. You do not have to repair them: `pull`, `backtest` and
`run` download the month again when they need it, and say so. A damaged file is never deleted. It is
moved to `set-aside/` in the vault folder. Some data has no second copy: Yahoo no longer has old minute
bars, and nobody has the prices you recorded. You get a warning when bars do not come back.

Without a connection nothing is moved, and a backtest that needs the damaged month stops with an error.
It is the same when the download is interrupted, and for [official Indian
prices](#official-indian-prices) when the exchange no longer has the file of one of the days. The next
command that needs the month tries again.

[Your own prices](#your-own-prices) are never repaired with downloaded ones, because those are not the
same data. A backtest that needs a damaged month of them stops. Load your file again with `--replace`.

### The last day before its official close

Yahoo can list a finished US session for 10 hours or more without its close. Until the close is
there, `backtest`, `run`, `signal check` and `run_backtest` of the AI server use Yahoo's last price of that
session, and say so. That works until Yahoo lists the next session, usually when it opens. Then the day is missing until
Yahoo has its close:

- Only for the newest daily bar, only once the session is over, and only if the price lies between
  the day's low and high. Never a pre-market or after-hours price. Otherwise the day stays missing.
- It is not saved in the vault, so `vault pull` and `vault export` leave the day out. Every command
  asks for the day again until the official close is there, and then uses that.
- `run` decides on it once, at the normal time. It does not trade again if the official close differs,
  also not after a restart. Until you restart it, its averages keep the price it decided on.
- `backtest --json` lists such bars under `unofficial_closes`.

### Days with impossible prices

On some days Yahoo gives an open or a close that lies outside the day's own high and low. This is common
for London shares. StockWise never changes such a day silently. `pull`, `backtest`, `run`, alerts, the desk's
chart and the AI server name the day and what was done with it:

- **Left out**, when nobody can have traded at that price: it is more than 1% outside, it is zero, or it
  is an open that only repeats the close of the day before. An order in a backtest that waits for that
  day fills on the next one, and `run` decides nothing on it.
- **Range widened**, when it is at most 1% outside, as an auction in London can be. The high or low is
  moved to that price. The open and the close stay as Yahoo gave them.

A day is named when it is downloaded, so a recent one can be named again for about two weeks. After that,
commands use the saved prices and do not name it. A share that hardly trades can lose many days: 40% of the days in five years for the worst one tested.
If not one of 20 or more days fits, the whole answer is refused.

On Linux and macOS, new data folders are readable only by you (0700) and files are 0600.

Prices are saved with every decimal they come with. Where a month has a price that is too high for that,
such as 225,000 beside one with 16 decimals, all prices of that month are rounded to as many decimals as
fit: 13 in this case, and never fewer than 4. That also goes for prices from
[your own file](#your-own-prices), but a single row that needs too many digits is refused there.

## Your own prices

You can test on prices from a CSV file of your own, for example when the free source fails or does not
have a share.

```bash
stockwise vault import AAPL prices.csv --split-adjusted yes
stockwise backtest sma-cross --symbols AAPL --own-prices
```

`prices.csv` names its columns in the first line, in any order. The oldest row comes first:

```csv
date,open,high,low,close,volume
2026-01-05,101.5,103,100.8,102.2,1200000
2026-01-06,102.4,104.1,102,103.9,1350000
```

- **Splits.** You have to say whether the prices are adjusted for splits: `--split-adjusted yes` or `no`.
  With `no`, every backtest warns that a split looks like a sudden fall or rise.
- **Bad rows.** A missing price, a high below the low, a date that is there twice or out of order: each is
  named with its line number, and then nothing of the file is loaded.
- **Minute bars.** Add `--resolution 1m` to both commands. Times need a time zone, such as
  `2026-01-05T09:30:00-05:00`.
- **Currency.** Most symbols settle it. For the others, such as `VOD.L`, add `--currency GBP` for pounds or
  `--currency GBp` for pence.
- **Exported files.** A file from `vault export` loads without changes. Its prices are adjusted for splits
  and in the main currency, so pounds and not pence.
- **Kept apart.** Your prices are in `own/` in the vault folder and never mixed with downloaded ones. The
  backtest says `Prices: your own file`, and `"source": "own"` with `--json`. Only the market index it
  compares with is still downloaded.
- **Loading again.** `--replace` uses the new file instead of the old one. Two files are never joined.
- `vault ls --own` and `vault verify --own` list and check them. Dividends are not counted.

## Official Indian prices

StockWise can use the exchanges' own end-of-day files. No login is needed. The exchanges' terms apply.

```bash
stockwise vault pull RELIANCE.NS --source nse --from 2020-01-01
stockwise vault pull --market nse --from 2026-01-01 --to 2026-03-31
stockwise backtest sma-cross --symbols RELIANCE.NS --source nse
```

- Files are downloaded one at a time and kept. A long first load can take an hour or more. You can
  stop it and run it again. Today's file appears in the evening. Days without prices are named in the
  result, and as `missing_days` in `--json`.
- Prices are stored as traded and never mixed with other sources.
- NSE prices are adjusted for splits and bonuses with NSE's published ratios. Ratios are never guessed.
  You get a warning when the prices do not fit a ratio, or when NSE lists a split without its date.
- Rights issues, demergers and capital reductions are not adjusted; you get a warning. For
  dividends see [current limits](backtesting.md#current-limits).
- BSE (`--source bse`, from January 2024) is not adjusted at all.
- `^NSEI`, `^NSEBANK`, `^CNXIT` and `^INDIAVIX` come from NSE's index file.
- A renamed share starts at its new symbol.
