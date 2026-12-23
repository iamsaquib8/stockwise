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

On Linux and macOS, new data folders are readable only by you (0700) and files are 0600.

## Indian prices

Indian shares and indices such as `^NSEI` come from Yahoo, like US shares. Loading the daily files of NSE
and BSE is off in this version while we check the exchanges' terms. Files that an earlier build
downloaded stay in the vault folder.
