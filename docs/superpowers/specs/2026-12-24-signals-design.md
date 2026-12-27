# Signals: design

- **Date:** 24 December 2026
- **Status:** approved by the owner on 24 December 2026
- **Decided by the owner:** buy, hold and sell come from tested rules with a permanent record, not from
  StockWise's own opinion.
- **Based on:** [competitor research](../research/2026-12-24-competitors.md), points 1, 2 and 5.

## Why

People want to know "buy, hold or sell?". Rating tools answer without showing whether their answers were any
good. In 0.8.2 StockWise did the same: a user followed `picks` and lost money.

StockWise can answer a better question: **what does the rule you chose say about this share today, and how good
has that rule been on it?**

It is for one person who has a rule, or tries a built-in one, and a list of US or Indian shares.

**It works if** someone sees within ten seconds what their rule says for each share, and whether it has beaten
holding.

**It has failed if** a signal looks better than it was: costs left out, a losing signal missing, or a signal
changed afterwards.

## What you see

One share. The numbers are real: `sma-cross` on Infosys, from today's `backtest` on 24 December 2026. It tests four
years of the five it downloads; the finished command will test all five.

```text
$ stockwise signal check sma-cross --symbols INFY.NS

INFY.NS   OUT   your rule sold on 24 Dec 2026
  Rule       : sma-cross fast=10 slow=30, on daily prices up to 24 Dec 2026
  Record     : 22 Dec 2022 to 24 Dec 2026, whole account in this share, after costs
               Your rule        3.4%
               Holding it     -16.1%
               Nifty 50        39.8%
  Trades     : 18 closed, 9 at a profit. Too few to judge (needs 20)
  Timing     : no proof that it beats holding the same average amount
               (score 69, needs 95)
  Saved      : in your signal log
  Output of a rule you chose. Not advice.
```

A list. The summary comes first, because in any long list some shares look good by luck:

```text
$ stockwise signal check sma-cross --group india

Your rule beat holding on 2 of 7 shares. Middle result: 5 points behind holding.

  SHARE        SIGNAL  SINCE    RULE    HOLDING  TRADES
  TCS.NS       HOLD    2 Dec    13.1%   -10.5%   14, too few
  LT.NS        HOLD    4 Nov    -0.3%   102.0%   20
  INFY.NS      OUT     24 Dec    3.4%   -16.1%   18, too few
  ...
  These shares are on your list today. Shares that failed and left the market are missing,
  so the records look better than they were.
```

| Signal | Meaning |
|---|---|
| ENTER | The rule gave a buy signal on the last finished day. It would buy at the next open |
| HOLD | The rule bought earlier and has not sold. **This is not a signal to buy now** |
| EXIT | The rule gave a sell signal on the last finished day. It would sell at the next open |
| OUT | The rule holds nothing and waits |
| NO ANSWER | StockWise cannot tell. The reason follows, such as "no price for 23 Dec" |

The list is sorted ENTER, EXIT, HOLD, OUT, NO ANSWER, then by the order in which the shares were given.
**Never by the best record**: that would turn luck into a ranking.

## Commands

| Command | What it does |
|---|---|
| `signal check <STRATEGY>` | The view above. `--symbols`, `--group NAME` (from `stockwise.toml`) or `--file LIST` (one symbol a line), `--from`, `--no-log` |
| `signal list` | Saved signals, newest first. By default only ENTER and EXIT; `--all` shows every check. `--symbols` and `--strategy` narrow it |
| `signal score` | How the saved signals turned out. `--strategy` narrows it |

All take `--json` and `--csv`. The strategy has to be named: there is no default rule. One share prints the card,
more print the table.

## How a signal is made

1. **Load daily bars** with the loader of `backtest`: finished days only, updated first. When Yahoo has no
   official close yet, use its last price as `backtest` does, and say so.
2. **Replay the rule on that one share** with the existing engine: next-open fills, charges, dividends, volume
   limit. No second set of rules.
