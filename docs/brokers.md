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
| `openalgo` | India | Read only: balances, holdings, positions, order book, quotes; see [OpenAlgo](#openalgo) | `api_key` |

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
- Like the other connectors, its code can place and cancel orders, but no command does. For when
  one does: NSE and BSE shares only, whole numbers, delivery (`CNC`), for the day. An order is sent
  once; after an unclear answer, or one that waits in OpenAlgo's Action Center, no other order goes
  out until StockWise is restarted, and an order simulated in analyzer mode counts as not placed.

## Which share an order names

Angel One, Dhan and Upstox orders must say which exchange: `SBIN.NS` or `SBIN.BO`. The connector looks
up the broker's own id in the list that broker publishes each day and keeps that list for the day.
Without the day's list and one exact match it sends no order. If the list cannot be saved to disk, it
is still used, and the next order downloads it again (up to about 40 MB).

## Help verify a broker

Run `stockwise venue test <venue>` with your own account and
[open a report](https://github.com/iamsaquib8/stockwise/issues/new?template=broker_test_report.yml).
Remove balances, account numbers, keys and tokens before you post anything.
