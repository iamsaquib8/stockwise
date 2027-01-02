# Desk workspaces: design

- **Date:** 2 January 2027. **Status:** layout and keys chosen by the owner the same day, for
  [issue 733](https://github.com/iamsaquib8/stockwise/issues/733).
- **Why:** the desk shows one thing at a time. Whoever looks at a share wants its chart, its order book, what the paper account
  holds of it and what the last test said, without leaving the list.
- **It has failed if** a number on the desk differs from the one of the command, if a paper order can be taken for a real one
  at any width, or if an empty place is filled with an invented number.

## What exists, and what is missing

| Part of the issue | On `main` today | Missing |
|---|---|---|
| Create, rename, delete, move lists; add and remove symbols | Yes: `stockwise watchlist`, `w` on the desk, AI apps, one `watchlists.json` with a lock | `watchlist show` |
| Two lists side by side | No | All |
| Automatic lists | "holdings" (only shares that no list has), the broker's holdings, "Looked up" | All holdings, paper positions, signals, screens |
| Notes on a symbol | No | All |
| Chart, book, paper | Full-screen tabs `2`, `3`, `4` | Panes beside the list, zoom |
| Approval queue | Tab `5`. The issue does not name it | It keeps its tab |
| Palette, help, themes, `NO_COLOR`, privacy | No | All |
| F&O | Nothing | A tab that says so |
| Mutual funds | Nothing on `main`. Prices are in review in #719, for the `personal` build | As above |
| IPO | `ipo` command in the `personal` build only | The tab names that command in that build |
| Dashboard | Today, Holdings, Screens. Paper is in review in #729 | Markets, lists, facts of a symbol |

## The desk

Wide, from 120 columns:

```text
 StockWise │ 1 Overview [2 Desk] 3 Portfolio 4 Crypto 5 Queue │ All IN US ₿ │ PAPER ORDERS │ 12:00:05Z
┌ > India [1/4] ────────────────┐┌ Chart · AAA.NS · 1D ───────────────────────────────────────────────┐
│ SYMBOL    STATE     LAST  CHG%││ 120.00        ╷   ▲                                                │
│▸AAA.NS    ● live  118.20 +1.2%││ 110.00   ╷  █ █ ╷ █                                                │
│ BBB.NS    ● live   40.10 -0.4%││ 100.00 █ █  █   █                                                  │
│ CCC.NS    ◌ 12s   910.00 +0.8%│├ Signal ─────────────┬ Book ─────────────────┬ Paper & risk ────────┤
│                               ││ sma-cross: HOLD     │ no depth: free share  │ 10 held, cost 101.00 │
│                               ││ test -2.1%, held +8%│ feeds have none       │ breakeven 101.62     │
│                               ││ note: wait for 120  │                       │ 14% of 25% allowed   │
└───────────────────────────────┘└─────────────────────┴───────────────────────┴──────────────────────┘
 Ctrl-K commands  ? help │ Tab pane  z zoom │ [ ] list  w manage  W split │ o order  ! halt  q quit
```

- **Normal, 100 to 119 columns:** list, chart, and one place below the chart for Signal, Book or Paper. The one that had the
  focus last is shown.
- **Narrow, below 100 columns or 24 rows:** one pane on the whole screen, as today. `Tab` goes to the next.
- **The badge** `PAPER ORDERS` or `HALTED` has the highest rank of the top bar: everything else goes before it.
- **Two lists (`W`):** side by side from 100 columns, each with its own cursor and order. Below that the one with the focus is
  shown and its title says that there is another. Beside the chart both share the place of the list, one above the other:
  side by side each would have 22 to 30 columns, too few for a price and its state. `z` on a list shows both side by side
  on the whole screen.
- All panes follow the cursor of the list that has the focus. Nothing is fetched for a pane that is not on the screen.

## Keys

"Changes" marks what a user of 0.9.0 has to learn again.

| Key | Today | Then | |
|---|---|---|---|
| `1` … `5` | Watch, Chart, Book, Exec, Queue | The visible tabs. Until the tabs of step c exist, `2` `3` `4` are the desk with that pane zoomed | changes in step c |
| `[` `]` | Previous, next tab | Previous, next list | changes in step b |
| `Tab`, `Shift+Tab` | Next, previous list | Next, previous pane | changes in step b |
| `←` `→` | Nothing | Previous, next tab | |
| `H` `J` `K` `L` | `J` and `K` nothing | The pane to the left, below, above, to the right | |
| `h` `l` | Nothing | Nothing | |
| `j` `k`, `↑` `↓` | Move | Same. On Queue they move there | |
| `g` `G` | Nothing | First, last row | |
| `/` | Find a share | Same. A share that is in no list is looked up | |
| `w` | Manage lists | Same | |
| `W` | As `w` | Two lists side by side, or one | |
| `d` | Nothing | Take the symbol out of its list, after a question | |
| `s`, `S` | Sort | Sort | |
| `n` | Nothing | A note on the symbol | |
| `b` | Nothing | Paper ticket to buy | |
| `o` | Paper ticket | Same. `Tab`, arrows and the side as today | |
| `a` | Holdings or paper; on the chart whose trades; on Queue approve | Same, by the pane with the focus | |
| `x` | On Queue reject | Same | |
| `m` | Marks on the chart | Same | |
| `M` | As `m` | Market: all, India, US, coins | |
| `z`, `=` | Nothing | Zoom the pane, usual sizes | |
| `<` `>`, `-` `+` | Nothing | Width of the list, height of the panes below the chart | |
| `p` | Nothing | Privacy: hide amounts and quantities | |
| `T` | Nothing | Theme | |
| `Esc` | Nothing | Leaves the zoom | |
| `:`, `Ctrl+K` | Nothing | Commands | |
| `?` | Nothing | Help | |
| `!`, `r`, `q`, `Ctrl+C` | Halt, refresh, quit | Same | |

Three keys of the issue do not work as written:

- `Ctrl+h` and `Ctrl+j` are Backspace and Enter in most terminals, and `Ctrl+k` is the palette. So panes get capitals only.
- `H` is asked for twice, for a pane and for privacy. Privacy is `p`.
- `s` sorts today and would open a ticket to sell. Who sorts from habit should not get an order form, so it stays and a sale
  starts with `o`.

## Two lists and automatic lists

The list with the focus stays in the fields that the desk has (`active_group`, `selected_row`, `sort`), and the other one is
kept beside them as a group, a symbol and an order. Changing the side swaps them. So search, tickets and the chart need no second
way. The other list keeps its symbol, not its row: a new price can move the row.

| Automatic list | From | Says |
|---|---|---|
| Holdings | Typed and imported holdings, all of them | |
| Paper | Open positions of the paper account | |
| Signals | The newest saved answer for each rule and share, when it is ENTER, HOLD or EXIT and at most 7 days old | The rule, the answer and its day |
| Screen | What the newest saved screen chose | The rule and the day |
| Looked up | What was looked up since the desk was opened | |

They can only be read: `w` and `d` say so. One without symbols is not shown, unless it is on the screen when it becomes empty.
Holdings and Paper always show their own quantities, whatever `a` chose for the other lists, so the two can stand side by side. They are never written to `watchlists.json`.
Saved answers are old facts, so their day is on the screen and nothing calls them advice.

## Notes

One note for each symbol, up to 200 characters, in `watchlists.json`. `stockwise watchlist note` and the desk change it.
A file with notes has format 2, so that an older StockWise refuses it instead of losing them. **AI apps do not get the notes:** they
are private thoughts, and the watchlist tools leave them out.

## What is saved, and where

| What | Where |
|---|---|
| Lists and notes | `watchlists.json`, as now |
| Sizes of panes, zoom, last tab, hidden tabs, market, theme, privacy | `desk.json` in the data folder. A damaged file is told and the usual look is used |
| Nothing | `stockwise.toml`. It may have `theme` and `hidden_tabs` as a start, and StockWise never writes it |

Privacy is remembered, because a desk that was closed hidden must not open with amounts. F&O, MF and IPO are hidden until the
user shows them, as the sketch of the issue has it. The mouse is left out: a program that takes it stops the terminal from
selecting text.

## Approaches

| | For | Against |
|---|---|---|
| **A. Keep the state of the desk, split drawing into panes that take an area (chosen)** | The tested drawing of chart, book and paper stays. Small steps | The panes read one large state |
| B. Each pane a component with its own state and keys | Clean for many kinds of panes | Rewrites 7,000 tested lines before a user sees anything |
| C. A library for panes and docking | Less to write | A dependency for four panes, and no control of what goes first in narrow windows |

The owner also chose the list on the left, at full height, over a list on top with all its columns, and the keys of the issue over
keeping `Tab` for lists and `[` `]` for tabs.

## Order of the pull requests

1. **a1** this design and two lists side by side. **a2** automatic lists. **a3** notes, `watchlist show`, `d`. Closes phase 1.
2. **b1** panes, zoom, `Tab`, `[` `]`. **b2** bars, help, palette. **b3** sizes, `desk.json`. Closes phase 2.
3. **c1** tabs, hidden tabs, Overview, Portfolio, Crypto. **c2** market, privacy. **c3** themes, `NO_COLOR`. Closes phase 3.
4. **d1** one place for the facts of a symbol, and the Signal pane in full. **d2** the dashboard, after #729 and #731. Closes phase 4.

Each updates the README, `docs/commands.md` and `changelog.d/`.

## What other parts have to bring first

The desk shows these only when their own issue is done, and says so until then.

| Place on the desk | Issue |
|---|---|
| F&O | [#734](https://github.com/iamsaquib8/stockwise/issues/734) futures and option chains from a connected broker |
| Book of Indian shares | [#735](https://github.com/iamsaquib8/stockwise/issues/735) |
| Mutual funds | [#707](https://github.com/iamsaquib8/stockwise/issues/707) newest NAV, [#736](https://github.com/iamsaquib8/stockwise/issues/736) past NAVs |
| IPO | [#737](https://github.com/iamsaquib8/stockwise/issues/737) a source beside the import |
| What needs attention | [#738](https://github.com/iamsaquib8/stockwise/issues/738) coming corporate actions |
| Signal: last test | [#739](https://github.com/iamsaquib8/stockwise/issues/739) |
| Paper: breakeven | [#740](https://github.com/iamsaquib8/stockwise/issues/740) |

## Checks

Tests first, offline, on the drawn screen at 80, 100, 120 and 160 columns: the badge is there, no amount is cut in the middle, and
each key does what the table says. Then the real desk in a terminal, with a temporary home folder and made-up data.
