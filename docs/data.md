# Data and vault

## Where prices come from

No API key is needed. With one, there is a [second source](#a-second-source-for-daily-us-prices) for daily US prices.

| Instrument | Source |
|---|---|
| `BINANCE:` symbols and symbols ending in `USDT` | Binance |
| `COINBASE:` symbols and symbols ending in `-USD` | Coinbase |
| Everything else, including US and Indian stocks | Yahoo Finance |

For NSE and BSE shares you can ask [your own broker](brokers.md#quotes-from-your-broker) first.

These are free public feeds. They can be delayed, rate limited, wrong or unavailable.

`watch --stream` and the desk stream US shares and ETFs from Yahoo's unofficial feed (about 2 seconds
behind, often about one price a second) and crypto from Binance and Coinbase. Everything else is
polled, and indices are in effect polled. The desk marks each row live, polled, stale, failing,
closed or holiday, and shows the next known holiday for the markets on your list (plain US symbols
such as `AAPL` use the NYSE list, and a price from today always wins). No live price means no order.

`watch`, `statusbar` and `backtest` name the source and the time of their prices. With `--json` they are
`source` (`yahoo`, `binance`, `coinbase`, `massive` for the [second source](#a-second-source-for-daily-us-prices), or `own` for your own file) and
`time`; a backtest has `last_bar`, the newest day it used, instead of `time`. With several sources in one test, `source` lists them
with commas.

### When a source fails

`watch`, `watch --portfolio`, `statusbar` and `dashboard` show the last good price, marked as old. A portfolio
total leaves out a price that could not be refreshed for more than 5 minutes. `backtest` uses the saved bars and
says up to which day.

Orders, `run` and the risk checks never use such a price. Without a current price from the source, an order is
refused and a waiting order goes on waiting.

The last good prices are kept in `stockwise/` in your OS cache directory (`~/.cache` on Linux,
`~/Library/Caches` on macOS), or in `cache/` in
[your own folder](commands.md#one-folder-for-everything). You can delete them at any time.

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
  `source_note`. For a symbol that the rules only look at, it is in `warnings`.
- **Never mixed.** All prices of a share, and its dividends, then come from Massive. They are adjusted for splits
  and not for dividends, like Yahoo's. In a test of several shares, one can be from Massive and another from
  Yahoo; the report says which.
- **Daily prices only.** Weekly bars are built from them and name Massive too. Bars shorter than a day never come
  from Massive.
- **Two years.** StockWise asks only for what the free plan has. A test that needs older prices, also by your saved
  ones, is not shortened: it says so and names the earliest `--from`. `signal check` tests five years unless you
  give `--from`. When you give no `--from` and have no saved prices, a backtest uses the two years and says so.
- **Five requests a minute**, also on a larger plan. A share needs two, so ten shares take about four
  minutes the first time. Your other programs with the same key count at Massive too.
- **Results can differ.** A day at Massive can include trades before and after the regular session, and since
  7 December 2026 also at night. So its open, high and low can be others than Yahoo's.
- **Not used** for quotes, orders, `run`, `compare`, `vault pull`, `signal score`, the reports on your holdings, the market
  index, or by the AI server.

**You need your own Massive account, and you are responsible for following its
[terms](https://massive.com/legal/market-data-terms-of-service).** Massive has not checked or approved StockWise, and has
not confirmed how its terms apply to it. StockWise comes with no key and no prices of Massive. Read the terms yourself;
among other things they say this:

- **Personal use only.** You may not pass its prices on. A report that you save, as HTML or with `--json`, can contain
  them, in fills and charts. Do not publish or share such a report.
- **Delete the prices within 30 days after your plan ends.** StockWise saves them only on your computer, in the folder
  `massive/` of the vault folder, so delete that folder. `stockwise folder` shows where the vault is. Reports that you
  saved yourself are where you put them.
- **Do not train AI models with them.**

For the same reason a signal that Massive's prices gave is not saved in your [signal log](commands.md#saved-signals), and
such a backtest is not kept for the dashboard, also when only its rules look at a symbol with these prices. The [list of
your backtests](commands.md#tested) has it without its results. The output says so.

## The vault

Bars and recorded quotes are stored on your machine in `stockwise/vault/` in your OS data
directory (`~/.local/share` on Linux, `~/Library/Application Support` on macOS).

- `segments/`: binary `.swv` files, each with a CRC32 checksum.
- `catalog.db`: a SQLite index of those files.
- `set-aside/`: files that were damaged, saved in another currency, or of a symbol that changed. StockWise does not read them.

```bash
stockwise vault pull AAPL --from 2016-01-01
stockwise vault pull BTC-USD --resolution 1m
stockwise vault record AAPL --duration-secs 60
stockwise vault ls
stockwise vault verify
stockwise vault export AAPL --out aapl.csv
```

`pull` takes `1d` or `1m`. Other [bar sizes](backtesting.md#bar-sizes) are not saved: `backtest` and `run`
build them from these. It downloads the range, resumes, and later fetches only what is new.
Without `--from`, a first pull takes 5 years of daily bars or 7 days of minute bars. Yahoo keeps
about 30 days of minute bars. Prices are split-adjusted. `record` saves every streamed price (10
seconds by default). `export` writes daily bars.

Yahoo lists some Indian holidays as a day with yesterday's price and no volume. For Indian shares such
days are left out, also when yesterday itself [was left out](#days-with-impossible-prices).

### Renamed shares

Use the new symbol. In every case we tried, Yahoo gives the prices from before the change under it as well,
adjusted for splits. `backtest`, `signal` and `run` then need nothing else. For what you hold, see
[New symbols](paper.md#new-symbols).

An old symbol can go to another company later. StockWise treats a symbol as such a case when three things come
together: the feed has none of the last saved days, its first day is more than 60 days after them, and it answers
a second question with the same first day. That is likely, not certain: a feed that gives the same short answer
twice looks alike. Then StockWise says so and moves all that is saved of the symbol to `set-aside/`, also minute
bars and recorded prices, so that two companies are not mixed. Nothing is deleted, but nothing there is used, and
old minute bars and recorded prices cannot be downloaded again.

`order rename` moves them at once if the feed has those days under the new symbol. If it does not, the saved
prices stay under the old one, and the command says so.

### Damaged files

`vault verify` finds damaged and deleted files. You do not have to repair them: `pull`, `backtest` and
`run` download the month again when they need it, and say so. A damaged file is never deleted. It is
moved to `set-aside/` in the vault folder. Some data has no second copy: Yahoo no longer has old minute
bars, and nobody has the prices you recorded. You get a warning when bars do not come back.

Without a connection nothing is moved, and a backtest that needs the damaged month stops with an error.
It is the same when the download is interrupted. The next command that needs the month tries again.

[Your own prices](#your-own-prices) are never repaired with downloaded ones, because those are not the
same data. A backtest that needs a damaged month of them stops. Load your file again with `--replace`.

### Missing days and odd jumps

`vault verify` tells whether the files are damaged. `vault check` tells whether what is in them is complete:

```bash
stockwise vault check INFY.NS
stockwise vault check --file my-list.txt --csv
```

It needs no connection and changes nothing. Without a symbol it checks everything that is saved, and with `--own`
the prices from your own files. For each symbol you see the first and last day, the number of days, and:

- **Days without a price** on which another saved symbol of the same market traded. This check does
  not use the list of holidays, so with nothing to compare with it only counts the weekdays without a price. Two
  shares that miss the same day hide it from each other, so it says how many were compared. NSE and BSE
  count as one market, and so do the US exchanges, each with its indices. Coins trade every day. Your own prices are
  compared with downloaded ones too.
- **Jumps** from one close to the next: a fall of more than 15%, or a rise that would undo one, that was
  there at the open already. That is how a split looks that nobody corrected. It can also be a real move.
- **Days without volume**, but not for an index.
- **Prices that end earlier** than those of the others.

None of this has to be an error. The text says what you can do about it.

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
- **Days.** A row with a date ends when its exchange closes, so rules that look at another market see only
  what had ended there by then. Where StockWise does not know the hours, and for coins, the day ends at
  midnight UTC.
- **Minute bars.** Add `--resolution 1m` to both commands. Times need a time zone, such as
  `2026-01-05T09:30:00-05:00`. `backtest --own-prices --resolution 1h` builds hours from them. That is the way
  to test hours over more than the month that the free sources keep.
- **Currency.** Most symbols settle it. For the others, such as `VOD.L`, add `--currency GBP` for pounds or
  `--currency GBp` for pence.
- **Exported files.** A file from `vault export` loads without changes. Its prices are adjusted for splits
  and in the main currency, so pounds and not pence.
- **Kept apart.** Your prices are in `own/` in the vault folder and never mixed with downloaded ones. The
  backtest says `Prices: your own file`, and `"source": "own"` with `--json`. Only the market index it
  compares with is still downloaded.
- **Loading again.** `--replace` uses the new file instead of the old one. Two files are never joined, and an
  interrupted load leaves the old prices.
- **Renamed share.** Put the days from before and after the change in one file and load it for the new symbol.
  If there was a split, the prices from before it have to be adjusted in the file.
- `vault ls --own` and `vault verify --own` list and check them. Dividends are not counted.

## Indian prices

Indian shares and indices such as `^NSEI` come from Yahoo, like US shares. Loading the daily files of NSE
and BSE is off in this version while we check the exchanges' terms. Files that an earlier build
downloaded stay in the vault folder.

## Experimental: AMFI Direct Mutual Fund NAVs (`--features personal`)

Opt-in builds compiled with `cargo build --features personal` (off in default public releases) can
track Indian mutual funds using AMFI's official, zero-key daily `NAVAll.txt` feed
(`https://portal.amfiindia.com/spages/NAVAll.txt`).

- **Symbols and ISINs**: Use `AMFI:<scheme_code>` (for example `AMFI:120503`) or let `holdings import`
  resolve `INF...` mutual fund ISINs automatically from the local AMFI catalog.
- **Caching**: The parsed catalog is cached under `cache/amfi-nav.json` inside the StockWise data folder
  and refreshed after AMFI's daily ~23:00 IST (17:30 UTC) publication window. Previous-day NAVs are
  carried forward across refreshes so day's change is shown in `holdings`, `watch --portfolio`, and
  `dashboard`.
- **Precision and scope**: All NAVs are stored and valued as exact `Decimal` INR values with their NAV
  date and age shown. Mutual funds are read-only valuation entries: `order`, `run`, `fetch_book`, and
  MCP order preparation reject `AMFI:` symbols even when historical NAVs are cached in the vault.
- **Historical NAVs**: Past daily NAVs come strictly from AMFI's official
  `https://portal.amfiindia.com/DownloadNAVHistoryReport_Po.aspx` endpoint, requested in chunks of at
  most 90 calendar days with polite pacing between requests, plus forward appends from daily
  `NAVAll.txt`. Rows are saved in the vault's existing `Bars1d` segments (`open = high = low = close =
  nav`, `volume = 0`, `unit = "INR"`, keeping catalog schema version 1) and never cache errors.
  - Because mutual funds publish one NAV per day rather than intraday OHLC or volume, charts (`tui`),
    `holdings returns`, and MCP `get_bars` label `AMFI:` series honestly as a daily NAV line (not OHLC
    candles) with source, `last_date`, and missing weekdays reported as
    `missing weekdays (may include holidays)` (plus any trailing weekday lag behind the latest publish
    window).
  - `holdings returns` routes `AMFI:` through AMFI and skips equity `PriceList` charge estimation for
    mutual fund trades.
  - Note: AMFI's history endpoint historically accepts `mf` (AMC code) and `tp` (scheme type) filters;
    when no AMC-code mapping is configured, StockWise passes `frmdt`, `todt`, and inferred `tp`.
- **Search**: When `personal` is enabled, symbol search (`find_symbol`) also searches AMFI schemes and
  prioritizes Direct Plan Growth and IDCW options.
