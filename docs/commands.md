# Commands

Ten commands: `tui`, `watch`, `dashboard`, `statusbar`, `vault`, `backtest`, `run`, `order`,
`venue` and `mcp`, plus `connect`, which registers `mcp` with AI hosts. `stockwise <command> --help` is the
full reference.

## Options for every command

| Option | Meaning |
|---|---|
| `-w, --watch <LIST>` | Comma-separated symbols, such as `-w AAPL,BTC-USD` |
| `--config <FILE>` | Use this [`stockwise.toml`](#configuration) |
| `--json` | JSON output |
| `--csv` | CSV output (not together with `--json`) |
| `-h, --help` | Help. `stockwise -V` prints the version |

With `--json`, a failed command prints `{"error": {"code": "...", "message": "..."}}` on stderr.
Codes: `usage`, `invalid_input`, `rejected`, `not_found`, `io`, `auth`, `network`,
`rate_limited`, `venue`, `error`. Exit code `0` is success, `2` is bad arguments, `1` is any other
failure.

## Tab completion

For symbols, strategies, venues and AI hosts. **Check `stockwise --version` first: it must be 0.9.0 or
newer.** Version 0.8.2 answers with its help page, and your shell would run that text as commands.
Then add one line to your shell's start-up file:

```bash
source <(COMPLETE=zsh stockwise)    # ~/.zshrc, after compinit
source <(COMPLETE=bash stockwise)   # ~/.bashrc, bash 4 or newer
```

Your own watch list and `[[lots]]` come first. It works offline.

## tui

```bash
stockwise
stockwise tui --size 120x40
```

The live desk. Running `stockwise` with no command opens it. With `--json` or `--csv` it prints
quotes once instead.

| Key | Action |
|---|---|
| `1` `2` `3` `4` | Watchlist, chart, order book, paper execution |
| `[` `]` | Previous or next tab |
| `Tab` / `Shift+Tab` | Next or previous watch group |
| `j` `k`, arrows | Move |
| `Enter` | Chart for the selected symbol |
| `s` | Change sort order |
| `o` | Paper order ticket (`Esc` closes it). Needs a live price |
| `a` | Switch between your holdings (`[[lots]]`) and the paper account; they are never added together |
| `!` | Halt or allow new trades (the kill switch) |
| `r` | Refresh now |
| `q`, `Ctrl+C` | Quit |

## watch

```bash
stockwise watch AAPL RELIANCE.NS
stockwise watch AAPL MSFT --stream
stockwise watch --portfolio
```

One-shot quotes. `--stream` keeps updating until `Ctrl+C`. Without symbols it uses `-w`, then the
config groups, then a built-in list.

Well-known company names work: `"State Bank of India"` is `SBIN.NS`. For a symbol or name it does not
know, `watch` searches Yahoo once and suggests up to three matches. `order` takes exact symbols only.

`--portfolio` shows what your `[[lots]]` are worth, today's change and total gain, per currency and
converted to your configured `currency`. With `--paper` it shows the paper account instead. A holding
without a price or a current exchange rate is named and left out of the total. It takes no symbols.

## Alerts

```bash
stockwise watch AAPL --stream --alert "AAPL > 350" --notify desktop
```

`--alert` (repeatable) takes `>`, `<`, `crosses`, or a percent move such as `+5%` or `-5%`. Percent
alerts fire only in regular hours. An alert fires once, and again only after the price is back past
the level by 0.1%. Alerts work only while the command runs. `--notify` takes `desktop` (macOS and
Linux) and `webhook`; set `alert_webhook` in the config or `STOCKWISE_ALERT_WEBHOOK`.

## dashboard

```bash
stockwise dashboard
stockwise dashboard --port 9000 --no-open
```

Opens a page in your browser: how your `[[lots]]` did today, which of them did it, and what needs
attention. It refreshes every 5 seconds while its tab is visible. `--json` prints the same once.

| Option | Meaning |
|---|---|
| `--port <N>` | Port on this computer. Default 8788 |
| `--no-open` | Print the address without opening the browser |

- **"Why" is which holding moved the total.** StockWise reads no news and gives no advice.
- **"Today" is today at the holding's own exchange.** Older prices are named by their day.
- **Two currencies are added only through a current exchange rate.** Without one, each gets its own
  sentence.
- **Something needs attention when** a price, symbol or exchange rate is missing, one holding is 40%
  or more of the total, a holding moved 3% or more, or it is 20% or more below what you paid.
- **Paper limits come from the risk checks themselves.** The page only looks at the paper account: it
  changes nothing in it, fills no order, and never adds paper money to your holdings.
- **The page is private.** Only this computer can open it, and only with the key in its address. Each
  start makes a new key, so a bookmark does not work: run the command again. The page cannot place
  orders or change anything, and it loads nothing from outside.

## statusbar

```bash
stockwise statusbar -w AAPL,RELIANCE.NS --format tmux
stockwise statusbar --portfolio
```

A one-line quote summary with the change since the previous close. `--format` takes `tmux`,
`waybar`, `sketchybar` or `starship`; leave it out for plain text. `--pct-only` hides prices and
amounts. `--portfolio` prints your total and today's change; add `--paper` for the paper account.

## vault

Local market data. See [Data and vault](data.md).

| Command | Options |
|---|---|
| `stockwise vault pull <SYMBOL>` | `--resolution 1d` (default) or `1m`, `--from`, `--to` (`YYYY-MM-DD`), `--source nse` or `bse` |
| `stockwise vault pull --market nse` | `--from`, `--to`: the whole market's daily files |
| `stockwise vault record [SYMBOLS]...` | `--duration-secs <N>` (default 10) |
| `stockwise vault ls` | |
| `stockwise vault verify` | `--symbol <SYMBOL>` |
| `stockwise vault export <SYMBOL>` | `--format csv` (default) or `json`, `--out <FILE>` |

## backtest

```bash
stockwise backtest rsi-reversion --symbols AAPL,NVDA --walkforward --monte-carlo 500 --cpcv
```

`<STRATEGY>` is `sma-cross`, `rsi-reversion`, `breakout` or a path to a strategy file.

| Option | Meaning |
|---|---|
| `--symbols` | Symbols to test. Else `-w`, then the config groups, then `AAPL,NVDA` |
| `--from`, `--to` | First and last day (`YYYY-MM-DD`) |
| `--resolution` | `1d` (default) or `1m` |
| `--size` | `25%` of the account, or a quantity |
| `--fill` | `next-open` (default) or `close` |
| `--slippage` | `square-root` (default): [large orders](backtesting.md#large-orders) cost more. `fixed`: one cost for every size, and every order fills whole |
| `--max-volume` | The largest share of a bar's volume that orders fill, `10%` by default |
| `--report <FILE>`, `--force` | Save one HTML page; replace a file StockWise did not write |
| `--source` | `nse` or `bse`: the exchange's own files, without dividends |
| `--dividends` | `on` (default) or `off`. See [current limits](backtesting.md#current-limits) |
| `--walkforward`, `--monte-carlo <N>`, `--cpcv` | [Checks for luck](backtesting.md#checking-for-luck) |

## run

```bash
stockwise run sma-cross --symbols AAPL --resolution 1d
```

Runs a strategy on finished bars against the paper account until `Ctrl+C`. See
[Paper trading](paper.md#run). `--paper` is the default. `--live` needs `--yes-live` and does not
trade yet. `--headless` is accepted and has no effect.

## order

Paper orders, plus `order check` for an order from Kite CLI. No command sends a real order. See [Paper trading and risk limits](paper.md).

| Command | Options |
|---|---|
| `stockwise order buy <SYMBOL> <QTY>` | `--limit <PRICE>`, `--dry-run`, `--intraday` (NSE/BSE) |
| `stockwise order sell <SYMBOL> <QTY>` | same as buy |
| `stockwise order cancel <ORDER_ID>` | |
| `stockwise order status` | `--order-id <ID>`. Lists recent fills and waiting orders |
| `stockwise order positions` | Cash and open positions |
| `stockwise order currency <SYMBOL> <CODE>` | Accepts that a share is quoted in another currency now, and sets its saved prices aside. See [Currencies](paper.md#currencies) |
| `stockwise order check` | Reads an order preview from Zerodha's Kite CLI. See below |

### Check a Kite order before you send it

```bash
kite --json orders place --exchange NSE --tradingsymbol INFY --transaction-type BUY \
  --order-type LIMIT --quantity 10 --product CNC --price 1106 | stockwise order check
```

Without `--confirm`, `kite` only prints the order. `order check` reads that and shows Zerodha's
[charges](methodology.md#costs), the breakeven price, how far your limit is from the last price, and
whether the order keeps to `max_order_notional` and the kill switch in your `[risk]` settings.

- It sends nothing and needs no Zerodha login. It cannot stop an order: that is up to you.
- It covers new market and limit orders for shares on NSE and BSE, delivery (CNC) or intraday (MIS).
- It exits with code 1 when the order breaks a limit, or when a market order has no price to size it.
  A price more than 5 days old does not count. A delivery sell is taken as an exit and never failed for
  a limit. An intraday sell can be, because it may open a short.
- It warns when a limit is more than 5% on the costly side of the last price.
- It does not check your funds, today's loss or your other holdings. The last price is from the free
  feed and can be late. Funds (ETFs) and bonds are charged as shares, which can be wrong,
  and BSE charges more for some share groups.

## venue

Broker credentials in your OS keyring. See [Brokers](brokers.md).

| Command | What it does |
|---|---|
| `stockwise venue ls` | List venues, whether credentials are stored and whether a saved login has expired (`login` and `login_expires_at` in JSON and CSV) |
| `stockwise venue status [VENUE]` | The same, for one venue |
| `stockwise venue login <VENUE>` | Read credential JSON from stdin and store it |
| `stockwise venue test <VENUE>` | Fetch a quote, or ask the broker for balances |

For `openalgo`, `login` and `test` need the server's address in the settings file, and `test` reads
more than the balances. See [OpenAlgo](brokers.md#openalgo).

## mcp

```bash
stockwise mcp
stockwise mcp --transport http --port 8787
```

The MCP server. `--transport` is `stdio` (default) or `http`. See [MCP and AI hosts](ai.md).

## connect

```bash
stockwise connect --list
stockwise connect claude-code
```

Registers the MCP server with an AI host. Without a host, or with `--list`, it changes nothing.

## Symbols

| Kind | Examples |
|---|---|
| US | `AAPL`, `NASDAQ:MSFT` |
| India | `RELIANCE.NS`, `NSE:RELIANCE`, `500325.BO` |
| Crypto | `BTC-USD`, `COINBASE:ETH-USD`, `BINANCE:BTCUSDT`, `ETHUSDT` |
| Other exchanges | `LON:VWRL`, `HKEX:700`, or a Yahoo ticker such as `VOD.L` |

`watch` accepts names such as `TCS`, `NIFTY`, `BANKNIFTY`, `SENSEX` and `SPX`. `order` needs the exact ticker. Unknown `VENUE:` prefixes are refused.

## Configuration

Optional. StockWise reads `./stockwise.toml`, or else `stockwise/config.toml` in your OS config
directory (`~/.config` on Linux, `~/Library/Application Support` on macOS). Unknown keys are an
error, so a 0.8.2 config file is refused.

```toml
refresh_ms = 1000
currency = "USD"
default_mode = "paper"        # "live" is refused
# alert_webhook = "https://..."
sort = "change_pct"           # change_pct, alpha, value, custom

[display]
summary = true
holdings = true
fundamentals_strip = true
orderbook = true

[[groups]]
name = "core"
watch = ["AAPL", "BTC-USD", "RELIANCE.NS"]

[[lots]]                      # holdings to show profit and loss for
symbol = "NVDA"
qty = "25"
unit_cost = "118.40"           # in the main currency: 1.25 for a London share at 125 pence
fee = "1.00"

[[alerts]]
when = "AAPL > 350"
note = "take a look"
notify = ["desktop"]

[risk]
max_order_notional = "100000"
max_position_weight_pct = "25"
max_daily_loss = "5000"
kill_switch_armed = false

# [brokers.openalgo]          # your own OpenAlgo server; the API key goes in the keyring
# url = "http://127.0.0.1:5000"
```

Write money and quantities as strings or whole numbers, not decimals such as `1.5`.
