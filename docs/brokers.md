# Brokers

**StockWise does not trade with real money.** One command sends orders to a broker: `order confirm`, to
your [Alpaca practice account](#your-alpaca-practice-account). `run --live` is refused.

The broker connectors exist in code. They were built from public API documents and tested with
local mock servers. **None has been checked against a real account.** Treat all of them as
experimental.

| Venue id | Market | What the connector has | Credential JSON keys |
|---|---|---|---|
| `alpaca` | US | Orders, open orders, positions, balances; practice account only | `api_key`, `api_secret` |
| `ibkr` | Global | Connects to TWS or IB Gateway only; orders, positions and balances are not implemented | `host`, `port`, `client_id` |
| `zerodha` | India | Read-only Personal tier: holdings, MF holdings/SIPs, GTT triggers, trades, order charges, session token exchange; experimental library-only order methods | `api_key`, `access_token`, optional `api_secret` |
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
`venue test` asks the broker for balances. For `alpaca` it uses the practice account, for `ibkr` the paper
endpoint.
For the Indian brokers it reads your real account. Daily tokens expire; StockWise does not renew
them.

`venue status` shows whether a saved Zerodha, Angel One, Upstox, Dhan or Fyers login is active, about
to expire, expired or unknown. It reads what you saved and does not ask the broker, which can end a
session earlier.

## Zerodha Personal (read-only)

Zerodha's free **Personal** tier (₹0/month) gives read-only access to holdings, mutual fund
holdings and SIPs, GTT triggers, today's trades, virtual contract note charges, and session token
exchange. Public StockWise commands remain strictly read-only; experimental order placement stays
library-only.

```bash
# Exchange a daily request_token (JSON on stdin, never argv) and save in OS keyring:
echo '{"api_key":"...","request_token":"...","api_secret":"..."}' \
  | stockwise venue login zerodha --exchange

# Sync delivery holdings into holdings/zerodha.json (shows preview + diff first):
stockwise holdings sync --broker zerodha [--yes] [--json]

# Compare order check's modeled charges against POST /charges/orders:
kite --json orders place ... | stockwise order check --verify-kite
```

- **Morning flush window**: Kite access tokens expire at `06:00 IST` and Zerodha may flush tokens
  between `06:00–08:30 IST`. `venue status` reminds you of this window when a Zerodha login is
  configured.
- **No Yahoo ISIN round-trip**: `holdings sync --broker zerodha` uses the `tradingsymbol`,
  `exchange`, and `isin` returned directly by Kite Connect.
- **Ephemeral live display & double-counting guard**: add `[brokers.zerodha]` with
  `holdings = true` in `stockwise.toml` to show live Zerodha holdings in `watch --portfolio` and
  `dashboard`. If a saved `holdings/zerodha.json` snapshot also exists, StockWise shows a clear
  banner with the snapshot age noting that both are shown separately and are **not** double-counted
  in totals.
- **MCP exclusion**: no Zerodha live holdings, mutual funds, GTT triggers, or credentials are
  exposed over MCP.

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
that names OpenAlgo. On the desk that is the group called "OpenAlgo" (`]` goes through the lists), read once when the desk opens.

- **They are not your own holdings.** They are not in the totals of the holdings you typed or imported, do not replace
  them and are not saved. If you have the same shares in both, you see them twice, apart.
- **There is no gain or loss**: OpenAlgo does not say reliably what a share cost.
- **AI apps do not see them.** No MCP tool and no live resource reads them, and a test checks that. An AI app that
  can run commands on your computer can run `stockwise watch --portfolio` like you can.
- If they cannot be read, the reason is shown in their place.

## Your Alpaca practice account

Alpaca gives everybody a practice account with invented money (it calls this paper trading). An AI app can
prepare an order for it, and you send it. **This has only been tested against an imitation of Alpaca on the
developer's computer, not against Alpaca itself.** Watch your first orders in Alpaca's own dashboard.

To try it:

1. Open an account at Alpaca, switch its dashboard to **Paper**, and create API keys there. Keys of a
   practice account begin with `PK`. Keys that begin with `AK` belong to an account with real money, and
   StockWise refuses them.
2. Save them with `stockwise venue login alpaca`: paste `{"api_key": "PK...", "api_secret": "..."}` and press
   Ctrl+D. Check them with `stockwise venue test alpaca`.
3. Add this to your settings file, then restart your AI app:

   ```toml
   [practice_orders]
   alpaca = true
   ```

   If the settings file is new, or belongs to a project, first run `stockwise connect` with the name of your AI app
   in that folder, so that the app finds the file. The tools are only offered over stdio in the usual paper account,
   and not when the app is connected with `--read-only` or `--account`. An older StockWise refuses a settings file
   with this section, so restart every StockWise that still runs, such as `run`. To turn it off again, remove the
   line and restart the app.

4. Ask your AI app to prepare an order for your Alpaca practice account, such as 1 share of AAPL with a limit
   price near the last one. It answers with an ID. Nothing has been sent.
5. Within 5 minutes, in your own terminal:

   ```bash
   stockwise order confirm ID
   ```

   Read what it shows, and type the code to send the order. If the settings file belongs to a project, type
   this in that project's folder, or add `--config` with the file's path.

What is possible:

- US shares with a plain ticker, whole numbers, and a limit at most 5% worse than the last price. An order is
  good for one trading day: today, or the next one if the market has closed. You can sell only what the account
  holds and buy only with its cash. An account that has sold shares short is refused.
- Your `[risk]` limits and the kill switch count, together with the holdings, the open orders and today's
  result in the practice account. All of it is read before you see the order, and again after you typed the
  code. If something cannot be read or is not a share, nothing is sent. The same goes if the order, your limits, the
  cash, the number of shares held or the open orders changed meanwhile. Prices always move, so they only have to
  keep to the limits again.
- StockWise cannot stop other programs from trading in that account in the moment between the last look and the
  order. Do not trade there from two places at once.
- An order is sent once. If no clear answer comes, StockWise says so and never sends it again: look in Alpaca's
  dashboard.
- Trades there do not show up in StockWise's own paper account. Cancel an order in Alpaca's dashboard.

What nobody has tried yet, and what StockWise does about it:

- Whether keys of an account with real money always begin with `AK`. The address is that of the practice accounts
  whatever the key is.
- Which answers mean that Alpaca refused an order. Only the two in its definition (403 and 422) count as a
  refusal, and not when they sound as if the order is there already. After any other answer StockWise tells you to
  look at Alpaca.
- What Alpaca answers when it gets the same order twice. It counts as not clear.
- Whether its list of open orders has the waiting parts of an order with several legs. A sale must therefore
  also fit the number of shares that Alpaca calls free to sell.
- What Alpaca says about a new account, before its first full trading day. Without a value of the day before,
  nothing is sent.
- Whether a practice account says how much money was moved in or out. If not, the screen says so.

An AI app cannot confirm an order over MCP. **An AI that can also run programs on your computer can:** it can open
a terminal, read the code and type it, or change your settings. That is why orders only go to a practice
account. Do not turn this on if you mind such an AI placing practice orders by itself.

## Which share an order names

Angel One, Dhan and Upstox orders must say which exchange: `SBIN.NS` or `SBIN.BO`. The connector looks
up the broker's own id in the list that broker publishes each day and keeps that list for the day.
Without the day's list and one exact match it sends no order. If the list cannot be saved to disk, it
is still used, and the next order downloads it again (up to about 40 MB).

## Help verify a broker

Run `stockwise venue test <venue>` with your own account and
[open a report](https://github.com/iamsaquib8/stockwise/issues/new?template=broker_test_report.yml).
Remove balances, account numbers, keys and tokens before you post anything.
