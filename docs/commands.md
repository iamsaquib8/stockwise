# Commands

Twenty commands: `tui`, `watch`, `watchlist`, `alert`, `dashboard`, `report`, `statusbar`, `holdings`, `vault`, `backtest`,
`tested`, `signal`, `screen`, `run`, `pause`, `resume`, `compare`, `order`, `venue` and `mcp`, plus `connect`, which registers `mcp` with AI hosts, and
`folder`, which shows where your data is. `stockwise <command> --help` is the
full reference.

## Options for every command

| Option | Meaning |
|---|---|
| `-w, --watch <LIST>` | Comma-separated symbols, such as `-w AAPL,BTC-USD` |
| `--config <FILE>` | Use this [`stockwise.toml`](#configuration) |
| `--data-dir <FOLDER>` | Save everything in [this folder](#one-folder-for-everything) |
| `--account <NAME>` | Use this [paper account](paper.md#an-account-for-each-strategy) instead of the usual one, in commands that use one |
| `--json` | JSON output |
| `--csv` | CSV output (not together with `--json`) |
| `--output-version <N>` | For scripts, with `--json` or `--csv`: fail unless the output has [version](stability.md#version-numbers) `N`, today `1` |
| `-h, --help` | Help. `stockwise -V` prints the version |

With `--json`, a failed command prints `{"error": {"code": "...", "message": "..."}}` as the last line on stderr.
Codes: `usage`, `invalid_input`, `rejected`, `not_found`, `io`, `auth`, `network`,
`rate_limited`, `venue`, `prices_missing`, `error`. Exit code `0` is success, `2` is bad arguments, `1` is any other
failure. Only `run --once --wait` also has [`3`](paper.md#when-a-closing-price-is-missing).

## Symbols from a file

`backtest`, `run`, `vault pull`, `signal check` and `screen check` take `--file <LIST>` instead of symbols on the command line:

```bash
stockwise backtest sma-cross --file my-basket.txt
stockwise vault pull --file my-basket.txt --from 2021-01-01
```

```text
# my-basket.txt
AAPL
MSFT, JNJ      # several on one line, with commas
```

Everything after `#` is a comment, and empty lines are skipped. Company names work as they do on the command
line, with spaces too. A symbol that cannot be read, or that is there twice under any of its names, stops the
command before it starts, and the message names each line. When a price source does not have a symbol, the
message names its line too. The report names the file (`symbols_file` with `--json`), without its folder.

The path counts from the folder you are in, also with [`--data-dir`](#one-folder-for-everything). A computer
that starts `stockwise` by itself may do so in another folder, so give it the full path of the file.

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
| `:`, `Ctrl+K` | [Commands](#commands-on-the-desk): type what you want to do |
| `?` | All keys, those of the pane with the focus first |
| `1` … `5` | The desk, the chart, the order book and the paper account on the whole screen, [approval queue](paper.md#semi-auto-approval-queue-run---propose) |
| `←` `→` | Previous or next tab |
| `[` `]` | Previous or next list |
| `Tab` / `Shift+Tab` | Next or previous [pane](#panes) |
| `H` `J` `K` `L` | The pane on the left, below, above, on the right |
| `z` | The pane with the focus on the whole screen, or all panes again. `Esc` goes back too |
| `<` `>` | The list narrower or wider |
| `-` `+` | The panes below the chart lower or higher |
| `=` | All panes in their [usual sizes](#sizes-and-what-the-desk-remembers) |
| `j` `k`, arrows | Move |
| `g` `G` | First or last row |
| `/` | [Find a share](#find-a-share) by typing |
| `w` | Manage [watchlists](#watchlist) (`c` create, `a` add symbol, `r` rename, `d` delete group, `x` remove symbol, `n` note, `<`/`>` move) |
| `d` | Take the selected symbol out of its watchlist, after a question |
| `n` | Write a [note](#notes-on-symbols) on the selected symbol |
| `W` | [Two lists side by side](#two-lists-side-by-side), or one again |
| `Enter` | The chart of the selected symbol on the whole screen |
| `s` | Change sort order |
| `o`, `b` | Paper order ticket (`Esc` closes it). Needs a live price |
| `m` | While the chart is shown: [mark your buys and sells](#buys-and-sells-on-the-chart), or not |
| `a` | Switch between your holdings (typed `[[lots]]` and [imported](#holdings) ones) and the paper account; they are never added together |
| `!` | Halt or allow new trades (the kill switch) |
| `r` | Refresh now |
| `q`, `Ctrl+C` | Quit |

### Panes

With at least 100 columns and 24 rows the desk shows several panes, all for the symbol under the cursor of the list:

| Pane | What is in it |
|---|---|
| List | Totals and your [watchlists](#watchlist) |
| Chart | Daily candles, averages and [your trades](#buys-and-sells-on-the-chart) |
| Signal | Your [note](#notes-on-symbols), what your rules said in the last 7 days, and its place in the newest [screen](#screen) |
| Book | The best prices on both sides. Free share feeds have none; Binance and Coinbase pairs do |
| Paper & risk | What the paper account holds, orders that wait, its cash and your limits |

- **From 120 columns** all five are shown. From 100 to 119 there is one below the chart: the last one that you went to.
- **Smaller windows** show one pane at a time, and `Tab` goes to the next.
- **`j` and `k` move the list** whatever pane has the focus, and `o` opens a paper ticket for that symbol. `a` and `d` belong to the
  pane with the focus.
- Only what is on the screen is asked for. A bright border and a `>` mark the focus.

*Changed since 0.9.0:* `Tab` changed the list and `[` `]` the tab. Lists are `[` `]` now, and tabs are `1` to `5` or the arrows.

### Sizes, and what the desk remembers

`<` and `>` move the edge beside the list, `-` and `+` the one below the chart. No pane gets too small to read. `=` gives all
panes their usual sizes and ends the zoom. Sizes are saved as a part of the window, so they fit a larger or a smaller one too.

The desk opens as you closed it: with these sizes, the same pane and the zoom. This is in `desk.json` in
[the data folder](#folder). Your settings file is not changed. If the file is damaged, the desk says so and has its usual
look, and the next change replaces the file. To start afresh, close the desk and delete it.

The line above the keys says what happened last: green when something was done, red when it failed or trading is halted,
yellow for what to look at, and gray for the answer to a key.

### Commands on the desk

Press `:` or `Ctrl+K` and type a few letters of what you want: `coins` opens your list "Coins", `rename` renames the one on
screen, `book` opens the order book. The arrows choose, `Enter` does it, `Esc` closes the line. Every command shows its key, so
you can learn it on the way. No command places an order: the one for an order only opens the paper ticket.

The bottom line shows the keys that work now, as many as there is room for, and at the end how prices arrive: `● live`, `○ polled`,
or how many symbols have no current price.

### Buys and sells on the chart

The chart marks each trade of its share on its day, at its price: `▲` bought, `▼` sold, `◆` both on one day. A number
beside a mark says how many trades it stands for, `+` when there are ten or more. In a narrow window, days that share a
column share a mark.

- **Whose trades:** first those of the paper account. `a` switches the chart to the trades you
  [imported](#holdings), and back. The two are never mixed. On the other tabs `a` switches the lists instead.
- **The line below the chart** names the newest trade in view: quantity, price, day, and the strategy that made it, or you. It
  also counts the trades that have no mark: older or newer than the chart, or on a day without a candle.
- **After a split** older trades are shown in today's shares, at today's price. For imported trades the desk asks the price
  source for splits. Until it has an answer it draws none of them and says so.
- **`m`** switches the marks off and on.

It only reads: neither the paper account nor your files change.

### Two lists side by side

`W` puts the next list beside the one on screen, such as India on the left and coins on the right.

- **`Tab` goes from one to the other.** Beside the chart they stand one above the other (`K` and `J`); `z` puts them side by side
  on the whole screen (`H` and `L`). Each keeps its own symbol, order (`s`) and list (`[` `]`), and both get live prices.
- **Everything else follows the list with the focus:** the summary on top, the chart, the order book and the order ticket.
- **Below 100 columns** the desk shows the one with the focus and names the other in its title.
- **`W` again** shows one list, the one with the focus. The desk does not remember two lists when you close it.

### Lists that fill themselves

After your own lists the desk has up to four more. `]` reaches them, and each is there only while it has something in it (an empty one stays visible with `(nothing now)` while it is shown in either pane).

| List | What is in it |
|---|---|
| Holdings | All your holdings, typed and [imported](#holdings), also those that are in another list |
| Paper | The open positions of the paper account |
| Signals | Shares for which a rule said ENTER, HOLD or EXIT in the last 7 days, from your [saved signals](#signal). The newest answer of each rule counts |
| Screen | What the [screen](#screen) that you saved last chose. The sort order `CUSTOM` (`s`) has the best place first |

- **The line below the list** says why the selected share is in it: which rule said what on which day, or its place in the screen.
  They are saved answers of your own rules, not advice, and the desk does not calculate them again.
- **Holdings and Paper always show their own numbers,** so with `W` they can stand side by side. `a` goes from one to the other.
- **You cannot change them.** `w`, then `a` puts the selected share into a watchlist of yours. They are not in
  `watchlists.json`, and AI apps and `stockwise watchlist` do not see them.
- **An open desk follows** new paper orders, signals and screens by itself.

### Find a share

Press `/` and type a part of a symbol, such as `bank`. The desk goes to the first share that contains it: in the group on
screen first, then in the others.

- **`Enter`** stays there, **`Esc`** goes back to where you were. `/` and `Enter` without a letter goes to the next match.
- **While the line is open, every letter goes into it.** `q`, `o`, `!`, `s` and the digits do nothing else then. Only
  `Ctrl+C` still quits.
- **A share that is in no list:** type its exact symbol, such as `INFY.NS`, and press `Enter`. If a price source knows it, it
  gets a price and a chart in the group "Looked up" until you close the desk. Your settings file is not changed. An
  unknown symbol is told and not added.

## watch

```bash
stockwise watch AAPL RELIANCE.NS
stockwise watch AAPL MSFT --stream
stockwise watch --portfolio
```

One-shot quotes. `--stream` keeps updating until `Ctrl+C`. Without symbols it uses `-w`, then the
config groups, then a built-in list.

Each row names the source of the price and when the market made it, in your local time: the hour for a
price of today, the date for an older one. Binance and Coinbase prices carry the time you asked.
`--json` and `--csv` have `source` and `time` (UTC).

When a source does not answer, the row shows the last good price that `watch` or `statusbar` saw, with its
age. In `--json` it is under `last_good`, and `last` stays empty. If no symbol has a current price, the
command still ends with exit code 1. [Orders never use such a price](data.md#when-a-source-fails).

Well-known company names work: `"State Bank of India"` is `SBIN.NS`. For other names see
[Symbols](#names-stockwise-does-not-know).

`--portfolio` shows what your holdings (typed `[[lots]]` and [imported](#holdings) ones) are worth, today's change and total gain, per currency and
converted to your configured `currency`. With `--paper` it shows the paper account instead. A holding
without a price or a current exchange rate is named and left out of the total. It takes no symbols.

`OF TOTAL` is how much of your money is in each holding: its part of the total in your configured `currency`
(`pct_of_total` in `--json` and `--csv`).

- A holding that is left out of the total has no percent. The others are then percents of the rest, and the text says so.
- A share counts once with all that you hold of it, also when you typed one part and imported another. NSE and
  BSE are two listings with their own prices, so `INFY.NS` and `INFY.BO` are two lines.
- A short position has no percent and does not change those of the others: they are parts of what you own. The
  total itself does count what you owe.
- With `--paper` they are parts of the open positions, without the cash. What your broker's server reports has
  percents of its own total.

Prices of NSE and BSE shares can come from [your own broker](brokers.md#quotes-from-your-broker), and `--portfolio` and
`dashboard` can also show [what your broker holds](brokers.md#holdings-at-your-broker), apart from your own holdings.
Both need a setting.

## watchlist

```bash
stockwise watchlist ls
stockwise watchlist show core
stockwise watchlist note TCS.NS "wait for the results on 12 January"
stockwise watchlist create bse-smallcaps SHILCTECH.BO NETWEB.BO
stockwise watchlist add bse-smallcaps SHILCTECH.BO,NETWEB.BO
stockwise watchlist remove bse-smallcaps NETWEB.BO
stockwise watchlist delete bse-smallcaps
stockwise watchlist rename core india
stockwise watchlist move bse-smallcaps 1
```

Manage the watchlists shared between the desk, the CLI and AI apps. The `[[groups]]` of `stockwise.toml`
are where lists start. The first change copies every list into `watchlists.json` in the data folder, which
then decides their symbols, names and order; `stockwise.toml` is never modified. An open desk reloads
changes automatically. All subcommands support `--json` and `--csv`.

| Subcommand | Action |
|---|---|
| `ls` | List the watchlists and their symbols |
| `show <NAME>` | One watchlist, with your notes |
| `note [SYMBOL] [TEXT]` | Write a [note](#notes-on-symbols) on a symbol. Without a text it shows the note, without a symbol all notes. `--clear` forgets one |
| `create <NAME> [SYMBOLS...]` | Start a watchlist after the others (spaces or commas between symbols) |
| `add <NAME> <SYMBOLS...>` | Add symbols to the end of a watchlist (spaces or commas between symbols) |
| `remove <NAME> <SYMBOLS...>` | Take symbols out of a watchlist (spaces or commas between symbols) |
| `delete <NAME>` | Delete a watchlist (`stockwise.toml` is unchanged) |
| `rename <NAME> <NEW_NAME>` | Give a watchlist another name |
| `move <NAME> <PLACE>` | Put a watchlist in another place on the desk (from `1` for the first group) |

### Notes on symbols

Write down why you watch a share, or the price you wait for: one line of up to 200 characters. On the desk `n` opens it for the
selected symbol, and an empty line forgets it. It is shown below the list while the symbol is selected.

- **A note belongs to the symbol,** not to a list. It stays when you remove the symbol from a list or delete the list.
- **Notes are in `watchlists.json`** on your computer. StockWise gives them to no AI app: the watchlist tools leave them out. An AI
  app that may read your files or run commands can still see them.
- **An older StockWise** refuses a file with notes, and says so, because it would lose them. Without notes it can read the file.

## Alerts

StockWise can tell you about prices, paper orders, risk limits and lost price feeds. It does so only while
a command runs. To get price alerts without leaving a window open, let the computer start
[`alert check`](#check-your-alerts-once) now and then.

### Triggers you write

```bash
stockwise watch AAPL --stream --alert "AAPL > 350" --notify desktop
stockwise watch COINBASE:BTC-USD --stream --alert "COINBASE:BTC-USD imbalance > 0.6"
```

`--alert` is repeatable, and `[[alerts]]` in `stockwise.toml` holds the ones you keep.

| Condition | Fires when |
|---|---|
| `AAPL > 350`, `AAPL < 300`, `AAPL crosses 320` | The price is past the level. `crosses` waits until the price changes sides |
| `AAPL +5%`, `AAPL -5%` | The price moved that far since the previous close, in regular hours |
| `COINBASE:BTC-USD spread > 0.05%` | The gap between bid and ask is that wide (crypto feeds) |
| `COINBASE:BTC-USD imbalance > 0.6` | The top 10 levels of the order book (Binance, Coinbase) lean that far, from -1 (all offers) to 1 (all bids) |
| `AAPL rsi(14) > 70`, `AAPL 1m close crosses above sma(20)` | An indicator of the [strategy rules](backtesting.md#rules) holds on a finished daily or minute bar |

An alert fires once, and again only after the condition was clearly false. When a feed has no bid
and ask, or no order book, StockWise says so.

### Check your alerts once

```bash
stockwise alert check --dry-run     # shows what it would tell
stockwise alert check
```

This checks every `[[alerts]]` of your settings once, sends what is new to the targets under its `notify`, and ends.
StockWise installs nothing: your own cron, launchd or systemd starts it, such as every 5 minutes.

```toml
[[alerts]]
when = "INFY.NS > 1700"
notify = ["slack"]
```

- **Told once.** What was told is kept in `alerts.db` beside `paper.db`. While the condition stays true, the next checks
  say nothing. It is told again after a check at which it was clearly false (0.1% back past the level), and a percent
  change also in the next session.
- **It sees only the prices at the time of a check.** A price that is past the level for a minute between two checks is
  missed. `watch --stream` sees it.
- **`crosses` compares with the check before.** The first check only takes note of the price, and says so.
- **Old prices.** The last price of a day that came after the check before is judged once, also when the market is closed,
  and the message says when it was made. The same price is never told twice. For Indian shares such a price
  need not be the day's close, which can come from the auction that ends at 15:40.
- **A percent change** counts for prices of regular trading only. The last one of them counts also when the check comes
  after the close. A price from before the open or after hours does not.
- **Daily indicators** are judged on finished days only, and on every day since the check before.
- **`spread` and `imbalance`** need a stream, so they are named and left out.
- **A message that does not go out** is sent by the next check, with the time when it happened. If a target took a
  message but its reply got lost, it gets it twice, with the same `id` for a webhook.
- **Two checks at the same time** send one message.
- **`watch --stream` keeps no notes**, so it can tell the same thing a second time.

| Exit code | What it means |
|---|---|
| 0 | Every alert was checked, and every message went out. Whether something was told is in the output (`result` and `sent` with `--json`) |
| 1 | A price source did not answer, an alert cannot be judged, or a message did not go out. The output names it. The other alerts were checked and told |
| 2 | The command was typed wrong |

With cron, on a computer that is set to Indian time. The first two lines are for Indian shares, from 9:15 to a last check
at 16:00. The other two are for US shares, whose hours move by one hour with summer time there, so the lines cover both:

```text
*/5 9-15 * * 1-5      /home/you/.local/bin/stockwise alert check >> /home/you/alerts.log 2>&1
0 16 * * 1-5          /home/you/.local/bin/stockwise alert check >> /home/you/alerts.log 2>&1
*/5 19-23 * * 1-5     /home/you/.local/bin/stockwise alert check >> /home/you/alerts.log 2>&1
*/5 0-2 * * 2-6       /home/you/.local/bin/stockwise alert check >> /home/you/alerts.log 2>&1
```

Each start checks all your alerts, whichever market is open. cron starts in no particular folder and may not reach your
keyring: put the settings into `config.toml` in your [config directory](#configuration) or name them with
`--config`, and see [what else holds for a start by the computer](paper.md#signal-check-once-a-day). Send yourself a test
first, with `stockwise alert test slack`.

### What StockWise tells you by itself

Set `notify` in `stockwise.toml` to hear about these:

```toml
notify = ["desktop", "slack"]
```

- a paper order filled, partly filled, refused or cancelled
- an order blocked by a risk limit, and the daily loss limit reached
- a strategy that `run` paused, because it [lost too much](paper.md#stop-after-a-long-loss) since its best day
- the kill switch turned on, while `run` or the desk is open
- a start of `run --once` that failed, or that came too late for a day (a missed day is not told to
  PagerDuty)
- with `signal check --tell-changes`, a [rule that changed](#a-message-when-a-signal-changes) to ENTER or EXIT, or a
  check that failed. Signals are not told to PagerDuty
- a price feed lost, and back, while prices stream (`watch --stream`, `vault record`, `run`, the
  desk). A feed is lost when it answers for none of the symbols you follow. One symbol that keeps
  failing while others have prices is told by its name, and not to PagerDuty

A `--dry-run` sends nothing.

### Targets

`desktop` needs nothing (macOS and Linux). Save the address of any other target once, in the OS
keyring. `alert set` reads it from stdin, so it stays out of your shell history.

```bash
stockwise alert set slack
stockwise alert test slack
stockwise alert forget slack
```

| Target | What to save |
|---|---|
| `webhook` | Any URL. It gets JSON with `event`, `subject`, `message`, `time` (when it happened) and `id` |
| `slack` | An incoming webhook: `https://hooks.slack.com/services/…` |
| `discord` | A channel webhook: `https://discord.com/api/webhooks/…` |
| `telegram` | `https://api.telegram.org/bot<token>/sendMessage?chat_id=<chat>` |
| `pagerduty` | The routing key of an Events API v2 integration. Fills and cancellations are not sent; a feed that comes back resolves its incident |

Instead of the keyring you can set `STOCKWISE_ALERT_SLACK` (and `_DISCORD`, `_TELEGRAM`, …). For
the webhook, `alert_webhook` in the config also works. Addresses must be `https://`, or `http://`
on your own computer.

A `./stockwise.toml` may come with a folder from somebody else, so its `alert_webhook` is used for
your `--alert` and `[[alerts]]` conditions only. Orders, risk limits and price feeds go to an address
you saved with `alert set`, set in `STOCKWISE_ALERT_…`, or wrote in the `config.toml` in your OS
config directory or in [your own folder](#one-folder-for-everything). A `notify` in any file only chooses among those. A file named with `--config`
counts like `./stockwise.toml`, unless it is that `config.toml`.

- Messages carry no account number and no balance.
- A target that is slow or down never delays trading or prices. StockWise warns about it once.
  A one-off command such as `order` prints its result first, then may take about 6 seconds to exit,
  also when your keyring is still asking you.
- The same thing is told at most once a minute (orders stopped by the kill switch or the daily loss
  count as one thing, whatever the symbol), the daily loss once a day, and no more than 30
  messages go out in a minute. The next message says how many were left out. A daily loss, the kill
  switch, a blocked order and a lost or returned feed are never left out for that limit.
- A chat message sent more than a minute late says when it happened. A paper fill has the time the
  account records: for a fill from a price bar, the bar's open.
- A target that falls behind, as after hours of being down, keeps the newest 64 other messages
  waiting, and the next one says how many older ones were left out. A daily loss, the kill switch,
  blocked orders and lost or returned feeds are all kept while the command runs.
- A target that could not be reached, or says to wait up to 5 seconds, is tried once more. After other server errors
  only `webhook` and `pagerduty` are, because they can tell a repeated message by its id.
- A daily loss, the kill switch, a blocked order and a lost or returned feed are tried again, at most
  a minute apart, until the target takes them or the command ends. A chat may then show one twice.
  If the target refuses one for good, or the command ends first, StockWise shows it on screen.

## dashboard

```bash
stockwise dashboard
stockwise dashboard --port 9000 --no-open
```

Opens a page in your browser. It refreshes every 5 seconds while its tab is visible. `--json` prints the first view once.

- **Today:** how your holdings (typed `[[lots]]` and [imported](#holdings) ones) did, which of them did it, and what needs
  attention.
- **Holdings:** each share with its part, value, latest day and average cost, as in `watch --portfolio`, and its profit after
  charges next to the same money in the index, as in [`holdings returns`](#what-your-shares-earned). Sort it by a column, show one
  market or one of your `[[groups]]`, or search it. Below are the weights with a line that you move, your shares and the same
  money in the index on each day, and how far both were below their best day.
- **Screens:** read-only view of saved screens from `screens.db`, showing the history, chosen symbols, counts, changes
  from the previous screen, and sources.
- **A share:** open it from Today, from Holdings or with `/`. Its closing price over 1 month to 10 years, with your own buys
  and sales, your average cost, the 200-day average, dividends, splits, and the ENTER and EXIT that one of your rules
  [gave](#saved-signals). Below it are your trades, the last answer of each rule, and your notes on paper orders.
- **Paper:** each strategy that [`run`](paper.md) has traded with paper money, baskets and screens too, next to its index and with the verdict
  of [`report`](#report). Open one to see its return on each day, how far it is from its backtest, as in [`compare`](#compare),
  and its trades with the reasons, as in `order trades`.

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
- **The percent beside a holding** is its part of the total, by [the same rules as in `watch --portfolio`](#watch).
  The 40% above is this number.
- **Paper limits come from the risk checks themselves.** The page only looks at the paper account: it
  changes nothing in it, fills no order, and never adds paper money to your holdings.
- **Older prices of a share** are the saved ones at first. When you open a share, StockWise also asks the price source for
  10 years of its daily prices, dividends and splits, at most once an hour. They stay in memory and are not saved. Without
  them your trades are in the list and not on the chart, because it is not known whether the share was split since.
- **What your shares earned** needs your [dated trades](#dated-trades). When you open Holdings, StockWise asks the price source for
  the prices of all shares you traded, at most once an hour, and works it out behind the page. Nothing of it is saved. Shares
  outside India are not measured.
- **What your paper strategies did** is worked out behind the page with the prices of their shares, at most once an hour, and
  again after a start of `run` and after a trade. Prices that are not saved yet are asked for and not saved. When the saved
  ones no longer fit the source, as after a split, the page does not compare: `stockwise compare` loads them again. It
  does not compare a strategy whose rules look at dividends or company figures either, and shows that command. The two
  percents differ: next to the index it is of the money that the strategy used at most, and next to the backtest it is of
  the whole paper account.
- **The line for the largest share** is only arithmetic. It is forgotten when you leave the page, changes no setting, counts no
  charges and no tax, and is no advice.
- **The fall below the best day** counts only how prices and dividends moved. Money that you put in or took out is no gain and no fall.
- **`h` hides your amounts,** numbers of shares and costs, so that you can show the screen to others. On the chart the line of
  your average cost goes away, and your trades show only their day. Percents and prices stay, and
  the arrows beside your gains go away. On Holdings the value over time goes away too, and the list cannot be sorted by an
  amount. Your browser remembers this, and light or dark (`t`).
- **Keys:** `1` to `4` open a view, `/` finds a share, `j` and `k` move, `Enter` opens, `[` and `]` change the period, `←` and
  `→` read a chart, `Esc` goes back, `?` lists them. Without JavaScript all views open and show their charts and tables.
- **The page is private.** Only this computer can open it, and only with the key in its address. Each
  start makes a new key, so a bookmark does not work: run the command again. The page cannot place
  orders or change anything, and it loads nothing from outside. Its addresses have a number for each share and strategy and never
  the name, because browsers keep addresses.

## report

```bash
stockwise report
stockwise report --month 2026-11 --no-open
```

Writes one page about a month: your real shares, each paper strategy, and the index, after charges. Each one
gets a verdict: ahead of the index, behind it, or too early to tell. The rules are in
[What your shares earned](returns.md#ahead-behind-or-too-early-to-tell).

| Option | Meaning |
|---|---|
| `--month <YYYY-MM>` | Month to report on. Default: the last one that is over |
| `--no-open` | Save the page without opening the browser |
| `--daily` | With `--json`: also what each paper strategy and its index were worth on each day, as `days` |

- **Real and paper money are never added together.** Each has its own part.
- **It names what is missing or not certain,** such as days on which a paper strategy was off, a price that is
  not known, or charges that are an estimate.
- **The page is private.** It is saved in `reports/` beside the paper account: in `stockwise/` in your OS data
  directory, or in [your own folder](#one-folder-for-everything). It is readable only by you on Linux and macOS. It has no scripts and loads nothing. The same month again replaces it,
  unless prices could not be loaded this time.
- **When prices cannot be loaded** for your shares or for the strategies, the other side is still reported.
- **A month is over** once its last day has ended in UTC, so that the market in New York has closed too.
- `--json` prints the same, and saves and opens nothing.
- **With [several paper accounts](paper.md#an-account-for-each-strategy)** each strategy is reported for each account, and they are never
  added together. `--account <NAME>` leaves out the others and saves a page of its own, such as `2026-11-trend.html`.
- It only reads the paper accounts and your imported trades.

## statusbar

```bash
stockwise statusbar -w AAPL,RELIANCE.NS --format tmux
stockwise statusbar --portfolio
```

A one-line quote summary with the change since the previous close. `--format` takes `tmux`,
`waybar`, `sketchybar` or `starship`; leave it out for plain text. `--pct-only` hides prices and
amounts. `--portfolio` prints your total and today's change; add `--paper` for the paper account.

Plain text ends with the source and the time of the oldest price. In a status bar there is no room for
it, except in the tooltip of `waybar`. `--json` and `--csv` always have `source`, `time` (UTC) and, without
`--portfolio`, `age_seconds`.

When a source does not answer, the last good price stays, marked with its age: `(stale, 3h old)`. `--json` has
`"stale": true`.

## holdings

```bash
stockwise holdings import holdings.xlsx --broker groww
stockwise holdings import holdings.csv --broker csv
stockwise holdings trades orders.xlsx --broker groww
stockwise holdings trades tradebook.csv --broker zerodha
stockwise holdings trades trades.csv --broker csv
stockwise holdings returns
stockwise holdings rebalance --max-weight 20%
stockwise holdings risk --max-single 20 --max-sector 35
stockwise holdings income --overrides distributions.toml
```

`risk` checks concentration cap breaches, sector exposure, and rolling beta/correlation against
`^NSEI` (INR) and `^GSPC` (USD) using daily bars saved in the local vault. Thresholds can be set
in `stockwise.toml` under `[portfolio_risk]` (`max_single_holding_pct`, `max_sector_pct`,
`top5_concentration_pct`, `rolling_window_days`) and manual sector mappings under `[sectors]`
or `holdings/sectors.csv` in your settings folder (or `--sectors-file`). Unmapped symbols are shown as
`Unclassified`, and currencies are never mixed silently. Supports `--json` and `--csv`.

`import` reads your real shares from the file your broker lets you download, so that you do not have to type
them. It knows the files of Groww and Zerodha, and a [CSV format of its own](#any-broker-csv) for any other
broker. There is no login, no key and no order.

1. In Groww, open Profile, Reports, Holdings, and download the statement for stocks. In Zerodha's Console, open
   Portfolio, Holdings, and [download the XLSX file](https://support.zerodha.com/category/console/portfolio/articles/holding-report).
2. If the `.xlsx` file is password-protected (Groww's help says the password is your PAN in capitals),
   StockWise decrypts it in memory without writing a plaintext copy to disk: it asks with a hidden
   prompt in a terminal, or accepts `--password-stdin` or `--password-keyring <PROFILE>`.
3. Run the command. It shows what it found and asks before it saves anything. Without a terminal it saves
   only with `--yes`.

| Option | Meaning |
|---|---|
| `--broker <NAME>` | Broker the file is from: `groww`, `zerodha` or `csv` |
| `--match <ISIN=SYMBOL>` | Symbol of a share that was left out. Repeatable |
| `--password-stdin` | Read the password for an encrypted `.xlsx` file from stdin (one line) |
| `--password-keyring <PROFILE>` | Read the password for an encrypted `.xlsx` file from the OS keyring (`holdings-password:<PROFILE>`) |
| `--yes` | Save without asking |

The desk, `watch --portfolio`, `statusbar --portfolio` and `dashboard` then show these shares.

- **What leaves your computer.** The file has ISINs and no symbols. StockWise sends each ISIN to Yahoo's
  search and remembers the match, also when you do not save, so that it asks only once. If the answer is a
  BSE symbol, it looks for the same one on NSE. Nothing else of the file is sent: no names, quantities,
  amounts or client codes. After that, prices are asked for by symbol, as for every holding.
- **No guessing.** A match counts only if it is a single share on NSE, or else on BSE, and its name fits
  the one in the file. Zerodha's file has symbols and no names, so there the symbol has to be the same. Every other share is named and left out. If you know its symbol, import again with
  `--match INE021A01026=ASIANPAINT.NS`. The same option corrects a symbol that has changed.
- **Shares without a cost,** such as ones moved in from another broker, are left out too. Type them under
  `[[lots]]`.
- **Where it is saved.** In `stockwise/holdings/` in your OS config directory, or `holdings/` in
  [your own folder](#one-folder-for-everything). It is readable only by you on Linux and macOS, and never in
  the current folder. Your name and client code are not read or saved.
- **Importing again.** The same file changes nothing. A newer one replaces the shares of that broker and
  nothing else. An older one is refused, and so is one without a date if the saved shares have one.
- **Typed `[[lots]]` stay.** If you typed the same shares before, both are counted. The import tells you
  which ones.
- **Splits and bonus issues** after the date of the file are applied when your holdings are shown: on the desk, in
  `watch --portfolio`, `statusbar --portfolio` and `dashboard`. The number of shares and the average cost change, and
  what you paid in all stays the same. A note says so. The ratios are Yahoo's, asked for once a day for each share.
  - The saved file is not changed, so a newer import is never corrected a second time.
  - The new number counts from the first price of the new shares.
  - A broker can add bonus shares some days after that day. For a file from the first four days, StockWise changes
    nothing and asks you to compare the number.
  - Nothing is guessed. After a demerger or a split without a clear ratio, and for a file without a date, the
    share is named and stays as it is. Import a new file then.
  - Typed `[[lots]]` have no date either. For 90 days after a split a note names the share and the ratio, also when you have
    changed the lot already.
  - A fraction of a share stays visible. Your broker pays it out in cash, so its next file has fewer.
- A row that cannot be read is named by its number, and then nothing is imported. A file in which a needed
  column is missing or there twice is refused too: neither Groww nor Zerodha documents its files, so StockWise
  reads only the names it knows. For Zerodha they come from public programs that read the same files, and nobody
  has tried StockWise with a real one yet. Columns it does not need are ignored.
- **Pledged shares at Zerodha** are still yours, so they are added to the available ones, and the summary names
  them. Zerodha does not say how its file counts them, so compare the number with Console. A share of which
  some are marked as discrepant is left out.
- Mutual funds are not read. For Zerodha the summary says how many there are.

To forget an import, delete `groww.json` or `zerodha.json` in that folder.

### Dated trades

A holdings file does not say when you bought. `holdings trades` reads your buys and sells with their dates
from Groww's "Stocks Order History":
[Profile, Reports, Transactions](https://groww.in/help/my-account/ma-others/where-can-i-get-the-transaction-history),
or from Zerodha's tradebook for shares, as CSV or `.xlsx`:
[Console, Reports, Tradebook](https://support.zerodha.com/category/console/reports/articles/where-can-i-see-all-the-trades-i-ve-taken-for-a-particular-period).
It shows a summary and asks before it saves. `--broker`, `--yes`, `--password-stdin` and `--password-keyring` work as for `import`.

- **No charges.** Neither file has any, so StockWise says that they are not known. It does not count them
  as zero and does not estimate them here; [`holdings returns`](returns.md#your-return) does, with the broker's price
  list. Groww's file has no price either: it is the order's value divided by its quantity.
- **Several files.** Import one for each period, also overlapping ones. An order that is saved already is
  not added again. If a file was made while an order was still being filled, the larger quantity counts,
  whichever file you import first, and the summary says so. A file that has a saved order as another share
  or with the other side is refused. Zerodha gives at most 365 days in one file.
- **Zerodha lists trades, not orders.** An order that was filled in parts has several, and each counts once. They
  are told apart by exchange, day, order id and trade id. Some old lines have no trade id. Then the share, side,
  quantity, price and time count too, and two lines that are the same in all of it are two trades.
- **A Zerodha line without an ISIN** is refused, because it is not certain which share it is. If you know the ISIN,
  write it into the CSV file with a text editor.
- **Compared with your holdings.** After `holdings import`, the summary names every share whose number does
  not follow from the trades. Splits and bonus issues after a trade are counted, with the ratios Yahoo
  names; for that, the symbols of your trades are asked for. Shares from an IPO, a gift, a demerger or
  another broker are in no order history, so they show up as a difference. Run the command with the same
  file again to compare again.
- **Refused** are files without the columns it needs, or with one of them twice, and rows that are not certain, such as an unknown order status,
  a date a spreadsheet has rewritten, or an order that is there twice. Use the file as downloaded.
- Cancelled, rejected and failed orders are left out and counted. Futures, options, currencies and mutual funds are
  not read. Zerodha's lines of other segments than shares (`EQ`) are counted by segment.
- Saved as traded, not adjusted for splits, in `groww-trades.json` or `zerodha-trades.json` in the same folder.

### Any broker (CSV)

If your broker is not Groww or Zerodha, save your shares or trades in a CSV file with these fixed column
names and pass `--broker csv` (an `.xlsx` file with one non-empty sheet also works).

- **Holdings:** `quantity`, `average_price`, and `isin` or `symbol` (both may be present).
- **Trades:** `date`, `side`, `quantity`, `price`, and `isin` or `symbol` (both may be present), with
  `charges`, `exchange` and `id` as options.

Made-up holdings example (`holdings.csv`):

```csv
isin,symbol,quantity,average_price
INE021A01026,ASIANPAINT.NS,10,"2,410.50"
,TCS.BO,4,3500.75
```

Made-up trades example (`trades.csv`):

```csv
date,side,quantity,price,symbol,isin,charges,exchange,id
2026-03-16,buy,10,"1,234.50",ASIANPAINT,INE021A01026,12.75,NSE,ORD-1
2026-03-17,sell,3,1300.00,ASIANPAINT.BO,,0.00,BSE,ORD-2
2026-03-18,buy,2,200.20,TCS.NS,,,NSE,
```

- **Strict layout.** The first non-empty row must be the header (spaces are trimmed and letter case does not
  matter). Empty rows, a UTF-8 byte order mark and Windows line ends are accepted. Missing, doubled or unknown
  columns (including personal columns such as `name` or `client_code`), extra values on a row and unreadable
  rows are refused with the line number, without repeating personal values, and nothing is saved.
- **Dates and numbers.** Dates use `YYYY-MM-DD` only (for example `2026-03-16`); other or ambiguous forms such
  as `03/04/2026` are refused. Numbers use plain decimals or valid quoted grouping such as `"1,234.50"` or
  `"2,41,004.00"`; currency symbols, scientific notation and ambiguous forms such as `1,23` are refused.
- **Symbols and ISINs.** NSE and BSE symbols end in `.NS` or `.BO`, or start with `NSE:` or `BSE:` (for
  trades, `exchange` may give `NSE` or `BSE` instead, and must match if both are present). For holdings, a
  symbol without an exchange needs an `isin` so Yahoo can check it. If a row has only `isin` and no `symbol`,
  `holdings import` uses `symbols.json` or asks you to verify with `--match ISIN=SYMBOL`, and
  `holdings trades` uses symbols already saved in `symbols.json`. When a share has no ISIN, use the same
  symbol (including `.NS` or `.BO`) in both the holdings and trades files; otherwise trades on BSE and holdings
  on NSE stay two shares.
- **Charges.** Charges in the file are used as written (`0` means zero). Blank or omitted charges are marked
  not known. `holdings returns` estimates missing charges only if `charges = "groww"` or `charges = "zerodha"`
  is set in `config.toml`, and says so.
- **Equal rows without an `id`.** Rows without an `id` are told apart by counting equal rows within the file
  (using the ISIN if present, else the symbol with its exchange, and date, side, exchange, quantity and price,
  without charges). Two equal rows in one file count as two trades, and loading the same file again adds nothing
  twice, even if the rows are reordered, charges are filled in later, or the symbol for an ISIN changed (the
  newer row replaces the saved one). If two equal trades without an `id` arrive in separate files, give each an
  `id` so StockWise can tell them apart. The same explicit `id` appearing twice in one file is refused.
- **Where it is saved.** In `csv.json` and `csv-trades.json` in the same `holdings/` folder, counted by
  `holdings returns` alone or next to Groww and Zerodha.

### What your shares earned

`holdings returns` shows what your imported trades earned after charges, next to the same money in a Nifty 50
index fund on the same days, and the dividends you received. It says when it is too early to tell. How it
counts is in [What your shares earned](returns.md).

| Option | Meaning |
|---|---|
| `--from <DATE>` | First day to count (`YYYY-MM-DD`). Shares held then start at the previous close |
| `--to <DATE>` | Last day to count. Default: the last day with a closing price |
| `--daily` | The value on each day too. Needs `--json` or `--csv` |

With `--daily`, `--json` also has `days`, and `index_profit` for each share: what the same money earned in the index fund. `--csv`
prints one row for each day. A day has `day`, `value`, `index_value`, `growth_pct` and `index_growth_pct`. Growth is what one
rupee that was in from the first day became, in percent, so money that you put in or take out does not change it. A day on which
a price is missing is left out.

### Passive income & yield

```bash
stockwise holdings income
stockwise holdings income --overrides distributions.toml
stockwise holdings income --as-of 2026-12-31 --days-ahead 90
```

`holdings income` reports trailing 12-month (TTM) dividends and distributions, yield-on-cost (from imported holdings
and typed `[[lots]]` cost basis), current yield, monthly payout breakdown, and upcoming ex-dividend dates, separated
by currency. All cash amounts and payouts use exact `Decimal` math; only yield ratios use `f64`.

| Option | Meaning |
|---|---|
| `--overrides <FILE>` | CSV or TOML file with distribution overrides (e.g. Indian REIT/InvIT payouts split into `dividend`, `interest`, and `capital_return`). Auto-loads `distributions.toml` or `distributions.csv` from the holdings folder when present |
| `--as-of <DATE>` | Reference date (`YYYY-MM-DD`) for the trailing 12-month window. Default: today (UTC) |
| `--days-ahead <DAYS>` | Days ahead to include in the upcoming ex-dividend calendar. Default: `90` |

When OpenAlgo is configured in `stockwise.toml`, `holdings income` falls back to OpenAlgo automatically if Yahoo
Finance quotes for `.NS` / `.BO` REITs or InvITs are stale (older than 3 days) or fail.

### What it takes to reach your weights

```bash
stockwise holdings rebalance --max-weight 20%
stockwise holdings rebalance --target weights.toml
stockwise holdings rebalance --target weights.toml --cash 50000
```

`holdings rebalance` calculates how many whole shares you would sell and buy to bring your imported shares to
weights that you choose, what your broker would charge, and the weights after that. **It is a preview only.** It
places, prepares and saves no order and changes no file. It says nothing about whether your weights are good ones.

| Option | Meaning |
|---|---|
| `--max-weight <PERCENT>` | No share above this part of everything. Only what is above it is sold, and the money stays in cash |
| `--target <FILE>` | The weights in this file, see below. Give this or `--max-weight` |
| `--cash <AMOUNT>` | New money in rupees: reach the target by buying alone. Needs `--target` |
| `--drift <POINTS>` | Leave a share alone that is at most this many points from its target, such as `5%`. Also leaves out trades whose charges are more than 1% of their value |

The file has the `[weights]` table of a [basket strategy](backtesting.md#baskets), alone or with the rest of the
strategy. A basket that chooses its shares with `hold_if`, `top` or `rank_by` is refused. Made-up example:

```toml
[weights]
"ASIANPAINT.NS" = "40%"
"TCS.BO" = "30%"
```

- **Shares that the file does not name stay as they are** and count in the whole. So weights below 100% leave room for
  them. Money stays in cash only when no purchase needs it.
- **The whole is every imported share with a price, and the new money.** Typed `[[lots]]` are not counted. A share without a
  price is in no number, and neither is one that the import left out. Then the others seem larger than they are, so a warning
  above the table says so. It also names a price from before the last session, and trades that are newer than your holdings
  file.
- **No trade without a certain number of shares.** When it is not known whether a share was split since your file, or you have
  some that the import left out, none of it is sold or bought, and its line says why. While a left out share has no known symbol, nothing is traded
  that could be that one: a share you do not have yet, or one at another broker whose file has no ISIN. `holdings import` with `--match` names it.
- **Charges are those of `order --dry-run`** at the last price, with the same slippage: Groww's and Zerodha's own for
  their files, and those of [`charges`](methodology.md#your-brokers-charges) in your settings for a CSV file. Each sale of a
  share includes the flat depository charge, which a broker takes once a day for each share.
- **The same share at two brokers** is one share with one weight. What is sold comes from the broker with more of it
  first. A new share is bought at the broker with the most money in shares. A share on NSE and the same one on BSE stay two.
- **Purchases spend what the sales bring**, or the new money. When it is not enough for all, each purchase shrinks by
  the same factor, and the rest buys single shares where the most is missing.
- **What whole shares cannot reach is named**, and what is left over stays in cash. A sale that costs more than it
  brings is left out.
- **How long they were held.** For each sale it says how many of the shares you bought more than a year ago, and how many
  later, the oldest first. This comes from your [dated trades](#dated-trades) at that broker, with splits. What you bought and sold
  on the same day does not count. When these are missing
  or make another number of shares, it says that. It calculates no tax.
- **Rupees only.** A symbol in another currency in `--target` is refused. An imported share whose price is not in
  rupees is left out of every number with a warning and a note on its line.
- **What leaves your computer:** the symbols, as for every price, and no quantity or amount. AI apps have no tool for
  this.

## vault

Local market data. See [Data and vault](data.md).

| Command | Options |
|---|---|
| `stockwise vault pull <SYMBOL>` | `--resolution 1d` (default) or `1m` ([other sizes](backtesting.md#bar-sizes) are built from these), `--from`, `--to` (`YYYY-MM-DD`) |
| `stockwise vault pull --file <LIST>` | The [symbols in a file](#symbols-from-a-file), with `--resolution`, `--from`, `--to`. A symbol that fails does not stop the others |
| `stockwise vault record [SYMBOLS]...` | `--duration-secs <N>` (default 10) |
| `stockwise vault import <SYMBOL> <FILE>` | Load [your own prices](data.md#your-own-prices) from a CSV file. `--split-adjusted yes` or `no` (required), `--resolution`, `--currency <CODE>`, `--replace` |
| `stockwise vault ls` | `--own`: the prices from your own files |
| `stockwise vault verify` | `--symbol <SYMBOL>`, `--own` |
| `stockwise vault check [SYMBOL]` | [Missing days and odd jumps](data.md#missing-days-and-odd-jumps) in the saved daily prices. `--file <LIST>`, `--own` |
| `stockwise vault export <SYMBOL>` | `--format csv` (default) or `json`, `--out <FILE>` |

## backtest

```bash
stockwise backtest rsi-reversion --symbols AAPL,NVDA --walkforward --monte-carlo 500 --cpcv
```

`<STRATEGY>` is `sma-cross`, `rsi-reversion`, `breakout` or a path to a strategy file. Give several to
[compare them](backtesting.md#compare-several-strategies) on the same prices and costs.

| Option | Meaning |
|---|---|
| `--symbols` | Symbols to test. Else `-w`, then the config groups, then `AAPL,NVDA` |
| `--file <LIST>` | The [symbols in a file](#symbols-from-a-file), instead of `--symbols` |
| `--from`, `--to` | First and last day (`YYYY-MM-DD`) |
| `--resolution` | [Bar size](backtesting.md#bar-sizes): `1m`, `5m`, `15m`, `30m`, `1h`, `1d` (default) or `1w` |
| `--size` | `25%` of the account, or a quantity |
| `--cash <AMOUNT>` | Starting cash in the currency of the symbols. Else [your settings](paper.md#choose-the-starting-cash), then 100000 |
| `--fill` | `next-open` (default) or `close` |
| `--slippage` | `square-root` (default): [large orders](backtesting.md#large-orders) cost more. `fixed`: one cost for every size, and every order fills whole |
| `--max-volume` | The largest share of a bar's volume that orders fill, `10%` by default |
| `--price-limits` | `on` (default): no fill for a buy at the upper [price limit of an Indian share](methodology.md#indian-shares-at-their-price-limit) or a sale at the lower one. `off`: they fill |
| `--report <FILE>`, `--force` | Save one HTML page; replace a file StockWise did not write |
| `--own-prices` | Prices you loaded with `vault import`, without dividends. Downloaded ones are not used |
| `--dividends` | `on` (default) or `off`. See [current limits](backtesting.md#current-limits) |
| `--walkforward`, `--monte-carlo <N>`, `--cpcv` | [Checks for luck](backtesting.md#checking-for-luck) |
| `--grid <SPEC>` | Sweep parameter combinations in parallel (for example `fast=10,20,30;slow=50,100,200`) with automatic CPCV/PBO, DSR and `tested` logging. A `[grid]` table in a strategy TOML works the same way |
| `--max-pbo <THRESHOLD>` | Flag combos and reject a grid whose PBO exceeds `<THRESHOLD>` (between `0.0` and `1.0`) |

## tested

```bash
stockwise tested --symbols AAPL
```

Lists the backtests you have made, newest first: the settings, period, costs, return, holding, Sharpe ratio and
number of trades of each, and the command to run it again. It has no prices and no single trades.

| Option | Meaning |
|---|---|
| `--symbols` | Only tests on these symbols |
| `--strategy <NAME>` | Only tests of the strategy with this name, whatever its settings were |
| `--all` | Every test. Without it the text shows the newest 20. `--json` and `--csv` always have all |

Each finished `backtest` adds a line, and so does each one an AI app makes with `run_backtest`. A comparison adds one for each
strategy. A new backtest [counts them](backtesting.md#what-you-tested-before).

- **The file is `tested.jsonl`** beside `paper.db`; `stockwise folder` shows where. On Linux and macOS only you can
  read it. Delete it to forget the tests.
- **To save none**, put `test_log = false` at the top of your settings file. Then nothing is counted either. An AI app has
  to be started again to see the change.
- **A rule from a chat has no command**, because it has no file. Its settings are in the list.
- **The command names a strategy file, not its contents.** If you changed the file since, the list still shows
  the settings of the test, and the command tests the new ones.

## signal

```bash
stockwise signal check sma-cross --symbols INFY.NS
stockwise signal check ./my-sma.toml --group india
stockwise signal list
stockwise signal score
```

`signal check` shows what the rule you choose says about each share after its last finished day, and how good that rule has been
on it. One share prints a card, more print a table. It places no order. The answers are saved, but not
those from Massive prices, with `--from` or with `--no-log`. `signal list` shows [the saved signals](#saved-signals). `signal score` shows
[how they turned out](#how-saved-signals-turned-out).

`<STRATEGY>` is `sma-cross`, `rsi-reversion`, `breakout` or a path to a strategy file. There is no default.
Name the shares in one of three ways, at most 100 in one check:

| Option | Meaning |
|---|---|
| `--symbols` | Shares, comma separated |
| `--group <NAME>` | A `[[groups]]` entry of `stockwise.toml` |
| `--file <LIST>` | The [symbols in a file](#symbols-from-a-file) |
| `--from` | First day to test (`YYYY-MM-DD`). Default: 5 years ago. Such a check is not saved |
| `--no-log` | Do not save the answers |
| `--tell-changes` | [Send one message](#a-message-when-a-signal-changes) about what changed |

| Answer | Meaning |
|---|---|
| ENTER | Your rule gave a buy signal, and the order has not filled yet. It would buy at the next open |
| HOLD | Your rule bought earlier and has not sold. **This is not a signal to buy now** |
| EXIT | Your rule gave a sell signal, and the order has not filled yet. It would sell at the next open |
| OUT | Your rule holds nothing and waits |
| NO ANSWER | StockWise cannot tell. The reason follows, such as `no price for 23 Dec 2026` |

- **The list is never sorted by the best record.** In a long list some shares look good by luck. The order is
  ENTER, EXIT, HOLD, OUT, NO ANSWER, then the order in which you gave the shares.
- **The first line of a list** counts the shares on which your rule beat holding. A share with less than the whole
  period shows its first day and is not counted. "Middle result" is the median, without shares on which your rule never
  traded. The line below names your rule, the tested period and the last day of prices.
- **Cut orders.** An order gets at most 10% of what is traded on a day, so in a share with little trading your rule can
  get less than it wanted. The answer then says how many orders were cut and how much of what your rule wanted to buy
  did not fill, and the card shows the average part of the account that was in the share. Holding is shown without this
  limit, so your rule can look better than it was. When more than 10% of what it wanted to buy did not fill, the share
  "trades too little" and is not counted.
- **A day counts as finished 20 minutes after the close**, because free prices can be late and the closing auction can
  still move them. Until then the answer is that of the day before. Coins do not wait: their day ends at midnight UTC.
  A day in India counts from [16:00 there](paper.md#the-closing-price-in-india).
- **Old prices give no answer.** A share that lacks the last trading day of its market gets NO ANSWER, and so does
  every share whose prices could not be updated or whose market has no price from the last 5 days.
- **Markets without an index here**, which are all but the US and India, need a price from the last weekday before today,
  because nothing tells a holiday from a missing price. So after a holiday there is no answer until the next session is
  finished. Coins need yesterday's price.
  An Indian share that did not trade on that day has no price for it, and so no answer.
- **Futures get NO ANSWER, and so do indices that StockWise does not know**, because their currency is not known.
- Baskets (`rebalance`) are refused: they compare shares with each other.
- **Rules that look at [another symbol](backtesting.md#rules-that-look-at-another-symbol),** such as
  `close of ^NSEI > sma(200) of ^NSEI`, get the answer of a backtest on the same prices, with one difference. When
  the other symbol has no price for a day on which its market traded, there is NO ANSWER, because that can be a gap
  in the free prices. A backtest goes on with the price before it. When its market was closed, the
  price before it counts here too, and the answer says so. Only [known holidays](#configuration) count as closed, so
  after one that StockWise does not know there is no answer until the next session there is over.
  - When your rule does not buy because of the other symbol, the answer names the condition, and says whether your rule
    would buy without it.
  - When the other symbol's last close is not official yet, `official_close` is `false` and a warning says so.
  - When its prices came from the [second source](data.md#a-second-source-for-daily-us-prices), the signal is not saved.
  - Symbols used only in `rank_by` with `max_positions` are not loaded, because each share is looked at alone.
- When the market has opened since the signal, ENTER and EXIT say so: the price your rule would get is gone. On a
  known holiday (NSE and BSE 2026–2027, NYSE 2027, and days added under `[[holidays]]` in `stockwise.toml`), `signal check`
  names the holiday and does not say the market has opened; on listed weekend or holiday sessions such as Budget Sunday
  and Muhurat Trading it treats the day as open. Plain US symbols such as `AAPL` use the NYSE holiday list because NYSE
  and Nasdaq close on the same days as a rule, and a regular price of today (finished or not, from Yahoo or Massive)
  always wins over the list. For unverified exchanges and years (including NYSE 2026 and explicit `NASDAQ:` symbols),
  and after the last year in the list (where a notice is printed once per market), today's behaviour stays.
- An order can wait for days when too little is traded. ENTER and EXIT then keep the day on which your rule gave the
  signal, and say that the order is still waiting.
- The first check of a share downloads its history. After that a check is much faster.

`--json` has `strategy`, `settings`, `period_from`, `shares`, `beat_holding`, `counted` and `median_points`. The
answer of a share is in `signal`: `enter`, `hold`, `exit`, `out` or `no_answer`. `since` is the day of the signal, buy
or sale, and `day` the last finished day. `opened_since` says whether the market has opened since `day`, and is `null`
where StockWise does not know the hours of the exchange, as in Tel Aviv. `counted_share` says whether the share is in
`counted`: it is `false` for a short history, for too little trading and for `no_answer`. `warnings` lists what to know
about the test, such as cut orders or why your rule never traded. `saved` is `new`, `earlier` when the log already
had an answer for that day, or `null`, and then `not_saved` says why unless there was no answer. `saved_signal` is the
answer that the log has. `waits_days` says how many more days a rule with `wait_after_exit` waits after a sale. `no_buy_because` lists the
conditions on another symbol that keep the rule from buying, and `would_buy_otherwise` says whether nothing else does;
both are `null` when there is none. `blocked_reason` records the explicit refusal reason when `avoid_earnings_days`
suppressed an entry (such as `blocked: earnings in 2 trading days (2026-01-29)`), and `earnings_badge` holds the
upcoming earnings countdown (such as `E: 3d`) when an earnings date is within the display horizon. `extension_atr` is
[how far the price has run](#how-far-a-price-has-run). `--csv` prints one row for each share, with the same
names as columns. The exit code is 1 when no share has an answer.

[How an answer is made](methodology.md#what-your-rule-says-today) explains the record beside it.

### How far a price has run

An ENTER also says `extension: 2.3 ATR above 50-day`. That is the distance of the last close from the average of 50 days, counted in
`atr(14)`, the average range of a day. A high number means that the price has already risen a lot without a rest, whatever your
rule says about it. It is a measure, and no forecast: some shares go on rising from there. `screen check` shows it beside each symbol that is chosen,
and the page of a share in the [dashboard](#dashboard) beside a saved ENTER. It is missing with fewer than 50 days of prices.

### Saved signals

```bash
stockwise signal list
stockwise signal list --symbols INFY.NS --all
stockwise signal list --strategy ./my-sma.toml --csv
```

`signal check` saves every answer in your signal log, also HOLD and OUT, when it is made. `signal list` shows them,
newest first. It downloads nothing.

| Option | Meaning |
|---|---|
| `--symbols` | Only these shares, comma separated |
| `--strategy` | Only this rule with the settings it has now: a built-in name or a strategy file |
| `--all` | Also the checks that said HOLD or OUT. Without it you see ENTER and EXIT, and how many were left out |

- **One signal for each rule, share and trading day.** The first answer stays. A second check of the same day changes
  nothing. When it gives another answer, for example because a price was corrected, it says so and the log keeps the
  first one.
- **A saved signal never changes.** StockWise has no command that changes or deletes one. The file is on your computer,
  so you can delete it yourself, and then your record is gone.
- **Changing your rule changes nothing in the past.** Each signal is saved with the settings it was made with. A changed
  number, condition or stop makes another rule with signals of its own. Rules that share a name are numbered, such
  as `my-sma #2`. The name and the size of a rule do not matter.
- **What is saved:** the time, the trading day, the share, the answer and the day it dates from, the close, its currency,
  its source and whether it was official, the rule's name and settings with their fingerprint, and the version of
  StockWise.
- **What is not saved:** NO ANSWER, because it is no signal, and a check with `--from`, because another period can change the answer. Also not a signal from prices of the [second source](data.md#a-second-source-for-daily-us-prices). Days on which you made no check are not filled in later.
- When the log cannot be written, the answers are still shown, with a warning on stderr. That day is then missing in your
  record, unless you check again before the next trading day ends. In JSON, `saved` is `null` and `not_saved` says why.

To have a record of every trading day, let your computer make the check. With cron, on weekdays after the close in
India on a computer that is set to Indian time:

```text
30 16 * * 1-5  stockwise signal check /home/you/my-sma.toml --symbols INFY.NS,TCS.NS
```

cron sends what the command prints to your mailbox on that computer, if it has one. Look there for `not saved`.

The log is the file `signals.db` beside `paper.db`; `stockwise folder` shows where. On Linux and macOS only you can read
it. On Windows it has the permissions of its folder.

`--json` has `signals` and `not_shown`, the number of HOLD and OUT that were left out. Each signal has `day`, `symbol`,
`signal`, `since`, `close`, `currency`, `official_close`, `source`, `made_at` (UTC), `strategy`, `settings`,
`settings_hash` and `version`. An ENTER or EXIT whose `since` is before `day` was still waiting, because too little was traded.
`--csv` has the same names as columns.

### A message when a signal changes

```bash
stockwise signal check ./my-sma.toml --group india --tell-changes
```

With `--tell-changes`, one message goes to the [targets](#targets) in `notify` when your rule changed to ENTER or EXIT since
the signal saved before. Without the option `signal check` sends nothing.

```text
Signals of your rule my-sma. ENTER on 5 Mar 2026: INFY.NS, TCS.NS. EXIT on 5 Mar 2026: LT.NS. NO ANSWER for
SBIN.NS: no price for 5 Mar 2026. This is the output of a rule you chose, not advice.
```

- **One message for all shares of a check.** When nothing changed, nothing is sent.
- **The same day is not told twice**, however often you check. A signal that waits, because too little was traded, is
  told once. On the first check of a share, an ENTER or EXIT is told too.
- **NO ANSWER is told as that**, with the reason. While it lasts it is told once, and again only after there was an answer.
- **A day without a check.** When your rule bought or sold in the meantime, the message says so under "Between two checks",
  with the day. The price of that day is gone.
- **When a target does not take the message**, the command says so and ends with exit code 1. The next start with
  `--tell-changes` sends it again, with its day, and only to that target. If the target took the message but its reply got
  lost, it comes twice; a `webhook` sees that from the same `id`.
- **When the check itself fails**, such as for a rule file that cannot be read, or when nothing can be saved, a message
  about that goes out at each start.
- When a corrected price gives another answer later on the same day, the log keeps the first one and nothing more is sent.
- `pagerduty` gets failed checks but no signals, because it wakes people. `desktop` can cut off a long message.
- The message goes to a service of somebody else, such as Slack, and names your rule and the shares. It has no quantity and
  no price. `webhook` gets the settings of the rule too, as `settings`, and the lists `changes` and `no_answer`.

[Let the computer start it](paper.md#signal-check-once-a-day) once a day.

### How saved signals turned out

```bash
stockwise signal score
stockwise signal score --strategy ./my-sma.toml --json
```

For each rule, the average change of the shares over the 20 trading days after its signals, next to ordinary days of
the same shares:

```text
my-sma fast=10 slow=30, checked on 240 days for 40 shares      (made-up numbers)

  20 trading days later  COUNT  AVERAGE  AGAINST THE INDEX
  After ENTER              160     1.3%  +0.1 points, ahead 78 of 160 times
  Ordinary days           8640     1.1%  -0.1 points
  After EXIT               158     0.9%  -0.3 points

  Still waiting: 6 ENTER and 4 EXIT. They count when their 20 trading days are over; the oldest
                 is at day 17.
  Against the index, ENTER did 0.2 points better than ordinary days of the same shares. Buying
  and selling costs 0.4 points, so it was not worth trading.
```

- **Signals younger than 20 trading days are waiting.** They are counted, and are in no average.
- **"Too few to judge"** stands there until 30 ENTER signals are finished that began on at least 10 different days.
- **Shares without a price**, such as one that left the market, are named and counted, and are in no average. The score
  then looks better than it was, because such shares often lost a lot.
- **No index, no verdict.** Shares outside the US and India and coins have no index here. In a rising market every rule would look good.
- When prices cannot be updated, the score uses the saved ones, with a warning on stderr.
- `--strategy` shows only the rule with the settings it has now. Each changed version of a rule has a block of its own.

[What the score compares](methodology.md#how-saved-signals-are-scored) explains the numbers.

`--json` has `trading_days` (20), `rules` and `not_updated`, the symbols whose prices could not be updated. A rule has
`strategy`, `settings`, `settings_hash`, `days`, `shares`, `enter`, `exit`, `ordinary`, `waiting`, `no_price`,
`verdict` (`too_few`, `no_index`, `not_worth_trading` or `better`), `points`, `cost_points`, `compared` (the ENTER
signals that the verdict is about) and `signals`. Each of `enter`, `exit` and `ordinary` is `null` or has `count`, `average_pct`,
`against_index`, `with_index` and `ahead`. A signal has `day`, `symbol`, `signal`, `made_at`, `status` (`done`,
`waiting` or `no_price`), `trading_days`, `from`, `to`, `return_pct` and `against_index`. `--csv` prints one row for
each ENTER and EXIT with these names, after `strategy`, `settings` and `settings_hash`.

## screen

```bash
stockwise screen check examples/strategies/screen_momentum.toml --file my-list.txt
stockwise screen check examples/strategies/screen_etf_trend.toml --symbols SPY,QQQ,GLD,TLT,EFA,VNQ
```

`screen check` shows which symbols of your list a [basket file](backtesting.md#baskets) would choose after the last finished
day, and why. It works for shares, ETFs, indices and coins. The same file can be given to `backtest` and `run`, so what you screen is
what you test.

```text
growth on my-list.txt, INR, after 31 Dec 2026      (made-up numbers)
10 of 240 symbols chosen, 31 passed, 6 without an answer. Since 1 Dec 2026: 3 new, 2 gone.

  PLACE  SYMBOL  RESULT  RANK  DAYS TO SELL  WHY
      1  AAA.NS  NEW     0.62           0.4  passed both conditions
     14  BBB.NS  STAYS   0.31           2.5  chosen before, and not below place 20
      -  CCC.NS  GONE       -           1.1  `close > sma(200)` does not hold (close 88.1, sma(200) 91.4)

  Not shown: 203 out, 20 without room, 6 without an answer. `--all` shows them with the reason.
```

| Option | Meaning |
|---|---|
| `--file <LIST>`, `--group <NAME>`, `--symbols` | What to choose from: [a text file](#symbols-from-a-file), a group of your settings, or symbols. The first two can be given several times. Each list is ranked and saved on its own. At most 500 symbols together |
| `--holdings` | Instead of a list: which of your imported holdings meet the conditions. `top` and `rank_by` are not used, unless the file has no condition: then your holdings are ranked by it |
| `--amount <MONEY>` | The value of a position for "days to sell". Default: the starting cash of the paper account, divided by `top`. Without `top`, and with `--holdings`, it is divided by the number of chosen symbols, at least 1 |
| `--all` | Every symbol with its reason. Without it a list of more than 25 shows the chosen ones and those that are gone. `--json` and `--csv` always have all |
| `--out <LIST>` | Write the chosen symbols to a file for `--file`. Only for one list in one currency. It replaces only a file that it wrote itself |
| `--no-log` | Do not save the screen. What was chosen before still counts for `keep` |

- **You bring the list.** StockWise ships no lists of an index, because they need a licence and go out of date. Today's members are also those
  that [did well](backtesting.md#the-trap-of-todays-list).
- **Several currencies.** A list with rupees and dollars gives two tables, each with its own places. A condition that compares money with a
  plain number, such as `close > 100`, is refused for it, because it would mean something else in each. `min_turnover` has an amount
  for each currency.
- **`keep`** needs to know what was chosen before. That is the last saved screen of the same rule and list, with the same symbols, from an earlier
  day. So a screen each day can differ from a basket that decides once a month. After you add or remove a symbol it begins anew.
- **Days to sell** is the value of the position divided by 10% of the average turnover of 20 days, the part of the volume that
  [a backtest allows](methodology.md#large-orders). A share that takes many days is hard to leave when it falls.
- **No answer** when prices are old, missing, or too few for an average. It is never counted as passed or as failed. Old is a price from before the last
  day on which the exchange traded, from 30 minutes after its close on. A screen without any price or any answer is not saved.
- **Does not apply** when a symbol cannot have what the rule asks for, such as the [dividends](backtesting.md#rules-on-dividends) of an index. That is
  not counted as failed either.
- **Another symbol in the rule**, such as `^GSPC`, has to have the price of the last day on which its own exchange traded. Otherwise nothing is screened. Where the
  holidays of its exchange are not known here, you get a warning instead, and its last price is used.
- **A locked share.** When an Indian share ended the day [at its price limit](methodology.md#indian-shares-at-their-price-limit), the reason says so.
- **Your holdings stay private.** `--holdings` is never saved, and `--out` is refused with it.

Ready files to copy and change are in `examples/strategies/`. They are examples of rules and not advice, and nobody says that they earn money:

| File | Chooses |
|---|---|
| `screen_momentum.toml` | What rose most in six months and is above its 200-day average |
| `screen_near_high.toml` | What is closest to its highest price of a year |
| `screen_large_fall.toml` | What fell furthest from it |
| `screen_low_swings.toml` | What moves least from day to day |
| `screen_unusual_volume.toml` | What has far more volume today than usual |
| `screen_etf_trend.toml` | The four strongest funds, for a short list |
| `screen_score.toml` | A [score](backtesting.md#a-score-of-several-values) of a rising price and small swings |
| `screen_dividends.toml` | What paid most in the last year for its price |
| `screen_growth.toml` | US companies whose revenue and earnings grow |
| `screen_quality.toml` | US companies that earn much on their equity with little debt |
| `screen_value.toml` | US companies that are cheap for what they earn |

### Saved screens

```bash
stockwise screen list
stockwise screen list --symbols INFY.NS
stockwise screen list --strategy ./growth.toml --json
```

`screen check` saves each screen with its whole list, also the symbols that were left out. Nobody can choose that list afterwards, so after some
months it is the honest one: a share that fails later is still in it. With `--symbols` you see what became of these symbols.

- **One screen for each rule, list and day.** The first one stays. A list with other symbols in it is saved beside it.
- **A saved screen never changes.** StockWise has no command that changes or deletes one. The file is `screens.db` beside `paper.db`, and on Linux and
  macOS only you can read it.
- **A changed rule is another rule** with screens of its own. Its name does not matter.

With `--json`, `screens` has one object for each screen. This is version 1 of the format, which `format` names. Later versions of StockWise may
add keys and values.

| Key | Meaning |
|---|---|
| `format` | `1` |
| `day` | The newest finished day of its symbols, such as `2026-12-31` |
| `made_at_ns` | When it was made, in nanoseconds since 1970 (UTC) |
| `list`, `list_kind` | The name of the list, and `file`, `group` or `symbols`. `screen check --holdings` prints `holdings` |
| `currency` | The currency of all its symbols |
| `strategy`, `settings`, `settings_hash` | The name of the rule, its settings, and their fingerprint, which tells rules apart |
| `version` | The version of StockWise that made it |
| `amount` | The value of a position for `days_to_sell`, as text |
| `top`, `keep` | From the file, or `null` |
| `rows` | One object for each symbol, those with a place first |

| Key of a row | Meaning |
|---|---|
| `symbol`, `kind` | The symbol with its venue, and `listed` (a share or a fund), `index` or `coin` |
| `status` | `chosen`, `stays` (chosen before and not below `keep`), `no_room` (passed, others are better), `out`, `no_answer` or `does_not_apply` (it cannot have what the rule asks for, such as the dividends of an index) |
| `change` | `new` or `gone` against the last saved screen of the same symbols from an earlier day, or `null` |
| `place`, `rank` | Its place among those that passed, and the value of `rank_by`. `null` without one |
| `why` | The reason in words. The text can change between versions |
| `day`, `close`, `source` | The last finished day, its close as text, and where the price is from |
| `official_close` | `false` when that close, or the last one of a symbol that the rule looks at, was not official yet, so that it could still change. `null` when it is not known |
| `days_to_sell` | See above. `null` when the turnover is not known |
| `extension_atr` | [How far the price has run](#how-far-a-price-has-run), below zero when it is under its 50-day average. Left out when it is not known, and in the screens of `run --once` |
| `parts` | With a [score](backtesting.md#a-score-of-several-values): each part's `name` and the `place` of the symbol in it, from 0 to 100. Left out without one |
| `figures` | The [company figures](backtesting.md#rules-on-company-figures) that the rule looks at, each with `name`, `value`, `source`, `period_end` and `published`. Left out when there are none |

`screen check --json` adds `since` (the day it was compared with), `saved` (`new`, `same` or `differs`) and `not_saved`, the reason. `--csv` has a line for
each symbol.

### Did a high rank do better?

```bash
stockwise screen score examples/strategies/screen_momentum.toml --file my-list.txt
```

Shows whether the symbols with a high rank did better than the rest of the same list. It works for a score and for any other `rank_by`.

```text
growth on my-list.txt, USD: did a high rank do better than the rest of the list?      (made-up numbers)

The past, tested again, 3 Jan 2022 to 1 Dec 2026

  EACH MONTH      SYMBOLS    AVERAGE  AFTER CHARGES  AHEAD OF THE LIST
  Best                 20       1.3%           1.1%  31 of 59
  Group 2              20       1.1%           0.9%  28 of 59
  Last                 20       0.8%           0.6%  25 of 59
  The whole list      104       1.0%           1.0%  -

  No proof that a high rank did better than the rest of your list. The best group was 0.1 points a
  month ahead after charges, and that can be luck (score 41, needs 95, counting 12 settings).
  The list is from today. Shares that failed before are missing, and that can make a ranking look
  better than it was.

Your saved screens: none yet with this rule and list. `stockwise screen check` saves one, and from
then on this is the record that counts.
```

- **Groups.** In each period of `every`, the symbols that passed are cut into three groups of the same size by their rank, or into five when 50 pass. Each group is bought
  at the first open after the choice and sold at the first one after the next choice.
- **Two records, never mixed.** The past is tested again on the list that you have today. The saved screens were made before anybody knew what would follow, and nobody
  can choose their lists afterwards. Only they are out of sample in the full sense, and they need two years of monthly screens before they say anything.
- **The verdict** needs 24 finished periods and at least 15 symbols that passed in each. The best group has to be ahead of the whole list in equal parts after charges,
  and by more than the [luckiest of all settings tried](methodology.md#how-a-ranking-is-scored) would be.
- **It tells you** when half of the lead came from three symbols, when most of the best group was from one industry (if your figures name it), and which symbols lost their
  prices on the way.

`--from` is the first day of the past to test, five years ago by default. The list has to be in one currency. `--json` has `past` and `saved`, each with `verdict`
(`too_few`, `no_proof` or `ahead`), `periods`, `from`, `to`, `groups`, `list`, `points`, `tries`, `confidence`, `overfit`, `few`, `gone` and `industry`. `saved` is `null`
without a saved screen. `--csv` has one line for each group.

### Your own company figures

```bash
stockwise screen figures import my-figures.csv
stockwise screen figures list
```

Loads [company figures from a file](backtesting.md#company-figures-from-a-file) for rules such as `roe > 0.15`. `--replace` forgets what was loaded before.
`--json` of `import` has `lines`, `symbols`, `dated` (whether the file has the days of publication), `unused_columns`, `notes` (what looks like a mistake, such as percents without their sign) and `path`.

## run

```bash
stockwise run sma-cross --symbols AAPL --resolution 1d
```

Runs a strategy on finished bars against the paper account until `Ctrl+C`. See
[Paper trading](paper.md#run). `--size` is the size of each buy, as for [`backtest`](#backtest).
`--file <LIST>` takes the [symbols in a file](#symbols-from-a-file) instead of
`--symbols`. `--once` decides on the finished day and ends, so that the computer can start
it [once a day](paper.md#once-a-day), and `--wait 0s` or `--wait 10m` changes how long it waits for a
[closing price that is missing](paper.md#when-a-closing-price-is-missing). `--status` trades nothing and shows whether each paper strategy is
[still running](paper.md#is-it-still-running). `--paper` is the default. `--live` is
refused: StockWise does not trade with real money. `--headless` has no
effect and is [deprecated](stability.md#how-changes-are-announced).

`--resolution` takes the same [bar sizes](backtesting.md#bar-sizes) as `backtest`. `--once` needs `1d`.

`--propose` (including `run --once --propose`) runs the same signal, sizing, cost, and risk-gate pipeline,
then stages proposed orders in the local approval queue (`approval_queue.db` beside `paper.db`) instead of
submitting them automatically. Review and act on them with `stockwise order queue list`, `approve`, or
`reject`, or in the `Queue` tab (`5`) of `stockwise tui`.

## pause and resume

```bash
stockwise pause sma-cross
stockwise resume sma-cross
```

`pause` stops a paper strategy from buying, for a `run` that is on and for `run --once`. It cancels the waiting
purchases of that strategy and lists them first. Sales, stops and other exits go on. `resume` lets it buy
again. See [Pause a strategy](paper.md#pause-a-strategy).

`<STRATEGY>` is what you gave to `run`, or the name in the file. A strategy that `run` has never traded is an error.
Neither has `--csv`. `pause --json` has `strategy`, `paused`, `since` and `cancelled_orders`; `resume --json` has `strategy`,
`paused` and `was_paused`.

## compare

```bash
stockwise compare sma-cross --symbols AAPL,MSFT
```

Shows how far `run` has drifted from its backtest: both results next to each other, and the trades that
only one of them made. See [Paper trading](paper.md#compare-run-with-its-backtest). To compare several
strategies with each other, give them all to [`backtest`](backtesting.md#compare-several-strategies).

`<STRATEGY>` is what you gave to `run`, or the name in the strategy file. Without options, the settings that
`run` used last count.

| Option | Meaning |
|---|---|
| `--symbols` | The symbols `run` traded. Else `-w` |
| `--resolution`, `--size` | As given to `run` |
| `--from` | Leave out starts of `run` before this day (`YYYY-MM-DD`) |

`--json` prints everything. `--csv` has one row per trade that only one of them made.

When the strategy ran in [several paper accounts](paper.md#an-account-for-each-strategy), name one with `--account`. Their results are
never joined.

## order

Paper orders on your computer, `order check` for an order from Kite CLI, and `order confirm` for your
Alpaca practice account. No command trades with real money. See [Paper trading and risk limits](paper.md).

| Command | Options |
|---|---|
| `stockwise order buy <SYMBOL> <QTY>` | `--limit <PRICE>`, [`--stop <PRICE>`](paper.md#stop-orders), [`--note <TEXT>`](paper.md#notes-on-orders), `--dry-run`, `--intraday` (NSE/BSE) |
| `stockwise order sell <SYMBOL> <QTY>` | same as buy |
| `stockwise order cancel <ORDER_ID>` | |
| `stockwise order status` | `--order-id <ID>`. Lists recent fills and waiting orders |
| `stockwise order positions` | Cash and open positions |
| `stockwise order note <ORDER_ID> <TEXT>` | Writes a [note](paper.md#notes-on-orders) on an order, or changes it. `""` takes it away |
| `stockwise order trades` | `--strategy <NAME>`, `--symbols <LIST>`, `--from <DAY>`, `--to <DAY>`. Every paper trade and what it earned. See [Paper trades](paper.md#what-each-trade-earned) |
| `stockwise order currency <SYMBOL> <CODE>` | Accepts that a share is quoted in another currency now, and sets its saved prices aside. See [Currencies](paper.md#currencies) |
| `stockwise order rename <OLD> <NEW>` | Moves a share to its new symbol, after you agree. `--yes` does not ask. See [New symbols](paper.md#new-symbols) |
| `stockwise order account new <NAME>` | Makes a paper account of its own, for `--account`. See [An account for each strategy](paper.md#an-account-for-each-strategy) |
| `stockwise order queue list` | `--status pending\|approving\|approved\|rejected\|expired`. Lists staged proposals from `run --propose` with charges and risk-gate verdicts (supports `--json`, `--csv`) |
| `stockwise order queue approve <ID>` | Approves a pending, risk-allowed proposal and submits it to the paper account |
| `stockwise order queue reject <ID>` | `--reason <TEXT>`. Dismisses a pending proposal |
| `stockwise order check` | Reads an order preview from Zerodha's Kite CLI. See below |
| `stockwise order confirm [ID]` | Shows an order that an AI app prepared and sends it to your [Alpaca practice account](brokers.md#your-alpaca-practice-account) after you type a code. Without an ID it lists the waiting ones |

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
| `stockwise venue ls` | List venues, whether credentials are stored, whether a saved login has expired (`login` and `login_expires_at` in JSON and CSV), and which source gives the quotes (`quotes`) |
| `stockwise venue status [VENUE]` | The same, for one venue |
| `stockwise venue login <VENUE>` | Read credential JSON from stdin and store it |
| `stockwise venue test <VENUE>` | Fetch a quote, or ask the broker for balances |

For `openalgo`, `login` and `test` need the server's address in the settings file, and `test` reads
more than the balances. See [OpenAlgo](brokers.md#openalgo).

`massive` is not a broker but a [second source for daily US
prices](data.md#a-second-source-for-daily-us-prices). It needs your own account and key there.

## mcp

```bash
stockwise mcp
stockwise mcp --transport http --port 8787
stockwise mcp --read-only
```

The MCP server. `--transport` is `stdio` (default) or `http`. With `--read-only` it has no tool that changes the paper
account or prepares an order. That limits what an app can change, not [what it can see](ai.md#your-real-shares). See [MCP and AI hosts](ai.md).

## connect

```bash
stockwise connect --list
stockwise connect claude-code
stockwise connect claude-code --read-only
```

Registers the MCP server with an AI host. Without a host, or with `--list`, it changes nothing. `--read-only` registers it
[for reading only](ai.md#reading-only).

## Symbols

| Kind | Examples |
|---|---|
| US | `AAPL`, `NASDAQ:MSFT` |
| India | `RELIANCE.NS`, `NSE:RELIANCE`, `500325.BO` |
| Crypto | `BTC-USD`, `COINBASE:ETH-USD`, `BINANCE:BTCUSDT`, `ETHUSDT` |
| Other exchanges | `LON:VWRL`, `HKEX:700`, or a Yahoo ticker such as `VOD.L` |

`watch`, `backtest`, `run` and `vault` accept names such as `TCS`, `NIFTY`, `BANKNIFTY`, `SENSEX` and
`SPX`. `order` needs the exact ticker. Unknown `VENUE:` prefixes are refused.

### Names StockWise does not know

`watch`, `backtest`, `run`, `vault pull` and `order` search Yahoo and suggest up to three matches. The
search takes four seconds at most.

In a terminal, `watch`, `backtest` and `vault pull` show the matches as a numbered list:

```text
no instrument called `SUZLON` was found. Did you mean one of these?
  1  SUZLON.NS  SUZLON ENERGY LIMITED
  2  SUZLON.BO  SUZLON ENERGY LTD.
Type a number from 1 to 2, or press Enter for none:
```

They ask only about symbols you type, not about those in `stockwise.toml`. With `--json` or `--csv`, or
when input or output is not a terminal, nothing waits for an answer: the matches are in the error.
`order` and `run` place paper orders, so they never offer a list. They stop and name the symbols to type.

`backtest --own-prices` searches nothing and suggests only shares whose prices you loaded.

`vault verify`, `vault check` and `vault export` read what is saved and search nothing. They offer a list only for
built-in names with several listings, such as `HDFC`. An export stops if nothing is saved for the share
you pick.

## folder

```bash
stockwise folder
```

Shows where the paper account, saved prices, [saved signals](#saved-signals), imported holdings, settings and cache are, and whether a setting chose the place.
The settings line has the file in use, or `none`. If you made [more paper accounts](paper.md#an-account-for-each-strategy), they are listed too.

### Copy your data

```bash
stockwise folder copy ~/stockwise-copy
```

Saves [a copy of your data](paper.md#a-copy-of-your-data) in a new folder, also while StockWise runs. `--recorded` adds recorded
prices and old minute bars. `--json` has `folder`, `copied`, `left_out` and `notes`.

### One folder for everything

By default these are in the usual folders of your computer. To put everything into one folder instead, name it
in the environment, or with `--data-dir` for one command:

```bash
export STOCKWISE_DATA_DIR="$HOME/stockwise-test"
stockwise folder
```

- **What goes there:** `paper.db`, `signals.db` (saved signals), `screens.db` (saved screens), `figures.json` (company figures of yours), `watchlists.json` (your watchlists), `desk.json` (the look of the desk), `alerts.db` (alerts that were told), `tested.jsonl` (your backtests), `vault/` (saved prices), `config.toml` (settings), `holdings/` (imported
  shares and trades), `reports/`, `run-history/`, `run-days/`, `paused.json`, `best-days.json`, `cache/`, and everything else that StockWise
  saves by itself, such as the last backtest and the lists of brokers.
- **Every command follows it**, also `run`, the desk and the AI server. `--data-dir` comes before the variable.
- **It needs a full path.** An empty value, a path such as `data` or `~/data` in quotes, or a folder that cannot
  be written is an error. StockWise never uses the usual folder instead.
- **A new folder is created**, readable only by you, and the first command says so. Look at that line: a typing
  mistake makes a new folder too. A folder that is there keeps its permissions.
- **Existing data stays where it is.** Nothing is copied or moved.
- **`./stockwise.toml` still comes first**, before the `config.toml` in the folder. Start your commands where
  there is none, or name a file with `--config`.
- **Broker keys are not in it.** They stay in the keyring of your system, which all folders share.
- **Other programs have an environment of their own.** For cron, launchd or systemd, write `--data-dir` into
  the command. For AI apps, see [AI apps](ai.md#connect).

`STOCKWISE_HOME`, from version 0.8.2, does nothing any more. Its folder had other files in it, so StockWise does
not open it. While it is set and `STOCKWISE_DATA_DIR` is not, each command prints a warning.

## Configuration

Optional. StockWise reads `./stockwise.toml`, or else `stockwise/config.toml` in your OS config
directory (`~/.config` on Linux, `~/Library/Application Support` on macOS), or `config.toml` in
[your own folder](#one-folder-for-everything). Unknown keys are an error, so a 0.8.2 config file is refused. The
file may start with `format_version = 1`; see [version numbers](stability.md#version-numbers).

```toml
refresh_ms = 1000
currency = "USD"
default_mode = "paper"        # "live" is refused
# charges = "zerodha"         # or "groww": your broker's price list for NSE and BSE
# alert_webhook = "https://..."
# quotes = "openalgo"         # ask your own OpenAlgo server first for NSE and BSE prices
# notify = ["desktop"]        # paper orders, risk limits, price feeds, `run --once`, `signal check --tell-changes`
# test_log = false            # do not save your backtests, and do not count earlier ones
# sec_contact = "Your Name you@example.com"  # who asks the SEC for company figures; sent there only
sort = "change_pct"           # change_pct, alpha, value, custom

[display]
summary = true
holdings = true
fundamentals_strip = true
orderbook = true

[[groups]]
name = "core"
watch = ["AAPL", "BTC-USD", "RELIANCE.NS"]

[[lots]]                      # holdings you type yourself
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
# max_drawdown_pct = "15"     # pause a strategy that lost this much since its best day

[paper]                       # what a new paper account and a backtest begin with; else 100000
cash = { INR = "500000", USD = "10000" }

# [accounts.trend]            # only for the paper account `trend`; the rest is as above
# cash = { INR = "200000" }
# [accounts.trend.risk]
# max_daily_loss = "2000"

# [brokers.openalgo]          # your own OpenAlgo server; the API key goes in the keyring
# url = "http://127.0.0.1:5000"
# holdings = true             # also show what your broker holds

[practice_orders]             # off unless you add it
alpaca = true                 # AI apps may prepare orders for your Alpaca practice account

[ai_apps]                     # off unless you add it; counts only in the config.toml of your settings folder
real_holdings = false         # true: your AI app, and the company behind it, see your real holdings, your dated
                              # trades and what your shares earned, also with --read-only

# [[holidays]]                # optional extra holidays or special sessions (no format bump)
# market = "NSE"              # NSE, BSE, NYSE, NASDAQ, INDIA, or US
# date = "2027-01-15"         # YYYY-MM-DD, local date at the exchange
# name = "Local holiday"      # optional
# session = false             # set true for a special trading session on a weekend or holiday
# open = "09:15"              # optional HH:MM (with close) when session = true
# close = "15:30"             # optional HH:MM (with open) when session = true
```

Built-in holiday lists cover NSE and BSE (2026–2027, including the 2026 Budget Sunday and Muhurat
sessions and the 2027 Muhurat day) and NYSE (2027 only). Plain US symbols such as `AAPL` use the
NYSE list because NYSE and Nasdaq close on the same days as a rule. NYSE 2026 and explicit
`NASDAQ:` symbols (2026–2027) are left out because their official calendar pages could not be
opened directly; early closes are excluded. A regular price always wins over the list. After a
market's last listed year, StockWise behaves as before and notes once per market that the list has
ended.

Write money and quantities as strings or whole numbers, not decimals such as `1.5`.
