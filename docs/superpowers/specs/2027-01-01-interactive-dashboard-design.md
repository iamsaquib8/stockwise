# Interactive dashboard: design

- **Date:** 1 January 2027
- **Status:** approved by the owner on 1 January 2027, from a clickable mock-up with made-up data.
- **Builds on:** [Dashboard](2026-12-22-dashboard-design.md). Its rules for sentences, privacy and hard states stay.

## Why

The dashboard says how the day went. The next question ("why this share, and what did I do with it?") needs another command.
Now the page answers it with a click. It stays a page to read: no order, no setting and no file is changed from it. Where
something has to be done, it shows the command to copy.

**It has failed if** it shows another number than the command, or if it gets a second way to do something.

## Views

Each view begins with a sentence that answers its question.

| View | What is on it | Step |
|---|---|---|
| Today | As before. Bars and attention lines lead to the share | 1 |
| A share | Price over time with the user's trades, average cost, 200-day average, dividends, splits and signals | 1 |
| Holdings | A plain list first. Then sorting, search, groups, weights, and the same money in the index | 1, 2 |
| Paper | Each strategy against its index, its trades with their reasons, and how far it is from its backtest | 3 |
| Backtests | The list, two side by side, months as a heat map. The lines about luck and holding always stand on top | 4 |
| Signals, calendar | What the rules say, how it turned out, and when markets are closed | 5 |
| What if, screens | Sums on past prices that are only calculated, and the results of `stockwise screen` | 6 |

## Approaches

| | For | Against |
|---|---|---|
| **A. The server sends finished HTML for each view (chosen)** | Numbers, sentences and escaping stay in one tested place. Works without JavaScript | A click asks the server, which is on the same computer |
| B. The server sends data, the browser draws | Smoother | A second place that rounds and words numbers. The page of 0.8.2 had 1,473 lines of it |

## Decisions

- **Addresses have numbers.** `share?n=3`, and never the symbol: browsers keep addresses, and some send their history to
  other computers. The numbers are those of one run. An address is read into numbers and known words, and everything
  else is "not found". Nothing from an address reaches a file path.
- **Every view has the protection of the first page:** key, name of the computer, GET only, same content policy. Another
  website can open only the first page, as before.
- **Older prices** come from the vault at once and then from the price source. Those stay in memory, because looking at a page
  must not change a file. Trades are drawn only when the splits are known, as on the desk.
- **The chart is drawn by the server,** with places in percent of the width, so the text keeps its size in a small window. The
  table below it has the same numbers, and the script reads the chart from that table.
- **Hiding amounts** works on marked text. The browser remembers it and sets it before anything is drawn.
  A height beside an axis of prices is an amount too: the cost line goes away, trades stand on the line of closes, and the axis
  never depends on what was paid. On Holdings the chart of the value goes away as a whole, because its steps show when how much
  was put in. An order by amounts is replaced by the order by part, and a test compares the page of two people with the same parts.
- **Numbers that no command had** get one first. The value on each day is in `holdings returns --daily`, and the page draws the same.
- **Paper strategies** have the numbers of `report` next to the index, of `compare` next to the backtest, and of `order trades`.
  The page calls the same functions, and `report --json --daily` has the value on each day. `compare` saves the prices it loads;
  the page looks at the saved ones and keeps in memory what is missing. A test compares the two answers.
- **Order, group and line of the list** are in its address as known words and numbers. What is typed into its search stays in the
  page, because it can be the name of a share.
- **A largest share of real holdings** will be a line on the page that is forgotten when it closes, not a setting.
- **Each new backtest keeps a small curve,** so that older ones can be opened too: one file in `tested-curves/` for each line of
  `tested.jsonl`, with its return, holding and the index on up to about 200 days and the return by month. Its name is worked out
  from the line, so nothing in an address or in the list can name a file. Without the file the page shows the numbers and the command.
  Those of a grid keep none and are one line, because a list of its best settings would only show luck.
- **Two backtests side by side** have the same scale, in days and in percent. When their symbols or days differ, the page says that their
  returns do not tell which rules did better.
- **Notes on real shares** are left out. The page shows those on paper orders.

## Checks

Tests for each address, for what is hidden, for escaping and for splits. `cargo test --bin stockwise dashboard::made_up --
--ignored --nocapture` serves the page with made-up shares, to look at it without the network.
