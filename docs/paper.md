# Paper trading and risk limits

Paper trading is the default. Orders from `order`, the desk, `run` and MCP are written to a local
paper account. No broker is involved.

```bash
stockwise order buy AAPL 1 --dry-run
stockwise order buy AAPL 1
stockwise order sell AAPL 1
stockwise order positions
stockwise order status
```

## The paper account

It is a SQLite file, `stockwise/paper.db`, in your OS data directory (`~/.local/share` on Linux,
`~/Library/Application Support` on macOS). Each currency starts with 100,000 the first time you
trade in it, or with [the amount you choose](#choose-the-starting-cash). There is no reset command;
remove the file to start again.

### Choose the starting cash

100,000 is a lot in dollars and little in rupees. Set the size of the account you have in mind in your
[settings file](commands.md#configuration), for each currency:

```toml
[paper]
cash = { INR = "500000", USD = "10000" }
```

- `order`, `run`, the desk and the AI server all use it. `backtest` does too, unless you give `--cash`.
- **It counts only when a currency is used for the first time in an account.** Cash that is there already
  never changes. If the account began with another amount, `order`, `run` and the desk say that the
  setting has no effect.
- A new account begins at once with your main currency, `currency` in the settings, and with every other
  one at the first order in it.
- For another amount you need a new account: move `paper.db` away, with `paper.db-wal` and `paper.db-shm`
  if they are there, or set `STOCKWISE_DATA_DIR` to a folder of its own.
- [`compare`](#compare-run-with-its-backtest) begins its backtest with what the account really had.
- [Risk limits](#risk-limits) do not grow with the account. `max_order_notional` stays at 100,000,
  which is 20% of an account of 500,000.

## Going back to an older version

A new version can store the account in a new format, which older versions cannot open. Before it changes
the format it saves a complete copy beside the account, such as `paper-format-6-2027-01-04.db`: 6 is the
format from before, followed by the date. The first command that opens the account names the copy once.

- If the copy cannot be saved, for example because the disk is full or the folder cannot be written, the
  account is not changed. The error says why.
- Copies are never overwritten or deleted. Remove them yourself when you no longer want them.
- A preview of an order makes no copy, unless it is the first command that opens the account.

To go back, stop `run`, close the desk and quit your AI apps first. Then, in the folder of the account:

1. Move `paper.db` to another folder, and `paper.db-wal` and `paper.db-shm` too if they are there. These two
   belong to the account of now and would damage the older one.
2. Copy the older file and name the copy `paper.db`:

   ```bash
   cp paper-format-6-2027-01-04.db paper.db
   ```

3. Install and start the older version.

Orders from after the date of the copy are not in it.

An older version also refuses a settings file with `[paper]`, because it does not know that key. Take
[`[paper]`](#choose-the-starting-cash) out first.

## Orders and fills

- Without `--limit`, the order is a market order. It fills from a live quote, with slippage and
  charges from the [cost model](methodology.md#costs). [A large one costs more](#the-size-of-an-order).
- With `--limit`, it fills at once only if the live price allows it. Otherwise it waits.
- With `--stop`, it waits until the price is there. See [Stop orders](#stop-orders).
- **While the market is closed, every order waits** for the first price of the next session, and the
  output says so. A market counts as closed when the last regular price is older than 30 minutes, so a
  share that hardly trades can wait too. In New York and India the usual closing time counts as well.
  Elsewhere an order can still fill at the closing price for up to 30 minutes after the close. Prices from
  before and after regular trading fill nothing. Crypto never closes.
- A waiting order fills while `run` or the desk is open, or the next time you use an `order`
  command; it is then checked against the prices since. `order status` lists it.
- Your settings can name [your broker's charges](methodology.md#your-brokers-charges). A waiting order keeps
  the charges it was placed with.
- `--intraday` uses intraday charges for NSE and BSE orders that fill at once. It is refused while the
  market is closed.
- `--dry-run` shows the expected fill, slippage, what the size adds to it, charges and breakeven price. It
  writes nothing.
- Selling more than you hold goes short.
- A buy that the cash in its currency does not pay for, charges included, is refused, unless it only
  closes a short. A waiting buy is cut to what the cash pays for when it fills.

### Stop orders

```bash
stockwise order sell INFY.NS 10 --stop 1050
stockwise order sell INFY.NS 10 --stop 1050 --limit 1040
stockwise order buy INFY.NS 10 --stop 1150
```

- **A stop to sell** waits until the price is at or below it, and then sells at the market. **A stop to buy** waits until the
  price is at or above it. The ticket of the desk has a field for it, too.
- **After a gap it gets the price that is really there.** When a share closes at 1,100 and opens at 1,000, a stop at
  1,050 sells for about 1,000.
- **With `--limit`** it sells for no less than the limit, or buys for no more. When the price jumps over the limit, the order
  goes on waiting at the limit, so it may not protect you.
- **It waits until you cancel it**, also over days, a restart and a split, which moves the stop with the shares. A
  `--limit` order without a stop ends with the day.
- **It fills whole**, like every order that you place yourself, also on a day with little volume. A large one
  [pays for its size](#the-size-of-an-order). A real order could sell in parts and at worse prices.
- **It also fills on a day when an Indian share is [locked at its price limit](methodology.md#indian-shares-at-their-price-limit).**
  A real order would wait then, because nobody buys. Only the orders of `run` wait here.
- **The kill switch and the daily loss limit** do not hold back a stop that closes a holding or a short. One that adds risk is
  cancelled if one of them is on when the price is there, also when it has a limit that is not reached yet.
- **The limits on the size** of an order and of a position are checked when you place it, by the price of the stop. After a
  gap a buy can cost more than they allow, but never more than the cash. An order that waits for the next open does the same.
- **Charges and the usual volume** are those of the day on which you placed it, also when it fills weeks later.
- **Somebody has to look.** The stop is checked while `run` or the desk is on and with each `order` command.
  - **A program that is on** sells at the first price that it sees at or below the stop. When the price falls fast, that is
    a little worse than the stop, as at a broker.
  - **When nothing was on**, as with `run --once`, the next command looks at the prices since. A day that opened beyond the
    stop gives the price of the open. A day that went through it gives the stop itself, which is slightly better than real
    trading would be.
- **It never opens a short position** when it was no larger than your holding: it sells what is left. When nothing is
  left, it ends once the price is there. Until then it stays, and would sell shares that you buy later, so cancel a stop
  that you do not need any more.
- **A stop on the wrong side of the price is refused**, and so are one with `--intraday` and one with a limit that it could
  not get.
- Two orders of which one cancels the other do not exist here.

### The size of an order

A large order moves the price against itself. Market orders on paper pay for that by [the rule of a
backtest](methodology.md#large-orders), from the volumes of the last 20 days with trading.

- **An order you place yourself** is not limited by the volume. Before it is sent, `order`, its `--dry-run` and the
  ticket of the desk say what its size costs. Limit orders pay their limit or better, as before.
- **An order of `run`** gets at most 10% of the volume, exactly as in a backtest. Its price is that of the first
  quote. It is booked with that price as soon as 10% of what was traded so far covers it, which for most
  shares is a minute or two after the open. Until then `order status` shows it as waiting with its price. A
  larger one is settled when the day is over. On other [bar sizes](backtesting.md#bar-sizes) it is the volume of that
  bar that counts, and the order is settled when that minute, hour or week is over.
- **On weekly bars** the volume of the whole week counts, so an order can wait until Friday and still gets the price of
  Monday's open. A backtest does the same. For an order that is large next to the volume of a day, both are better than
  real trading would be.
- **The rest** of a cut order behaves as in a backtest: that of a buy is cancelled, and a sale goes on at the
  next open until everything is sold.
- **An Indian share that is [locked at its price limit](methodology.md#indian-shares-at-their-price-limit)** fills no buy at
  the upper limit and no sale at the lower one, for a strategy on daily bars. As long as every price of the day is that
  of the limit, the order waits. When another price trades, it is booked at the price of the open. When the day ends
  locked, a buy is cancelled and a sale goes on at the next open, and the output says so. `run` has no option against
  this.
- **For many shares** the volume is asked for five shares at a time, so that new quotes do not wait for it. An order
  keeps the first price that came for it, also when that was looked at some seconds later. When the price
  source does not answer or was asked too often, it is left alone for a minute.
- **A day that the price source leaves out** settles no order. It then gets the open of the next day that the source
  has, as in a backtest, which never sees the missing day.
- **When the volume is not known**, as for currencies and some indices, or cannot be read, the order fills whole at
  the usual slippage, and the output says that its size was not checked.
- Orders that already waited before you updated StockWise fill as they did before. Nothing that was filled
  changes.

## What each trade earned

```bash
stockwise order trades
stockwise order trades --strategy sma-cross --from 2027-01-04
stockwise --csv order trades > trades.csv
```

One row for each paper trade ever made on the account, from the first buy to the sale after which nothing was held:
who traded, both days, quantity, average prices, the charges of both sides, and the result after them in money and in
percent of what the shares cost.

- **A position that you still hold** is a row marked `still open`, without a result. If you sold a part of it, that part
  has a row of its own with its result. What was bought first is sold first, as in the account.
- **The results are those of the account.** Those of a share that you hold add up to `realized` in `order positions`.
- **After a split** the quantities and prices are in the shares of today. The money stays the same.
- **A short sale** begins with the sale, so `FIRST` is the day you sold and `AVG IN` the price you got.
- **Who** is the name of the strategy, or `you` for `order`, the desk and an AI app. `shared` marks a trade in which more
  than one had a part: the account has one position for everybody, so nobody knows whose shares were sold. With
  `--strategy` such a trade is listed, but it is in no total.
- **`--from` and `--to`** go by the last day of a trade, because that is when it earned something, and by the first
  day of one that is still open. Days are those at the exchange.
- **Each currency has its own total.** They are never added together.
- **Dividends are not in it.** The paper account books them as cash, and not as a part of a trade.
- **It only reads.** It asks for no price, fills no waiting order and changes nothing, also while `run` is on. An account
  of an older version is shown without converting it.

## Notes on orders

```bash
stockwise order buy INFY.NS 10 --note "breakout, stop at 1050"
stockwise order note cli-1700000000000000000 "sold too early"
```

Write down why you placed a paper order, and read it again when you look at the result. A note can be added or changed at any
time, also after the order has filled. `order status` shows the ids. The ticket of the desk has a field for it.

- `order status` and `order trades` show the notes, and so do their `--json` and `--csv`.
- **Orders of `run` have their reason** without anything to type: the condition of the strategy, such as
  `close < lowest(10)`, or its stop. It stands beside your note and is not replaced by it. Orders from before this version
  have none.
- A note is one line of at most 500 characters. Control characters are left out.
- Notes stay on your computer: no alert has them. An AI app that you connected sees them with the paper orders it asks for.
- They are in the paper account itself, whose format stays the same. An older StockWise opens it and does not show them.

## A test in its own folder

To try a strategy with a clean account, and keep your own account and settings as they are, give the test
[a folder of its own](commands.md#one-folder-for-everything):

```bash
export STOCKWISE_DATA_DIR="$HOME/stockwise-january"
stockwise folder
stockwise run sma-cross --symbols AAPL,MSFT
```

`stockwise folder` shows which account the next commands use. The variable counts only in this terminal. Set it
again in each new one, or a command goes to your usual account. Prices are downloaded once more, because
the folder has its own.

To end the test, close the terminal or run `unset STOCKWISE_DATA_DIR`. The folder stays until you remove it.

**Not apart:** broker keys are in the keyring of your system, which every folder shares.

## An account for each strategy

In one account all strategies and your own orders share the cash, and one position for each share. When two of them
trade the same share, nobody can say afterwards whose it was. To keep them apart, give a strategy an account of its own:

```bash
stockwise order account new trend
stockwise run sma-cross --symbols AAPL,MSFT --account trend
stockwise order positions --account trend
```

- **Apart** are cash, holdings, orders, pauses and what `run` notes. **Shared** are saved prices, settings, saved
  signals and your real holdings, so no price is downloaded twice.
- **Without `--account`** a command uses the usual account, which stays as it is. Once you have several, commands say
  which one they show. `--account usual` names it.
- **Only `order account new` makes an account.** Every other command refuses a name that does not exist and lists those that
  do. So a typing mistake in a scheduled start cannot trade in a new, empty account. A name has lower case letters,
  digits, `-` and `_`.
- **The [risk limits](#risk-limits) count for each account alone.** Three accounts with a daily limit of 5,000 can lose 15,000
  together. The kill switch under `[risk]` stops all of them.
- **[`max_drawdown_pct`](#stop-after-a-long-loss)** counts for each strategy in each account, so its best day and its pause in one
  account do not touch another. Under `[accounts.trend.risk]` it takes the place of the number under `[risk]`, also when it is
  looser. A strategy file can only make it stricter. A backtest knows no account and uses `[risk]`.
- **What is there already is not divided.** Holdings and trades never move between accounts. When a strategy still has a
  position in another account, `run` says so, because it does not decide on that one any more.

An account can have its own [starting cash](#choose-the-starting-cash) and limits in your [settings file](commands.md#configuration).
Everything else is as for the usual one:

```toml
[accounts.trend]
cash = { INR = "200000" }

[accounts.trend.risk]
max_daily_loss = "2000"
kill_switch_armed = false     # `true` stops this account only
```

**The desk, `dashboard`, `watch --portfolio --paper`, `statusbar` and the AI server** show one account: the usual one, or the one you name when
you start them. The desk has its name at the top, where an order goes to. You choose the account of an AI app
[in its settings](ai.md#a-paper-account-for-an-ai-app); the app is told the name and cannot reach another account.

**Splits and [new symbols](#new-symbols)** reach every account: a split when an account is next used, and `order rename` in all of them at
once.

**`run --status` and [`report`](commands.md#report)** show all accounts, each by its name and never added together, or only the one you name.
Two strategies that trade the same share in two accounts are both counted. [`compare`](#compare-run-with-its-backtest) needs
the name when a strategy ran in more than one. With `--json` the name is in `account`, once there are several.

The accounts are in `accounts/` beside `paper.db`, a folder for each. `stockwise folder` lists them, and
[a copy of your data](#a-copy-of-your-data) has all of them. To remove one, stop its `run` and delete its folder.
StockWise versions from before this do not know `--account`, refuse it, and also refuse a settings file with `[accounts]`. They go
on with the usual account.

## A copy of your data

```bash
stockwise folder copy ~/stockwise-copy
```

This saves a copy in a new folder, also while `run` or the desk is open. A test over some months is worth one
now and then.

- **In it** are all paper accounts, what `run` and [`compare`](#compare-run-with-its-backtest) need, saved signals, which alerts were told,
  imported holdings and trades, reports, your settings, and prices from your own files.
- **Not in it** are prices that StockWise can download again. Recorded prices and old minute bars are no longer
  available anywhere. The output names them if you have any, and `--recorded` adds them. Strategy files that you wrote and a
  `stockwise.toml` outside StockWise's own folder stay where they are, so copy those yourself.
- **It is private.** On Linux and macOS only you can read it. Broker keys are not in it, but the settings are copied
  as they are, also an address in `alert_webhook`, which works like a password.
- **Nothing is overwritten.** The folder must not exist yet. Until the copy is whole and its databases are checked, the
  folder has `.unfinished` in its name. One that stays, for example after a power cut, can be deleted.

To see what is in it, or to go on with it, name the copy as [the folder for everything](commands.md#one-folder-for-everything):

```bash
stockwise --data-dir ~/stockwise-copy order status
```

That works on the copy and can change it, for example fill an order that waits. To keep the copy as it is, make a
copy of it first and use that one: `stockwise --data-dir ~/stockwise-copy folder copy ~/stockwise-again`.

**To go back to a copy,** stop every `run` and the timer of `run --once`. Then use the copy in all your commands,
with `--data-dir` or `STOCKWISE_DATA_DIR`, and write `--data-dir` with its full path
[into the timer](#let-the-computer-start-it). `run --once` goes on from there: no day is traded twice. Days since the
copy that it cannot decide on any more are named as missed. The data from before stays where it was.

If a `run --once` was at work while you copied, its day can look interrupted in the copy. The next start says so
and does not decide on that day again. A basket is then brought to its target weights again.

## Currencies

Each currency has its own cash. Orders work for US, NSE and BSE, crypto, Xetra, Milan, Madrid,
Toronto, Sydney, Hong Kong, Tokyo and more, each in its own currency.

London, Paris, Amsterdam, Brussels, Stockholm, Swiss, Singapore, Johannesburg and Tel Aviv list
shares and funds in several currencies under similar tickers. For those the currency comes from the
price feed and is saved with the share. An order is refused while the feed does not name one.

**Prices are always in the main currency.** London quotes most shares in pence: Vodafone at 126.7
pence is 1.267 GBP here, in quotes, orders, charges, dividends, limits, alerts, reports and `--json`.
So type `--limit 1.25`, not `--limit 125`. A limit that is clearly in pence is refused. South African
cents and Israeli agorot work the same way.

**If the feed later names another currency for a share**, or pence instead of pounds, StockWise says
so and refuses orders in that share. Nothing already booked changes, and waiting orders do not fill.

1. Close what you hold at a price of your own: `order sell VOD.L 100 --limit 1.25`. Type it in the
   currency it was booked in.
2. If the change is right, accept it with the code that the refused order names, such as
   `order currency VOD.L GBp`: `GBp` is pence and `GBP` is pounds. Cancel waiting orders in that share first.
   The saved prices of that share move to `vault/set-aside/`, and `run` and `backtest` download new
   ones. Nothing there is used or deleted; remove the folder yourself when you no longer want it.
   Minute prices older than 29 days and recorded ticks cannot be downloaded again. If the command is
   interrupted, run it again.

`run` works with all of these except Tel Aviv, whose trading days and clock changes it does not know.

## Splits and bonus issues

When a share you hold or have ordered is split, the paper account follows it: after a 10-for-1 split, 10
shares bought at 1,000 are 100 shares at 100. The total cost stays the same. A bonus issue of 1:1 counts as
2 for 1, and a reverse split works the other way.

- **When:** with the first price of a new share. `order` commands, `run`, the desk and the AI server look for
  splits at Yahoo and say what they changed. A split from before you updated StockWise is corrected too.
- **Once:** each split is saved in the account and never counts twice, also after a restart.
- **Waiting orders** from before the split are corrected: a buy of 2 at 900 becomes 20 at 90. One that does
  not come to whole shares is cancelled, unless it sells what you hold. Corrected orders do not see prices
  from before the split.
- **Fractions:** a reverse split can leave part of a share, such as 1.25. You can sell it.
- **No clear ratio:** then StockWise says so and changes no quantity or limit. Waiting orders in that share
  only stop seeing prices from before it. A spin-off is such a case: Yahoo lists it with a ratio such as
  1281:1000, and your number of shares stays the same.
- **No answer from Yahoo:** while it is not known whether a share was split, its waiting orders see no price,
  and new orders for it are refused. If you hold it and its price has moved by more than about 15%, which can
  be a split, your buys of other shares in the same currency wait too, and new ones are refused: the loss and
  weight limits need to know what it is worth. Sales of what you hold go on. `run --once` asks again for up to
  an hour. While the market is closed, the desk may ask you to send an order again a moment later, because it
  looks first.
- **Today's loss** after a split counts from the price of the day before in new shares, so a split is neither a
  loss nor a gain.
- **Yahoo may name a split late.** Until it does, the account shows a loss or gain that is none, and the daily
  loss limit can refuse a buy because of it. An order sent before that is not corrected, so on the day of a split
  check the quantity yourself.
- **Before you update StockWise, stop `run` and close the desk.** An older version that is still running goes
  on with the old number of shares and can book wrong orders. Once closed, it cannot open the account again.
- **An order that finds the split is not sent,** and neither is one that was typed before another program, such
  as `run` or the desk, had corrected the account. Its quantity and prices may be for old shares: check what you hold now
  and send it again.
- **The average cost** can be off by a tiny rounding after a split that leaves fractions of a share, such as
  899.999973 instead of 900. Cash and the number of shares are not touched by that.
- `order status` lists fills as they were made, in old shares. The dashboard, `watch --portfolio --paper` and
  `statusbar --paper` only read the account, so they show old shares until another command has corrected it.
- **`run`** loads its prices again and starts the strategy anew, because its averages were made of old
  prices. It does so too when a share is split that the rules only look at. Positions and orders carry on.

## New symbols

When a company changes its symbol, Yahoo gives no price for the old one any more. The paper account and
imported holdings still have it. StockWise does not find this out by itself, so name both symbols once:

```bash
stockwise order rename ZOMATO.NS ETERNAL.NS
```

- It shows what is booked under the old symbol and changes it after you agree. Quantities, costs, cash and
  waiting orders stay as they are. A split on the same day is then found and counted as usual.
- What you imported from a broker is renamed too, and later imports use the new symbol.
- Stop a `run` that trades the share first, and start it again with the new symbol. The command is refused while
  one with the old or the new symbol is on, and up to 20 minutes after one that ended without a word, as when the
  computer was switched off.
- `run --once` goes on with the next day: no day is decided on twice or left out. The strategy begins anew from
  the prices and the account, as after a split, so a basket is brought to its target weights again.
- A desk or a `run` on other shares can stay on. Its waiting orders are not affected.
- `compare` and `report` find earlier runs under the new symbol. The list of saved signals keeps the old symbol
  for old signals.
- It is refused when you already have a position or a waiting order under the new symbol: two shares are never
  joined into one. Sell it or cancel the order first. It is also refused when you traded the new symbol while you
  held the old one, because that would change what the old shares cost.
- It is refused, too, when the price feed does not know the new symbol, or quotes it in another currency than your
  shares are booked in.
- It cannot tell whether both are the same company. If the price differs a lot, or the old symbol still has a
  price, it says so: check that before you agree.
- Shares you imported from a broker are added to those that the same import has under the new symbol, and it says
  so first.
- A refusal changes nothing. If a file cannot be written on the way, the paper account stays as it was: run the
  same command again, and it does the rest. The saved prices of the old symbol are moved last, when the rename is
  done. If only that fails, it says so, and the same command does that as well.
- Your settings file and your strategy files are not changed. If the settings have the old symbol, you are told
  where. In a strategy file, change it in `[weights]` and in rules with `of` yourself.

## Run

```bash
stockwise run sma-cross --symbols AAPL,RELIANCE.NS
```

`run` paper-trades a strategy on the same finished bars that `backtest` uses, of any
[bar size](backtesting.md#bar-sizes), and fills on live quotes, within
[the volume limit of a backtest](#the-size-of-an-order).

- It says at once how many symbols it loads. A terminal then shows the place of each symbol. Without a
  terminal, a load that takes longer than a few seconds prints a line now and then. All of this goes to
  stderr, so `--json` and `--csv` output stays clean.
- It first shows the strategy its past bars, without placing orders. A strategy that would already
  hold a position starts flat and waits for its next signal.
- When the cash does not pay for every buy at an open, the buys placed first get it, as in a backtest.
  For this the first quotes wait up to a minute for each other. Money from a sale counts from the next bar.
- Positions and open orders carry on after a restart. Missed bars are never traded late.
- It decides when a bar ends, so a daily run must be on at the market's close, or be started
  [once a day](#once-a-day). In India it decides [at 16:00](#the-closing-price-in-india).
- **Bars of 5 minutes to an hour** are over once their last minute is there, or a later one. When neither
  comes, for example because nothing trades, `run` waits half an hour. Yahoo gives some exchanges 15 to 20 minutes
  late, London and Sydney among them, so the decision comes that much later than in a backtest.
- **A weekly run** must be on when Friday's closing price comes, soon after the close and in India at 16:00. Its
  orders fill at the next open. When Friday is a known holiday (from the built-in list or `[[holidays]]` in
  `stockwise.toml`), the week is over after its last listed session. When Friday is not in the list, the week
  counts as over on Saturday at 12:00 UTC, so leave `run` on until then. That is for shares. A week of coins
  ends with Sunday, on Monday at 00:00 UTC.
- **It does not start** when the free source has fewer bars of that size than the strategy needs.
- **Known holidays and weekend sessions** use the built-in list (NSE and BSE 2026–2027, including the 2026
  Budget Sunday and Muhurat sessions and the 2027 Muhurat day; NYSE 2027, also used for plain US symbols such
  as `AAPL`) plus days added under `[[holidays]]` in `stockwise.toml`. `run` does not wait for a price on a known
  holiday: it looks for half an hour after the usual open whether there is one after all, notes once which day is
  closed and why, and moves on to the next session. Listed weekend and
  holiday sessions are traded (the 2027 Muhurat day has no announced hours yet, so none are guessed). A regular
  price always wins over the list, including when a bar is not finished yet. Unlisted days behave as before.
  One exception: a week before a listed Friday is decided on after its last listed session, before Friday could
  show a price. Bars of 5 minutes to an hour leave weekend sessions out, in `run` and in a backtest.
  Crypto trades every day. After a market's last listed year, StockWise behaves as before and notes once per
  market that the list has ended.

### The closing price in India

Since 7 December 2026 the official close of large NSE shares comes from an auction after normal trading. Trading
ends at 15:30 and the auction at 15:45, and Yahoo's prices are up to 15 minutes late. So a day counts as finished
from **16:00 Indian time** on, for every share and index of NSE and BSE, whether it has the auction or not. Until
then `run`, `signal check`, `backtest`, `vault pull`, alerts on indicators and the backtests of the AI server use
the day before.

- **For Indian shares, `run --once` is the safest way**, started at 16:00 or later. An earlier start after 15:30
  waits until 16:00 and says so.
- **A `run` that stays on decides at 16:00.** One that is stopped before has not decided on the day. Started again
  before 16:00 it still does.
- **Bars shorter than a day** leave the auction out. The last one of a day ends at 15:30 and does not wait for it.
- **An order that `run` decides on that day fills at the next open,** never at the price of the auction.
- **If you used a build from before this rule,** the prices saved in the afternoon can have an early close for the
  newest day. The next download replaces it, so there is nothing to do. Trades of a paper account and saved
  signals stay as they are; [`compare`](#compare-run-with-its-backtest) can show a difference on such a day.

### Once a day

```bash
stockwise run sma-cross --symbols AAPL,MSFT --once
```

With `--once` nothing has to stay open. Each start fills the orders of the day before, decides on the
day that has just finished, places the orders for the next open and ends. Start it once between each close
and the next open, at any time. It then makes the same orders as a `run` that stayed on, also over weekends
and holidays. On a known holiday it names the holiday and decides on the day before without warning that it
is not clear whether the market opens, and waiting orders stay open; a regular price still wins over the list.
Without an answer from the price source, and in the first half hour after the usual open, it does say that this is
not clear, and decides nothing.

- **A second start in the same evening does nothing.** Neither does one next to a `run` of the same strategy
  that is on, or two at the same moment. A strategy is known by its name, so give two rule files that
  trade the same share different names.
- **A start after the next open is too late.** It says which day was missed and trades nothing on it, because
  the price that the orders would have had is gone. Every later start lists the missed days again.
- **A basket** keeps its rebalance dates from start to start. When it missed one, it says so and makes up for
  it on the next day that it decides on in time. A `run` that is started again rebalances at once instead.
  In a few cases `--once` does that too, also in the middle of a period, and says why: after a split of one of
  its shares, when you changed its settings, when a `run` was on in between, and after a start that was interrupted.
- **When a closing price is late** or there is no connection, it tries for up to an hour. Then it fails and names
  the share, and you can start it again until the market opens. The other shares are traded, but a basket needs
  the prices of all. [`--wait`](#when-a-closing-price-is-missing) makes it wait shorter or longer.
- **For a long list** use [`--file`](commands.md#symbols-from-a-file), with the full path of the file when the
  computer starts it. A changed list is a changed setting for a basket, so it rebalances at once.
  A sale that is still waiting then is finished first, with its old quantity. That share gets to its new weight at
  the next rebalance.
- **When a `run` is on for only some of the symbols**, it fails and decides nothing. Start it without those.
- It works with daily bars and with shares. Coins trade without a break, so leave `run` on for them.

**What can differ from a `run` that stays on.** The next start sees the fills of an open hours later:

- It uses the first price of the first minute that each share traded in, and `run` uses the first live
  quote. They are usually the same or very close. After more than 29 days it uses the open of the day.
- It checks the daily loss limit, the kill switch and the position limit with the settings and the prices of
  your other holdings at that time, not those of the open. So a limit can refuse an order that `run` would
  have filled, or the other way round. The output says when an order ended without filling whole.
- When the cash does not pay for all buys, those whose shares first traded in the same minute share it in the
  order in which they were placed. `run` waits up to a minute for a late one.

[`compare`](#compare-run-with-its-backtest) counts all starts with the same settings as one run, and names the
trades of missed days.

It keeps what it needs in the folder `run-days` beside `paper.db`. If you delete that, it forgets the missed days
and a basket begins again. To start again with a new account, remove both.

#### When a closing price is missing

Yahoo sometimes has no closing price for a few shares, and it may not come before the next session. To end without
waiting an hour for it:

```bash
stockwise run sma-cross --symbols AAPL,MSFT --once --wait 0s
```

`--wait` takes a whole number with `s`, `m` or `h`, up to `24h`, such as `10m`. The default is `1h`. It waits this long
for a connection, and again for closing prices. With `0s` it asks once, so a computer that has just woken up may have no
connection yet.

What is decided when the wait is over:

- **Rules:** each share that has its closing price is decided on. A share without one is not.
- **Rules with `max_positions`:** when the wait was shorter than an hour, only shares that you hold are decided on, so
  sales go on. The others wait, because the missing share could be the one to buy. If you hold the missing share, it
  takes its place anyway, and all others are decided on.
- **Rules with `avoid_earnings_days` or `exit_before_earnings_days`:** `run` loads the local corporate-event cache
  and TOML/CSV overrides from your StockWise folders, suppresses new entries within `N` trading days of a known
  earnings date (recording `blocked: earnings in N trading days (YYYY-MM-DD)`), and optionally closes open
  positions within `M` trading days.
- **Rules that look at another share or an index,** whose price is missing: when the wait was shorter than an hour,
  nothing is decided. The price of the day before is not used instead.
- **After an hour or more,** and in the last three minutes before an open, it does what a `run` that stays on does:
  `max_positions` chooses between the shares that have a price, and the rules use the last price of the index.
- **A basket** needs the prices of all its shares, however long the wait was.

A later start decides on the shares that were left out, once each, if their closing price comes before the next open.
After that the day is missed for them. Their orders come after those of the others, so when the cash does not pay for
all buys, they get what is left.

**For a script,** the exit code tells what happened:

| Exit code | Meaning |
|---|---|
| `0` | Done. Also when there was nothing to decide, or when it is not clear whether a market opens |
| `3` | Only with `--wait`: some shares are done, and others were not decided on because a price is missing |
| `1` | Failed, or nothing was decided because a price is missing. Without `--wait` also when only some shares are missing |
| `2` | The command was typed wrong |

The message names the shares without a price and those that were not decided on. With `--json` the last line on stderr
has them as lists. In `missing` there can also be an index that the rules look at:

```json
{"error": {"code": "prices_missing", "message": "...", "missing": ["AUTO:MSFT"], "not_decided": ["AUTO:MSFT"], "decided": ["AUTO:AAPL"]}}
```

`notify` tells you about exit codes `1` and `3` alike.

#### A screen on paper

A [basket](backtesting.md#baskets) chooses again in each new week, month or quarter. With `screen = true` in its file, `run --once` is ready for a long list
that changes:

```toml
name = "my_growth"
kind = "rebalance"
every = "month"
top = 10
keep = 20
rank_by = "return(126)"
hold_if = ["close > sma(200)"]
screen = true
```

```bash
stockwise run my-growth.toml --file my-list.txt --account growth --once
```

- **Each choice is told and saved.** The output names what comes in and what goes out, each with its reason, such as
  ``out: CCC.NS: `close > sma(200)` does not hold (close 88.1, sma(200) 91.4)``. The choice is saved as a [screen](commands.md#saved-screens) with every
  symbol of the list, so [`screen score`](commands.md#did-a-high-rank-do-better) counts it, and `screen list` shows it.
- **A late price stops nothing.** A symbol whose closing price is missing after the [wait](#when-a-closing-price-is-missing) has no answer that day, and the basket chooses
  between the others. Its day is over then, and the next start goes on with the newest one. A symbol without enough prices takes no part either. But when the missing one is held or ordered, nothing is decided, because nobody knows
  what the account is worth.
- **A source does not answer.** When a rule looks at [company figures](backtesting.md#rules-on-company-figures), and the SEC or, for splits, the price source does not
  answer for a symbol that is held, or for any, nothing is decided and the start fails. So a connection that is down sells nothing. What stays unknown is different, such
  as a company without figures or a day without known [dividends](backtesting.md#rules-on-dividends): it meets no condition, so it is sold at the next choice, and the
  reason says `not known`.
- **What left your list is sold.** Change the list file whenever you want. What the strategy bought and the list no longer has is sold at the next start. The other
  shares stay as they are until the next period, and so does the money of the sale. A new symbol takes part in the next choice, and the output names it. Without
  `screen = true` a share that left stays in the account.
- **Other settings begin anew.** After a change of the strategy file itself the basket chooses at the next start, and the output says so.
- **One list for each name.** Give the file for a second list another `name`. Otherwise each list sells what the other one bought.
- **The same limits.** `[risk]` counts as for every other strategy, and so do `max_drawdown_pct`, a pause and the kill switch. An order that a limit refuses is not
  sent, although the saved screen has the symbol as chosen.
- **Give it an account of its own** with [`--account`](#an-account-for-each-strategy). Otherwise it takes the shares that another strategy or you hold of the same
  symbol as its own, like every basket.

It needs `--once`, as do rules on [dividends](backtesting.md#rules-on-dividends) and [company figures](backtesting.md#rules-on-company-figures): a `run` that stays on would
not hear of a new figure. `screen = true` changes no backtest. A backtest knows the price that was late on paper, so the two can choose differently on such a day, and
[`compare`](#compare-run-with-its-backtest) shows it, including for rules on dividends and company figures. Paper money only: nothing here sends an order to
a broker.

#### Is it still running?

```bash
stockwise run --status
```

This shows each paper strategy that was started on the account, with `run` or with `--once`, and trades nothing.
Name a strategy, as in `stockwise run sma-cross --status`, to see only that one:

- its symbols, how it was started, and when it last ran;
- the day it last decided on, the days it missed, and its orders that still wait;
- whether it is **behind**: the market has finished a newer day that it did not decide on. After each close
  this is so until the next start of `--once`, or for some minutes with a `run` that is on. The output says
  until when a start of `--once` still counts.

Known holidays (NSE and BSE 2026–2027, NYSE 2027 including plain US symbols such as `AAPL`, and
`[[holidays]]` in `stockwise.toml`) are not missed days, and listed weekend sessions are counted. A regular
price always wins over the list: a day with a price (or an unfinished session quote) still counts. Unlisted
days count only when the share has a price of them, so an unlisted holiday is not a missed day either. After
a market's last listed year, `run --status` works as before and notes once per market that the list has ended.
In India a day counts [from 16:00 there](#the-closing-price-in-india), when `run` decides on it.
Without a connection, or when a closing price is late, the output says that it is not known.

A strategy that you stopped on purpose stays in the list as behind. One that you started again without some of its
symbols is shown twice: as it is now, and as replaced.

For a script, `stockwise --json run --status` has the field `behind`: `true`, `false`, or `null` when it is not
known. It is there for all strategies together and in each entry of `strategies`. With `--once`, `start_before`
is the time until which the newest day can still be decided on.

It only reads: the paper account and the files beside it stay as they are, also while `run` is on. The days
that a `run` without `--once` missed are found with the prices, so without a connection some can be left out.

#### Let the computer start it

StockWise installs nothing by itself. Ready files with made-up paths are in
[`examples/run-once`](../examples/run-once). Use full paths, and times that are after the close and before
the next open all year, also when the clocks change. For Indian shares take 16:00 Indian time or later. Two
times a day, one in the evening and one in the morning, give it a second chance.

These start in no particular folder, so put your settings into `stockwise/config.toml` in the
[config directory](commands.md#configuration), or name the file with `--config`. With `notify` in there you
[hear of it](commands.md#what-stockwise-tells-you-by-itself) when a start fails or a day was missed. Two things
send no message: a settings file that cannot be read, and a computer that is off. After the second, the next
start names the days it missed.

They do not see `STOCKWISE_DATA_DIR` from your shell either. If you use
[your own folder](commands.md#one-folder-for-everything), write `--data-dir` and its full path into the command,
or the orders go to the usual paper account. The `config.toml` in that folder is then the settings file. In the
Mac file these are two more `<string>` lines after `--once`:

```xml
<string>--data-dir</string>
<string>/Users/you/stockwise-test</string>
```

For systemd and cron, add `--data-dir /home/you/stockwise-test` after `--once`.

**Mac, with launchd.** Put your paths into `com.example.stockwise.run-once.plist`, then:

```bash
cp com.example.stockwise.run-once.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.example.stockwise.run-once.plist
```

- **Asleep at that time:** launchd starts it once when the Mac wakes up. Before the next open nothing is
  lost. After it, that day is missed.
- **Off, or you were not logged in:** that start is left out. The next one is at the next time in the file. So a
  morning time saves the evening before.
- To stop it: `launchctl bootout gui/$(id -u)/com.example.stockwise.run-once`.

**Linux, with systemd.** Put your paths into the two files, copy them to `~/.config/systemd/user/`, then:

```bash
systemctl --user enable --now stockwise-run-once.timer
loginctl enable-linger
```

The second command lets it start while you are not logged in. After the computer was asleep or off, it starts at
once.

**Linux, with cron.** The times are those of the computer. cron leaves out what fell on a time when it was
asleep or off.

```text
0 18 * * *  /home/you/.local/bin/stockwise run /home/you/strategies/trend.toml --symbols AAPL,MSFT --once >> /home/you/run-once.log 2>&1
30 7 * * *  /home/you/.local/bin/stockwise run /home/you/strategies/trend.toml --symbols AAPL,MSFT --once >> /home/you/run-once.log 2>&1
```

#### `signal check` once a day

The computer can also start [`signal check`](commands.md#signal) and send you
[a message](commands.md#a-message-when-a-signal-changes) when your rule changed to ENTER or EXIT. It places no order.
Everything above about paths, settings and times holds for it too. With cron, for Indian shares on a computer that is
set to Indian time:

```text
30 16 * * 1-5  /home/you/.local/bin/stockwise signal check /home/you/strategies/trend.toml --symbols INFY.NS,TCS.NS --tell-changes >> /home/you/signals.log 2>&1
0 8 * * 2-6    /home/you/.local/bin/stockwise signal check /home/you/strategies/trend.toml --symbols INFY.NS,TCS.NS --tell-changes >> /home/you/signals.log 2>&1
```

- **The first time is after the close**, at least 20 minutes, because a day counts as finished only then.
- **The second time is before the next open.** It sends what did not go out the evening before, and says nothing else twice.
- For launchd and systemd, take the files in [`examples/run-once`](../examples/run-once). Give them another name and
  label, and replace the arguments after the program with those above.
- cron and systemd may not reach your keyring. Then set the address in the environment, such as
  `STOCKWISE_ALERT_SLACK`, in a file that only you can read.
- Send yourself a test first: `stockwise alert test slack`.

### Pause a strategy

```bash
stockwise pause sma-cross
stockwise resume sma-cross
```

A paused strategy buys nothing and still sells. That is not the same as stopping `run`: then its stops do not work
either.

- **Sales, stops and other exits go on.** Leave `run` on, or keep starting `run --once`.
- **Purchases are left out.** The output names each one: `refused: the strategy is paused`.
- **Waiting purchases are cancelled.** `pause` lists them first. `resume` does not bring them back. One that only closes
  a short position stays, because that is an exit. If another program gives such an order a price in the same
  moment, it can still fill.
- **After `resume` it buys at its next signal.** The ones in between are not made up for.
- **It lasts until `resume`**, also over restarts of `run` and of the computer.
- **It goes by the name of the strategy**, so a strategy that you run on two lists of symbols is paused on both.
- **It loosens nothing.** The kill switch and your limits count as before, also after `resume`.

**A paused basket does not rebalance.** Its shares stay as they are, and none is sold, also one that its rules would
drop. A sale that already waits still fills. To sell a share, use `stockwise order sell`. After `resume` it
rebalances when its next bar has ended, if that was due in the meantime.

`run --status` and the monthly `report` name the pause, and `compare` gives it as the reason of a missing trade. The file is
`paused.json` beside `paper.db`. While it cannot be read, no strategy buys anything, because nobody knows
which ones are paused. Waiting purchases are kept, and can fill once it can be read again.

### Stop after a long loss

```toml
[risk]
max_drawdown_pct = "15"
```

Once the money of a strategy is 15% below its best day, `run` and `run --once` [pause](#pause-a-strategy) it: it
buys nothing and still sells. The limit can also be in the [strategy file](backtesting.md#a-limit-on-losses); the smaller
number counts. There is no limit unless you set one.

- **Each strategy has its own money here:** what the account had before its first trade, with what its own trades have
  made since, open positions at their price. Another strategy or an order of yours does not count. A dividend counts
  for the shares that the strategy held itself before the ex-date. When others held that share too, each gets its part.
- **It is looked at when a bar has closed** for all of its symbols. Purchases that wait then are cancelled. With several
  symbols on bars shorter than a day, or coins, one can fill before the last symbol has its close.
- **You get one message**, on the screen and at the targets under `notify`.
- **It stays paused until you type `stockwise resume`.** Then the best day begins anew, so it can lose 15% again.
- **It survives restarts.** The best day is in `best-days.json` beside `paper.db`. When that file cannot be read, a
  strategy with a limit buys nothing until it can.
- **A split or a dividend that Yahoo names late can look like a loss** and pause the strategy. `run` asks for dividends at the
  open, 15 minutes and an hour after it, and at the official close, each time before it looks at the loss. If Yahoo does
  not know a dividend by then, or does not answer, the fall of the price counts as a loss until the dividend is booked.
  A strategy that was paused for it stays paused. Check what you hold, then `resume`.
- **A changed number counts from the next start of `run`.** The other limits are read again before each order.

It is one more limit. The kill switch, the daily loss and the order limits are as before.

### Compare `run` with its backtest

```bash
stockwise compare sma-cross
```

After some weeks of `run`, this tests the same strategy again on the same days, with the same symbols,
settings and money, and shows both side by side: return, trades, average prices and charges. It only reads
the paper account.

- **A trade** is an order that filled, at least in part. Two trades are the same when the strategy asked for
  them on the same bar.
- **Trades that only one of them made** are listed with the reason, such as "`run` was not on at the close".
  Where StockWise does not know the reason, it says so.
- **Charges.** The backtest pays the [charges](methodology.md#your-brokers-charges) that each start of `run`
  paid. When your settings name others now, the output says so.
- **Fewer than 30 trades** on either side prove nothing, and the output says that.
- **Restarts** with the same settings count as one run, from the first start to the last sign of life. A
  bar that has not ended yet is left out.
- **The backtest** uses the default options of `backtest`: dividends (which `stockwise run` and `run --once` now
  also credit on the ex-date into `paper_dividends` and cash), and the
  volume limit, which a `run` before version 0.9.0 did not have. The notes say when one of them made a
  difference. An order that filled on only one side because a share was locked at its price limit has that as its
  reason. The strategy file and the risk limits are those of the last start; a limit that you changed while
  `run` was on is not known.
- **The return** counts only what `run` traded itself, with the dividends that the account booked for those shares. When
  the account also had shares of others then, each gets its part. Both begin with what the account was worth at the first
  start, holdings at cost. Trades by hand or by another strategy change what `run` can do, and are counted
  in a note.
- **Splits** are no difference: trades from before one are shown in new shares, and a note names it. A strategy
  that buys a fixed number of shares buys old ones in the backtest too until that day. If the price source
  cannot be asked, a note says that a split would show as a difference.
- **Every [bar size](backtesting.md#bar-sizes)** of `run` can be compared. `--resolution` picks one when you ran the
  strategy on several.
- **Several currencies** give one result each, because each has its own cash. Symbols of one currency share its
  cash and pay their own charges, such as AAPL and BTC-USD.

For this, `run` keeps one small file per start in the folder `run-history` beside `paper.db`: its settings with the
text of the strategy file, the bars it saw, and its orders. Runs from before this command have none and cannot be
compared. You can delete the folder when `run` is off. Then `compare` has nothing to compare, and if you have two
strategies such as `each` and `each-stop`, their earlier orders can no longer be told apart for `max_drawdown_pct` and
`run --once`.

## Risk limits

```toml
[risk]
max_order_notional = "100000"     # largest value of one order
max_position_weight_pct = "25"    # largest share of the account in one instrument
max_daily_loss = "5000"           # stop adding risk after losing this much today (UTC)
kill_switch_armed = false         # true stops new risk
# max_drawdown_pct = "15"         # stop a strategy that lost this much since its best day
```

The values above are the defaults. A refused order says why, and `order` exits with code 1.

- Limits are checked when an order is placed, the weight at the last price. The kill switch and the daily loss are
  checked again when it fills. The weight is not, so a position can end a little above its limit: refusing a buy
  because the price moved a little would make the limit a matter of luck.
- Every name of a share is one position: `INFY.NS` and `NSE:INFY`, or `AAPL` and `NASDAQ:AAPL`. The
  same company on another exchange, such as `INFY.BO`, is a different one.
- Coins count per venue: `BTC-USD`, `COINBASE:BTC-USD` and `BINANCE:BTCUSDT` are three positions, each
  with its own limit. A coin under a stock exchange or broker, such as `NASDAQ:BTC-USD`, is refused.
- A holding without a price stops orders that add risk in its currency. If its symbol no longer
  exists, `order sell SYMBOL QTY --limit PRICE` closes it at the price you give. If it has another one now, see
  [New symbols](#new-symbols). A price more than twice
  what it cost and its last known price is refused (for closing a short, less than half).
- An order that only reduces a position passes the kill switch, the daily loss limit and
  `max_order_notional`.
- A waiting order that was no larger than your holding when you placed it is an exit. If you hold less
  by the time it fills, it closes what is left and the rest is refused. It never opens a position.
- The daily loss limit counts [today's result](methodology.md#todays-loss) only. A share that fell last
  month does not block a new order, and an old gain does not hide today's loss. Where paper trading
  does not know what a holding was worth when the day began, the loss since you bought counts.
- A `--dry-run` is refused for the same reasons as the real order. It needs a current price too.
- `run`, the desk and the AI server read `[risk]` in the settings file again before each order, so a
  stricter limit there works at once, and a looser one once the file has not been written to for a second.
  If the file cannot be read, or a limit that was in it is gone, only orders that reduce a position pass.
  The `order` command itself does not start with a broken file: repair it, or pass `--config` with a valid one.
- In the desk, `!` halts trading too. The desk says whether you, the file or both did; `!` cannot undo
  a halt from the file.

Risk limits reduce mistakes. They do not prevent losses.

## Semi-auto approval queue (`run --propose`)

Pass `--propose` to `stockwise run` (or `stockwise run --once --propose`) to stage strategy decisions
in a persistent local SQLite queue (`approval_queue.db` beside `paper.db`) instead of filling them
automatically:

```bash
stockwise run sma-cross --symbols INFY.NS --once --propose
stockwise order queue list
stockwise order queue approve prop-1
stockwise order queue reject prop-1
```

- Filter the list with `--status` (`pending`, `approved`, `rejected`, or `expired`), and add a note when
  rejecting with `--reason`.

- Each proposal records the strategy, symbol, side, exact `Decimal` quantity, reference price,
  estimated itemized broker charges (Groww / Zerodha / US / UK), break-even price, pre-trade
  risk-gate verdict, signal rationale, and expiry timestamp (24 hours by default).
- Duplicate identical pending proposals are suppressed until the existing one is approved, rejected,
  or expires. When the strategy asks again on a later bar with another quantity or price, the new
  proposal replaces the earlier one, so that one signal is not bought twice.
- While an approved order waits for its price, the strategy proposes no second one like it.
- An approved order counts as the strategy's own, in `max_drawdown_pct`, `compare` and `report`. One
  that the paper account first refused and you approved again is not in `compare`.
- An approved order fills whole at the fixed slippage, like one you type yourself. The orders that `run`
  sends by itself also pay for their size when it is large next to the traded volume.
- `order queue approve` asks for the current prices of your other holdings before it buys, as
  `order buy` does.
- Proposals rejected by the risk gate cannot be approved.
- Pending proposals appear in the `Queue` tab (`5`) of `stockwise tui` (with `[a]` approve and `[x]`
  reject confirmation prompts), as read-only attention cards in `stockwise dashboard`, and through the
  read-only MCP tool `list_proposed_orders`. MCP never approves or confirms broker orders.
