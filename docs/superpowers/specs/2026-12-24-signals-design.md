# Signals: design

- **Date:** 24 December 2026
- **Status:** proposed, waiting for the owner's approval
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

One share. The numbers are real: `sma-cross` on Infosys, 24 December 2026.

```text
$ stockwise signal check sma-cross --symbols INFY.NS

INFY.NS   OUT   your rule sold on 24 Dec 2026
  Rule       : sma-cross fast=10 slow=30, on daily prices up to 24 Dec 2026
  Record     : with the whole account in this share, after costs
               Your rule        3.4%
               Holding it     -16.1%
               Nifty 50        39.8%
  Trades     : 18 closed, 9 at a profit. Too few to judge (needs 20)
  Timing     : no proof that it beats holding (score 69, needs 95)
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
| NO DATA | No price for the last trading day, or too little history. The reason follows |

The list is sorted ENTER, EXIT, HOLD, OUT, NO DATA, then by the order in which the shares were given. **Never by the best record**: that would turn
luck into a ranking.

## Commands

| Command | What it does |
|---|---|
| `signal check <STRATEGY>` | The view above. `--symbols`, `--group NAME` (from `stockwise.toml`) or `--file LIST` (one symbol a line), `--from`, `--no-log` |
| `signal list` | Saved signals, newest first. By default only ENTER and EXIT; `--all` shows every check. `--symbols` and `--strategy` narrow it |
| `signal score` | How the saved signals turned out. `--strategy` narrows it |

All take `--json` and `--csv`. The strategy has to be named: there is no default rule. One share prints the card, more print the table.

## How a signal is made

1. Load daily bars as `backtest` does: 5 years by default, only finished days, updated first. When Yahoo has no
   official close yet, use its last price as `backtest` does, and say so.
2. Replay the rule on that one share with the existing engine: next-open fills, charges, dividends, volume limit.
   No second set of rules.
3. Read the end of the replay. A waiting order to buy is ENTER, a waiting order to sell is EXIT. Otherwise an open position is HOLD and none is OUT.
   An exit that takes several days because of the volume limit stays EXIT.

**The whole account goes into the share.** A 25% position cannot be compared fairly with holding 100%. So the size
in the strategy file, and the position and order limits in `[risk]`, are not used here; the output says so. The 5% cash reserve stays. `backtest`, `run` and
`order` keep their limits. A signal places no order.

**What is compared:** holding the same share with the same money, dates and costs, and the market index, as in `backtest`.

**When we say "too few":** under 20 closed trades. The timing score is the one `backtest` prints today.

Not accepted: basket files (`rebalance`), because they compare shares with each other, and minute bars. Both get a clear
error.

## The signal log

A new SQLite file, `signals.db`, beside `paper.db`, readable only by the user.

- **Every check is saved**, also HOLD and OUT, so that days without a check are visible and signals can be compared with ordinary days.
- One entry for each rule, share and trading day. The first one stays. A second check on the same day changes nothing; when it
  gives another answer because a price was corrected, StockWise says so.
- **StockWise has no command that changes or deletes an entry.** The file is on the user's disk, so they can; the docs say this.
- **Nothing is filled in afterwards.** A signal that nobody checked on its day is not added later.
- An entry holds: the time it was made, the trading day, share, currency, signal, close, whether that close was official, the rule's name
  and full settings, a hash of the settings, and the StockWise version.
- The hash covers what decides a signal: the kind, its numbers, conditions and stops. Name and size are left out. A changed rule
  gets a record of its own.

## The score

```text
$ stockwise signal score --strategy sma-cross

sma-cross fast=10 slow=30, checked on 61 days for 7 shares      (example numbers)

  20 trading days later        COUNT   AVERAGE   AGAINST THE INDEX
  After ENTER                     34      0.9%   -0.4 points, ahead 15 of 34 times
  After EXIT                      31      1.2%   -0.1 points
  Any day you checked            427      1.1%   -0.2 points
  Still waiting                   12
  ENTER did no better than an ordinary day.
```

- **The clock starts at the first market open after the signal was saved**, not at the signal's own price. A late check cannot use a
  price that was already gone.
- It ends at the close of the 20th trading day. ENTER pays the costs of buying and selling. EXIT and ordinary days show what
  the share did, without costs. Dividends count.
- The index is the one `backtest` uses, over the same days.
- "Any day you checked" is the control group. A rule is useful only if ENTER days did better than those.
- Prices for both ends come from today's adjusted history, so a later split does not break a score. The saved close is only shown.
- Under 30 finished signals the last line says "too few to judge". Signals close together overlap; the docs say that this makes
  the count look stronger than it is.
- A share that no longer has prices is listed as "no price since", counted, and never dropped silently.

## Approaches

| | What it is | For | Against |
|---|---|---|---|
| **A. Replay each share (chosen)** | The backtest engine, then read its last state | Same answer as `backtest`, stops included; gives signal and record at once | Slower than a formula |
| B. Test the conditions on the last day only | Uses the indicator code from alerts | Very fast | Does not know whether the rule already bought, nor its stops. Can contradict `backtest` |
| C. Let `run` write signals | Add output to the forward test | Signals are made on time | Must be on at every close; no record for each share |

**For the log:** SQLite instead of a text file. It keeps one entry a day by itself and is safe when two checks run at once.

**Speed**, measured on 24 December with today's `backtest` on 12 shares: about 5 seconds a share for the first download, 1.3 seconds
after that. So 50 shares take about 5 minutes once, then about a minute. Shares load one after another, with progress on stderr,
at most 100 in one check.

## Words and law

- StockWise says ENTER, HOLD, EXIT and OUT, always as "your rule". It never says "buy this", and gives no price target, rating or accuracy
  percentage. This keeps the rule in `AGENTS.md`: signals are output of rules the user chose.
- This wording is honest. It is not proven protection under SEBI's research analyst rules. **A lawyer should confirm it before StockWise is
  promoted with this feature.** The owner decides.
- Index lists such as the Nifty 50 are not shipped: they go out of date, and their use may need a licence. The user pastes a list into a group or a file.

## Tests

- **No look at the future.** For many days in a price history, the signal made with bars up to that day equals what the full replay did next.
- `signal check` and the replay give the same return and trades for the same settings.
- Every signal state, a stop, an exit over several days, a suspended share, a missing price, an unofficial close.
- Checking twice keeps the first entry. Two checks at once keep one. No code path updates or deletes one.
- Score: a late check, a split, a dividend, a share without prices, fewer than 30 signals.
- All offline, with a local imitation of the price source.

## Order of work

Each step is a pull request that is useful alone.

1. `signal check` for one share and for lists, without the log.
2. The log, `signal list`, and saving by default.
3. `signal score`.

**Later, not in this design:** a line on the dashboard, a read-only tool for AI apps, messages through the alert targets, and `run` writing to
the log.

**Left out on purpose:** a default rule, a ranking of shares, search for good settings, company figures, news, short selling and baskets.
