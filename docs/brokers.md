# Brokers

**`run --live` does not trade yet.** It checks `--yes-live`, the kill switch, Alpaca credentials
and the risk limits, then stops with an error. No StockWise command sends an order to a broker.

The broker connectors exist in code. They were built from public API documents and tested with
local mock servers. **None has been checked against a real account.** Treat all of them as
experimental.

| Venue id | Market | What the connector has | Credential JSON keys |
|---|---|---|---|
| `alpaca` | US | Orders, positions, balances; paper and live endpoints | `api_key`, `api_secret` |
| `ibkr` | Global | Connects to TWS or IB Gateway only; orders, positions and balances are not implemented | `host`, `port`, `client_id` |
| `zerodha` | India | Orders, positions, balances | `api_key`, `access_token`, optional `api_secret` |
| `angel` | India | Orders, positions, balances | `api_key`, `jwt_token` |
| `upstox` | India | Orders, positions, balances | `access_token` |
| `dhan` | India | Orders, positions, balances | `client_id`, `access_token` |
| `fyers` | India | Orders, positions, balances | `app_id`, `access_token` |
| `openalgo` | India | Read only: balances, holdings, positions, order book, quotes; can be the [source of quotes](#quotes-from-your-broker) | `api_key` |

`binance` and `coinbase` provide quotes and bars only. `venue ls` marks them as needing
credentials, but market data works without any.

## Credentials

```bash
stockwise venue login alpaca      # paste JSON, then Ctrl+D
stockwise venue ls
stockwise venue test alpaca
```

Credentials are read from stdin, never from the command line, and stored in your OS keyring.
`venue test` asks the broker for balances. For `alpaca` and `ibkr` it uses the paper endpoint.
For the Indian brokers it reads your real account. Daily tokens expire; StockWise does not renew
them.

`venue status` shows whether a saved Zerodha, Angel One, Upstox, Dhan or Fyers login is active, about
to expire, expired or unknown. It reads what you saved and does not ask the broker, which can end a
session earlier.

## OpenAlgo

[OpenAlgo](https://docs.openalgo.in) is a server you run yourself that connects to many Indian
brokers. **StockWise reads from your OpenAlgo server and sends it no orders.** The `openalgo`
connector was written from that documentation and tested against made-up answers in the same shape.
**It has not been tested against a real OpenAlgo server or broker.**

Name your server in `stockwise.toml`:

```toml
[brokers.openalgo]
url = "http://127.0.0.1:5000"
```

```bash
stockwise venue login openalgo    # paste {"api_key": "..."}, then Ctrl+D
stockwise venue test openalgo
```

- The address must be `https://`, or `http://` to this computer (`localhost`, `127.0.0.1`, `[::1]`),
  so that the key never travels unprotected.
- The key is saved with the address and sent nowhere else. If you change `url`, log in again.
- `venue test` reads the broker name, analyzer mode, funds, holdings, positions, the order book and
  a quote of `NSE:RELIANCE`, and prints how many it found.
- Money is read as rupees, so use it with an Indian broker.
- The connector is read only: an order, a cancel or a change is refused before anything is sent.
- An older StockWise refuses a settings file that has `[brokers.openalgo]`.

### Quotes from your broker

With one line at the top of the settings file, `watch`, `watch --portfolio`, `statusbar` and `dashboard` ask your
OpenAlgo server first for the prices of NSE and BSE shares:

```toml
quotes = "openalgo"            # "free" is the default

[brokers.openalgo]
url = "http://127.0.0.1:5000"
```

- **The source is named.** It is `openalgo` in the source column and in `--json`. `venue status` shows which source is
  in use for what.
- **When it fails, the free source is used, and a warning says why**: the server is away, too slow, has had too many
  requests, or does not accept the login. OpenAlgo gives the same answer for a wrong key and for an expired login at your
  broker, so first sign in to the broker in OpenAlgo again. A server that failed is left alone for a minute. In `--json`
  the reason is `source_note`.
- **At most eight requests a second**, below the smallest limit that OpenAlgo sets.
- **OpenAlgo does not say when a price was made.** During NSE hours StockWise shows the time it asked, else the end of
  the last session on a weekday. After a holiday it can name the holiday.
- **Not used** for indices, shares elsewhere, `watch --stream`, the prices on the desk, orders, `run`, backtests or AI
  apps. Without the time of a price nothing could refuse one that is too old, so orders do not use it.
- Your broker's terms apply. Read them first: they may not allow you to pass its prices on to others.

### Holdings at your broker

```toml
[brokers.openalgo]
url = "http://127.0.0.1:5000"
holdings = true
```

`watch --portfolio`, `dashboard` and the desk then also show the holdings that OpenAlgo reports, in a part of their own
that names OpenAlgo. On the desk that is the last group (`Tab` through the groups), read once when the desk opens.

- **They are not your own holdings.** They are not in the totals of the holdings you typed or imported, do not replace
  them and are not saved. If you have the same shares in both, you see them twice, apart.
- **There is no gain or loss**: OpenAlgo does not say reliably what a share cost.
- **AI apps do not see them.** No MCP tool and no live resource reads them, and a test checks that. An AI app that
  can run commands on your computer can run `stockwise watch --portfolio` like you can.
- If they cannot be read, the reason is shown in their place.

## Which share an order names

Angel One, Dhan and Upstox orders must say which exchange: `SBIN.NS` or `SBIN.BO`. The connector looks
up the broker's own id in the list that broker publishes each day and keeps that list for the day.
Without the day's list and one exact match it sends no order. If the list cannot be saved to disk, it
is still used, and the next order downloads it again (up to about 40 MB).

## Help verify a broker

Run `stockwise venue test <venue>` with your own account and
[open a report](https://github.com/iamsaquib8/stockwise/issues/new?template=broker_test_report.yml).
Remove balances, account numbers, keys and tokens before you post anything.
