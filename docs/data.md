# Data and vault

## Where prices come from

No API key is needed.

| Instrument | Source |
|---|---|
| `BINANCE:` symbols and symbols ending in `USDT` | Binance |
| `COINBASE:` symbols and symbols ending in `-USD` | Coinbase |
| Everything else, including US and Indian stocks | Yahoo Finance |

These are free public feeds. They can be delayed, rate limited, wrong or unavailable.

## The vault

Bars and recorded quotes are stored on your machine in `stockwise/vault/` in your OS data
directory (`~/.local/share` on Linux, `~/Library/Application Support` on macOS).

- `segments/`: binary `.swv` files, one per instrument, kind and month, each with a CRC32 checksum.
- `catalog.db`: a SQLite index of those files.

```bash
stockwise vault pull AAPL
stockwise vault pull BTC-USD --resolution 1m
stockwise vault record BTC-USD --duration-secs 60
stockwise vault ls
stockwise vault verify
stockwise vault export AAPL --out aapl.csv
```

`pull` accepts `1d` and `1m`. `--from` and `--to` filter what was fetched; they do not fetch
older data (see [current limits](backtesting.md#current-limits)). `record` polls quotes about once
a second. `export` writes daily bars.

On Linux and macOS, new data folders are readable only by you (0700) and files are 0600.