3. **Read the end of the replay.** A waiting order to buy is ENTER, a waiting order to sell is EXIT. Otherwise
   an open position is HOLD, and none is OUT. An exit that takes several days because of the volume limit stays
   EXIT. When the engine refused an order of the last day, the answer is NO ANSWER with the reason, not OUT.

**The same period for every share.** The record covers the last 5 years, plus earlier bars to get the indicators
ready. This differs from `backtest`, which uses whatever is saved, so its period can differ from share to share.
A share with less history shows its own start date and is left out of "beat holding on 2 of 7"; the line says how
many were left out.

**The whole account goes into the share.** A 25% position cannot be compared fairly with holding 100%.

- The size in the strategy file is not used, and nothing in `[risk]` is: no order or position limit, no daily loss
  limit, no kill switch. Those protect an account. With them, an armed kill switch would make every share read OUT.
  The output says so. `backtest`, `run` and `order` keep all their limits, and a signal places no order.
- The account is 100,000 in the share's currency, or 100 times the share's highest price in the period if that is
  more. So whole shares fit well, and a share that costs 150,000 can be tested.
- The engine's 5% cash reserve stays.

**What is compared:** holding the same share with the same money, dates and costs, and the market index, as in
`backtest`.

**When we say "too few":** under 20 closed trades. The timing score and its sentence are those of `backtest`.

**Old prices give no signal.** The last trading day is the newest finished day among the index and the shares of
the same market in this check. So a holiday is not a missing price. A share whose last bar is older gets NO ANSWER.
So does every share when prices could not be updated, or when the newest day is more than 5 days old. `backtest`
goes on with saved bars and a warning; here that could turn last week's ENTER into today's.

Not accepted: basket files (`rebalance`), because they compare shares with each other, and minute bars. Both get
a clear error.

## The signal log

A new SQLite file, `signals.db`, beside `paper.db`, readable only by the user.

- **Every answer is saved**, also HOLD and OUT, so that ENTER days can be compared with other days.
- One entry for each rule, share and trading day. The first one stays. A second check on the same day changes
  nothing; when it gives another answer because a price was corrected, StockWise says so.
- **Two things are not saved.** NO ANSWER is not, so it never takes the place of a real signal later that day. A
  check with `--from` is not either, because another period can change the signal; the output says so.
- **StockWise has no command that changes or deletes an entry.** The file is on the user's disk, so they can; the
  docs say this.
- **Nothing is filled in afterwards.** A signal that nobody checked on its day is not added later.
- An entry holds: the time it was made, the trading day, share, currency, signal, close, whether that close was
  official, the rule's name and full settings, a hash of the settings, and the StockWise version.
- The hash covers what decides a signal: the kind, its numbers, conditions and stops. Name and size are left out.
  A changed rule gets a record of its own.

## The score

```text
$ stockwise signal score --strategy sma-cross

sma-cross fast=10 slow=30, checked on 240 days for 40 shares      (made-up numbers)

  20 trading days later        COUNT   AVERAGE   AGAINST THE INDEX
  After ENTER                    160      1.3%   +0.1 points, ahead 78 of 160 times
  After EXIT                     158      0.9%   -0.3 points
  All days except ENTER        8,640      1.1%   -0.1 points
  Still waiting                  800
  ENTER did 0.2 points better than other days. Buying and selling costs 0.4 points,
  so it was not worth trading.
```

- **The clock starts at the first market open after the signal was saved**, not at the signal's own price. A late
  check cannot use a price that was already gone.
- It ends at the close of the 20th trading day. Signals that have not got there are counted as waiting and appear
  in no average.
- All rows are before costs, so they can be compared. Dividends count. The index is the one `backtest` uses, over
  the same days.
