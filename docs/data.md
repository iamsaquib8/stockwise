# Data and vault

## Where prices come from

No API key is needed.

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

## The vault

Bars and recorded quotes are stored on your machine in `stockwise/vault/` in your OS data
directory (`~/.local/share` on Linux, `~/Library/Application Support` on macOS).

- `segments/`: binary `.swv` files, each with a CRC32 checksum.
- `catalog.db`: a SQLite index of those files.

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

### The last day before its official close

Yahoo can list a finished US session for 10 hours or more without its close. Until the close is
there, `backtest`, `run` and `run_backtest` of the AI server use Yahoo's last price of that session, and say
so. That works until Yahoo lists the next session, usually when it opens. Then the day is missing until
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
