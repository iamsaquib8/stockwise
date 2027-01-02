# MCP and AI hosts

`stockwise mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server. It lets an
AI assistant read market data, run backtests and place **paper** orders. It has no tool that sends an
order to a broker.

## Connect

```bash
stockwise connect --list          # hosts and whether each is detected
stockwise connect cursor          # register with one host
```

Hosts: `claude-desktop`, `claude-code`, `cursor`, `windsurf`, `vscode`, `cline`, `gemini-cli`,
`antigravity`, `codex`, `zed`, `lm-studio`, `opencode`, `goose`, `continue`. For `goose` and
`continue`, `connect` prints the steps and you add the entry yourself. A config file that changes
is backed up first (`.stockwise.bak`). `claude-code` and `antigravity` also get four StockWise
skills: `stockwise`, `stockwise-research`, `stockwise-testing` and `stockwise-paper-trading`.

`connect` also registers the settings file in use, `./stockwise.toml` or the one in your config
directory, so that the server keeps to its risk limits. Connect again if you move that file.

An AI app does not see the variables of your terminal. So if you use
[one folder for everything](commands.md#one-folder-for-everything), run `connect` with the same setting. It then
registers the folder too:

```bash
stockwise connect cursor --data-dir /home/you/stockwise-test
```

The app uses that folder until you connect again. Without the setting, `connect` goes back to the usual one. The
Claude Desktop extension (`.mcpb`) always uses the usual folder.

To add it by hand, run the command `stockwise` with the arguments `mcp --config` and the full path of
your settings file, or with `mcp` alone if you have none. For your own folder add `--data-dir` and its full path.

### Reading only

```bash
stockwise connect cursor --read-only
```

**This limits what an app can change, not what it can see.** If you have switched on [your real shares](#your-real-shares), the
app and the company behind it see those with `--read-only` too. The option itself never switches them on.

The app can then look at everything and test strategies, but it gets no tool that changes the paper account or
prepares an order. **Use this if `stockwise run` trades a strategy on your paper account.** One order by an
assistant in the middle of a long run changes the cash and the positions of the strategy, and
[the comparison with its backtest](paper.md#compare-run-with-its-backtest) is spoiled.

- `place_paper_order`, `cancel_paper_order` and the tools for your
  [practice account](#orders-for-your-alpaca-practice-account) are not there. An app that calls one anyway gets an
  error with the code `rejected`.
- `get_paper_positions` only reads. Waiting orders are not checked and new share splits are not corrected; `as_of`
  and `note` say how old the picture is.
- `vault_pull`, `run_backtest`, `compare_paper_run`, `check_signals` and a score of saved signals still download prices
  into your saved price history, because a test needs them. `run_backtest` also adds a line to the
  [list of your backtests](commands.md#tested), so that its tries count. `check_signals` saves nothing in your signal log then.

To go back, connect again without the option. If you connect again for another reason, such as an update, give the option
again: `connect` says so when an app that could only read gets all tools. To start the server yourself, use `stockwise mcp --read-only`, also with
`--transport http`. It is about the tools of this server: an assistant that can run programs on your
computer can still use the `stockwise` commands. The Claude Desktop extension (`.mcpb`) always has all tools, so connect
`claude-desktop` with the command instead.

### A paper account for an AI app

If you made [several paper accounts](paper.md#an-account-for-each-strategy), an app uses the usual one. To give it another, add the
account to the arguments of the server in the settings of that app, after `mcp`:

```json
"args": ["mcp", "--account", "trend"]
```

- The app is told the name, and answers about the paper account have it in `account`. It cannot see or use the other accounts.
- [Orders for your Alpaca practice account](#orders-for-your-alpaca-practice-account) are offered only with the usual account.
- Connecting the app again with `stockwise connect` takes your change out.

## HTTP

```bash
stockwise mcp --transport http --port 8787
```

The server is at `http://127.0.0.1:8787/mcp`. It listens on loopback only and has no password, so
any program on your machine can call it.