- **The control group is every finished check that was not ENTER.** A rule is useful only if ENTER days did better.
- **The verdict** takes the two "against the index" averages. Their difference has to be more than the cost of buying
  and selling, with the account size from above. When ENTER passes, the line
  adds "this can still be luck".
- Under 30 finished ENTER signals, the verdict is "too few to judge". Signals close together overlap; the docs say that
  this makes the count look stronger than it is.
- Prices for both ends come from today's adjusted history, so a later split does not break a score. The saved close is
  only shown.
- A share that no longer has prices is listed as "no price since", counted, and never dropped silently.

### Built differently

Added on 27 December 2026 with the pull request for `signal score`. The first two points change what was
approved above. The maintainer accepted both on 27 December 2026.

- **Ordinary days instead of saved checks.** The control group above is every saved check that was not ENTER, of all
  shares together. Built: all days of the same share since its first check on which no ENTER began, and each share weighs
  as much as it has finished ENTER signals. Two reasons. Someone who checks only now and then would have almost nothing to compare
  with. And when a rule gives more ENTER signals on a share that always rises, a mix of all shares makes it look good
  although it adds nothing.
- **At least 10 different days.** A verdict needs 30 finished ENTER signals, as above, and they must have begun on 10
  different days. Signals of one day share the same news, so 40 of them can be one event.
- **A suspended share.** The 20 trading days are those of the index. When the share did not trade on the last one, its
  next price ends the period, so that a fall after a suspension is not left out.
- **An unofficial close** does not finish a signal. It waits for the official one.
- **The log also saves the source of the price.**

## Approaches

| | What it is | For | Against |
|---|---|---|---|
| **A. Replay each share (chosen)** | The backtest engine, then read its last state | The rules and fills of `backtest`, stops included; signal and record at once | Slower than a formula |
| B. Test the conditions on the last day only | Uses the indicator code from alerts | Very fast | Does not know whether the rule already bought, nor its stops. Can contradict `backtest` |
| C. Let `run` write signals | Add output to the forward test | Signals are made on time | Must be on at every close; no record for each share |

**For the log:** SQLite instead of a text file. It keeps one entry a day by itself and is safe when two checks run at once.

**Speed**, measured on 24 December with today's `backtest` on 12 shares: about 5 seconds a share for the first
download, 1.3 seconds after that. So 50 shares take about 5 minutes once, then about a minute. Shares load one
after another, with progress on stderr, at most 100 in one check.

## Words and law

- StockWise says ENTER, HOLD, EXIT and OUT, always as "your rule". It never says "buy this", and gives no price
  target, rating or accuracy percentage. This keeps the rule in `AGENTS.md`: signals are output of rules the user
  chose.
- This wording is honest. It is not proven protection under SEBI's research analyst rules. **A lawyer should confirm it before StockWise is
  promoted with this feature.** The owner decides.
- Index lists such as the Nifty 50 are not shipped: they go out of date, and their use may need a licence. The user pastes a list into a group or a file.

## Tests

- **No look at the future.** For many days in a price history, the signal made with bars up to that day equals what the full replay did next.
- `signal check` and the engine's replay give the same return and trades for the same settings.
- Every signal state, a stop, an exit over several days, a refused order, a very expensive share, an unofficial close.
- An armed kill switch changes no signal. A holiday, a suspended share and a failed update give the right answer.
- Checking twice keeps the first entry. Two checks at once keep one. No code path updates or deletes one.
- Score: a late check, a split, a dividend, a share without prices, waiting signals, fewer than 30 signals.
- All offline, with a local imitation of the price source.

## Order of work

Each step is a pull request that is useful alone.

1. `signal check` for one share and for lists, without the log.
2. The log, `signal list`, and saving by default.
3. `signal score`.

**Later, not in this design:** a line on the dashboard, a read-only tool for AI apps, messages through the alert targets, and `run` writing to
the log.

**Left out on purpose:** a default rule, a ranking of shares, search for good settings, company figures, news, short selling and baskets.