## Tools

There are 26 tools, grouped here by what they change. With [`--read-only`](#reading-only) there are 20.
Three more read [your real shares](#your-real-shares), only if you allow it.

| What it does | Tools |
|---|---|
| Only reads | `get_quote`, `get_bars`, `get_orderbook`, `find_symbol`, `list_venues`, `vault_list`, `vault_verify`, `vault_export`, `list_strategies`, `check_strategy`, `get_paper_fills`, `list_proposed_orders`, `preview_order`, `list_watchlists` |
| Changes watchlists | `create_watchlist`, `add_to_watchlist`, `remove_from_watchlist`, `delete_watchlist` |
| Changes saved price history | `vault_pull`, `run_backtest`, `compare_paper_run`, `get_saved_signals` with `score` |
| Changes saved price history and the signal log | `check_signals` |
| Changes the paper account | `get_paper_positions` (corrects splits and fills waiting orders first), `cancel_paper_order` |
| Places a paper order | `place_paper_order` |

No tool sends an order to a broker.

A tool that fails answers with `isError`, a `message` and a `code`, the same codes as
[`--json` errors](commands.md#options-for-every-command), such as `not_found` for a share that
the price feed does not have. `error` repeats the message for apps that read it there.

`find_symbol` sends a company name to Yahoo Finance's search and returns up to 5 candidates with
symbol, company name, exchange and currency (left blank with a note when not known). It never picks
a match by itself; pass the exact `symbol` to other tools. When another tool fails because a symbol
is not known or is ambiguous, its error names up to 3 matching symbols like the terminal command
does.

A refused order can come in two ways, so an app has to look for both. `place_paper_order` answers with a `Rejected`
`event` and its reason when the order reached the paper account and a limit blocked it. It answers with an error and
the code `rejected` when the order could not even be checked, for example because a holding has no price.
`preview_order` says `allowed: false` with a `reject_reason` instead of the event. `stage_practice_order` always
gives the error.

`get_bars` returns the newest prices, or those of the days from `from` to `to`. For a long period, `summary` gives the
first and last close, the highest and lowest price and the number of days in place of the rows. `vault_export` returns
what is saved in your price history, as JSON or CSV, also the prices that `vault record` saved.

An answer has 100 bars (`get_bars`) or 200 records (`vault_export`) unless the app asks for more with `limit`, at most
5,000. Many apps cannot show more than about 200 in a chat. An answer that does not have all of them says so in `cut`:
with `from`, and for `vault_export`, it has how many are left and the `skip` for the next part. Without `from`, `get_bars` gives
the newest bars, and `from` and `to` give older ones. If prices are added between two parts, the rows can move, so ask again
from the first part then. `get_bars` saves nothing: days that are not in your price
history come from the price feed each time.

`run_backtest` takes one `symbol`, or several `symbols` separated by commas, such as
`AAPL,MSFT,JNJ,JPM`. Several symbols share one account and must trade in one currency. This is also how
to test a `rebalance` file ([baskets](backtesting.md#baskets)). `size` sets the size of each buy, such as
`20%`, as `--size` does.

`compare_with` tests more strategies on the same bars, such as `breakout,rsi-reversion`. The answer has a
report for each, without its fills, and says how far luck explains the best one. The checks for luck count
all strategies together.

The numbers are those of `stockwise backtest` for the same strategies, symbols, dates and settings. Each test goes
into [the list of your backtests](commands.md#tested), and later tests count it. These
differences are left:

- With too few days for `walkforward`, the answer says so and has the rest of the test.
- One `strategy` on one `symbol` uses other `walkforward` windows than `--walkforward`. Windows start at 10
  days of prices, where the command needs 40.
- One `strategy` on one `symbol` without `size`: orders above your risk limits are refused instead of the
  whole test, and a test of fewer than 5 days is not refused.

`compare_paper_run` shows how far a strategy that `stockwise run` traded on paper has drifted from its
backtest, with the numbers of `stockwise compare`
([paper trading](paper.md#compare-run-with-its-backtest)). It lists the newest 50 trades that only one of
them made, and counts all. It only reads the paper account.

### A rule that you describe in the chat

You can describe a rule in your own words, also to an app that has no access to your files. The app writes it as the text
of a [strategy file](backtesting.md#strategy-files):

1. `check_strategy` says what StockWise understood: when the rule buys and sells, the size and the stops. It downloads
   nothing. An error names the line and what was expected there, so that the app can correct it. Read this part: it is
   where you see whether the app understood you.
2. `run_backtest` takes the text as `strategy`. In `compare_with` a text stands between lines with `---`, next to names and
   files.
3. Both answers have the text as `strategy_text`. To use the rule with `stockwise run`, save that as a `.toml` file yourself.

A text can have 16,384 bytes. It is read as settings only: no program runs, it cannot name a file, and StockWise does not
save the text. The [list of your backtests](commands.md#tested) keeps its settings. A rule can also [sell short](backtesting.md#selling-short), in a backtest only.

### What your rules say today

`check_signals` answers a question such as "what does my rule say today?" with the numbers of
[`stockwise signal check`](commands.md#signal): ENTER, HOLD, EXIT, OUT or NO ANSWER for each share, the reason, and how
the rule did on that share. Name the rule and the shares, or a group of your settings file, at most 50 shares in one
answer. The order is that of the command and never the best record first.

With a group, the app learns which shares you listed in it, and a name that is no group tells it the names of your groups.
StockWise tells it which of these shares you really own only if you [allow that](#your-real-shares).

**The answers are saved in your signal log**, once for each rule, share and day, as the command does. No tool changes or
deletes a saved signal. The app can leave the saving out with `save`, for example when it only tries something. An app
that is connected [for reading only](#reading-only) never saves one.

`get_saved_signals` returns the saved signals like `stockwise signal list`, or with `score` how they turned out, like
`stockwise signal score`.

All of this is the output of rules that you chose, not advice, and the answers tell the app so.

### Orders for your Alpaca practice account

These three tools are there only when you add `alpaca = true` under `[practice_orders]` to your settings file,
and never over HTTP, with `--read-only`, or with `--account`. The account has no real money. See
[how to set it up](brokers.md#your-alpaca-practice-account).

| Tool | What it does |
|---|---|
| `stage_practice_order` | Prepares an order and sends nothing. It answers with the amount, the charges, the last price and what your risk limits say |
| `list_practice_orders` | Orders that wait for you, and what became of earlier ones |
| `cancel_practice_order` | Withdraws an order that you have not confirmed |

Only you can send one, by typing a code that `stockwise order confirm` shows in your terminal. The assistant never
gets that code. An assistant that can also run programs on your computer can start that command itself and read
the code: nothing in StockWise can prevent that.

### Your real shares

An AI app sees your paper account and not your real shares. You can allow it to read those too, with this line in the
`config.toml` of your settings folder (`stockwise folder` shows where that is):

```toml
[ai_apps]
real_holdings = true
```

**Think before you add it. Your AI app, and the company behind it, then see:**

- your current holdings, imported or typed under `[[lots]]`: each share with quantity, cost, value and gain
- the dated trades that you imported: day, buy or sale, quantity, price and charges
- what your shares earned: the whole result of [`stockwise holdings returns`](returns.md), in total and for each share

Only an AI model that runs on your own computer keeps these numbers there. Nobody can take back what an app has sent.

| Tool | What it returns |
|---|---|
| `get_real_holdings` | The numbers of `stockwise watch --portfolio`, at prices of the free sources. `splits` names the shares whose number was corrected for a split or bonus issue, and those to check with your broker |
| `get_real_trades` | The dated trades of one share, newest first, as traded |
| `get_real_returns` | The numbers, the verdict and the notes of `stockwise holdings returns` |

They only read. Your name, your client code, your broker, order ids and file names are in no answer and no error.

- **It is off until you add the line,** and then the tools do not exist: an app cannot see whether you have imported
  anything. `connect` does not ask about it and never adds it. No tool can add it.
- **Only your own settings file counts.** The line does nothing in a `./stockwise.toml` or in another file that you name with
  `--config`, because such a file may come from somebody else. The server prints a note then. StockWise uses one settings
  file: if your AI app was connected with a `stockwise.toml` of a project, it does not read your `config.toml`. Connect it
  again from a folder without one.
- **Start your AI app again after you add the line.** When you remove it, the tools stop at once.
- **They are there with [`--read-only`](#reading-only) too.** That option limits what an app can change, not what it can see. It
  does not switch them on: without the line they do not exist with it either.
- **Never over HTTP,** where any program on your computer could ask, also not with `--read-only`.
- An assistant that can also run programs or change files on your computer can read the imported files or add the line
  itself. Nothing in StockWise can prevent that.

The answers are a record of the past and no advice.

## Resources

| Resource | Shows | Updates |
|---|---|---|
| `stockwise://streams/quotes` | Last prices of the first 25 symbols of your watch list, or of up to 25 others with `?symbols=AAPL,INFY.NS` | Yes |
| `stockwise://streams/orderbook/{symbol}` | The 10 best bids and asks of a coin on Binance or Coinbase | Yes |
| `stockwise://engine/runs` | Strategies that `stockwise run` trades on paper now, with their last decision, order and warning | Yes |
| `stockwise://risk/state` | Risk limits and kill switch | Yes |
| `stockwise://paper/positions` | Paper cash and open positions | No |

An app can subscribe to those with updates. The server then tells it that something changed, and the
app reads the resource again. An app that cannot subscribe reads them as before.

- One resource sends at most one update a second. The server follows at most 50 symbols, 5 order books
  and 32 subscriptions at a time, for all apps together.
- Prices are only fetched all the time while an app is subscribed. A subscription ends when the app
  unsubscribes or goes away. Updates also pause when the app has read none of many for 10 minutes;
  reading the resource again brings them back.
- Over HTTP, a session ends after 5 minutes without traffic, unless the app keeps a stream open. Its
  subscriptions end with it. While an older app is subscribed, the server also sends it a `ping` every
  100 seconds or so. An app that leaves three of them unanswered, asks for nothing for 5 minutes and
  waits for no answer counts as gone, and its session ends. If it comes back later, it has to connect and subscribe again.
- `late` is true when a price is more than two minutes old in an open market, when an order book is more
  than 6 seconds old, or when the feed does not answer. `late_note` (`note` in an order book) says why.
  You get an update when this changes, also if the prices are the same. Free NSE and BSE prices are
  about 15 minutes late.
- `last_order` of a running strategy is only ever an order of that run, not a manual one or one of
  another run.
- A strategy leaves the list when it stops. If its program was killed or crashed, it is shown as
  `not answering` after 45 seconds and leaves the list after a day.
- An app that asks for more than fits is told which resources the server follows. Those places are then
  its own; no other app can take them.
- Shares have no order book here, because the free price feed has none. The answer says so.

A running server reads `[risk]` in the settings file again for each order and preview, so arming the
kill switch there works at once. A looser limit works once the file has not been written to for a
second. If the file cannot be read, or a limit that was in it is gone, only orders that reduce a
position are accepted.

## Care

An assistant can be wrong. Check its numbers with the CLI. StockWise gives no advice, and neither
should an answer built on it. The assistant you connect can see your paper account, your risk limits,
your watch list, and the strategies that `run` trades now, with their last decision, order and warning. It sees your
real shares only if you [allow it](#your-real-shares).
