# Dashboard: design

- **Date:** 22 December 2026
- **Status:** approved by the owner on 23 December 2026. One change since: a new key at each start,
  so bookmarks do not work (see Privacy and safety).
- **Decided by the owner:** the web page comes first, the terminal tab after it.
- **Mockup:** the "Web page" design of the approved mockups. The first version should look like it.

## Why

StockWise computes good answers and leaves people to find them. Today the desk shows a table of
prices; the reader has to work out what changed, which holding did it, whether the paper account is
near a limit, and whether the last backtest was any good. The dashboard answers those questions in
sentences, on one page.

It is for one person looking at their own money on their own computer.

**It works if** someone who opens it can say, within five seconds and without scrolling, how their
money did today and which holding did it.

**It has failed if** it shows a number that is wrong, old or in the wrong currency without saying so,
even once. A missing number is acceptable. A misleading one is not.

## What you see

```text
$ stockwise dashboard
Dashboard: http://127.0.0.1:8788/k/3f9c.../
It only reads, and only this computer can open it. Press Ctrl+C to stop.
```

Your browser opens on one page, in this order:

1. **What changed today, and why?** One sentence: "Down ₹5,096 today. NVDA took off ₹5,683;
   everything else added ₹587." Next to it, one bar for each holding. Open a bar to see the sum
   behind it: 10 shares × −$6.13 = −$61.25, or −₹5,683 at ₹92.78 to the dollar.
2. **What needs my attention?** At most three lines, most urgent first, then "and 2 more". Each has
   the fact, what to compare it with, and its age. Open one for the detail.
3. **Am I within my limits?** Paper account only, marked "Paper money", on a dotted background.
4. **Is my strategy better than holding?** The last backtest against holding and the index.
5. **What can I do next?** Up to three commands to copy.

"Why" means which holding moved the total. StockWise reads no news and does not guess at causes.

## Approaches

| | What it is | For | Against |
|---|---|---|---|
| **A. Web page first (chosen)** | A small server inside `stockwise`, one page | Sentences, charts and detail fit; easy to screenshot | A tenth command, and a page to maintain |
| B. Terminal tab first | A "Today" tab in the desk | Opens at once, works over SSH | Little room for detail and charts |
| C. Both at once | The two together | Nobody waits | Two designs to get right before anyone has used one |

A page like this existed in 0.8.2 and left with the finance app. It had 1,473 lines of JavaScript
doing work the program should do. This one keeps the numbers and the sentences in Rust, so the
terminal tab can use the same ones later.

**Two ways to build the page.** Send data and draw it in the browser, or send finished HTML. We send
finished HTML: the sentences, rounding and escaping stay in one tested place, as in the report page,
and the script shrinks to refresh, copy and keys.

## Rules for every sentence

- The program computes every number. The page only shows it.
- Every insight has four parts: the fact, its number, a comparison, and an age.
- Real holdings and paper money never share a total, a chart or a sentence.
- Rupees and dollars are added only through a current rate, shown with its age. Without one, each
  currency gets its own sentence and its own bars.
- A holding that cannot be counted is named, with the reason. It is never counted as zero.
- "Today" is used only when every counted price was made today, by the date at its own exchange. If all
  come from one earlier day, the sentence names it: "Down ₹5,096 on Friday." If they differ, it says
  "in each market's latest session", and each bar says which day. This happens every Indian morning.
- Coins have no closing price: their change is over 24 hours, and their bar says so.
- The age of a price is counted from when the market made it, not from when StockWise fetched it. A
  price delayed by 15 minutes says 15 minutes.
- Direction is never colour alone: a sign, an arrow and the side of the line say it too.
- Holdings are "as typed in stockwise.toml", because no broker confirms them.
- No advice, and the page says so. Next steps are alerts, tests, fixes and settings. They never tell you to buy or sell.

## What needs attention: the list

Fixed rules, in this order. Inside a group, the largest amount of money comes first.

| Group | Shown when | Compared with |
|---|---|---|
| **Fix** | `stockwise.toml` cannot be read | the last version that could |
| | a symbol is not found | shares left out |
| | a holding has no price, or its price source has not answered for 5 minutes | last price and time |
| | a needed exchange rate is missing or older than 3 days | last rate |
| | no price source answers | time of the last answer |
| **Limit** | paper loss today is 80% or more of its limit | the limit |
| | a paper position is 80% or more of the largest allowed | the limit |
| | the stop switch is on | |
| **Look** | one holding is 40% or more of the total, with at least two holdings | the next largest |
| | a holding moved 3% or more | its market index |
| | a holding is 20% or more below its cost | cost |

If nothing matches, the line reads "Nothing needs you right now", with the time it was checked.
The 80, 40, 3 and 20 are my starting values. They are constants in one place, not settings.

## Limits

- The three limits come from `[risk]` and apply per currency. The panel shows the currency closest to
  a limit and names it.
- "Lost today" uses the engine's new definition: account value now minus its value at the start of
  the UTC day. The panel says "since 05:30" in Indian time. That change is still in review, so this
  line waits for it.
- The percentages come from the same calculation as the risk check that refuses orders, so the page
  and a refusal can never disagree.
- Orders still waiting to fill are listed as waiting. The page never fills them.
- If a paper position has no current price, the panel says what it is waiting for. It does not say
  "Yes".
- With no paper account yet, the panel is one sentence and the command to try one.

## Strategy

`backtest` does not save its result today. It will now also keep the latest one in the data folder:
settings, returns, largest fall, share of the account invested, the luck check if it ran, and three
thinned curves. One file, replaced each time. If saving fails, the backtest still succeeds.

The first sentence depends on the result:

1. No trades: says so, with the engine's reason.
2. Less than 10% of the account invested on average: "Too small to compare: it invested 0.1% of the
   account", and the next step is the same test with a larger size. Otherwise a tiny test looks like
   a bad strategy.
3. Ahead or behind holding, in points, always with the share invested.

Then the luck check: "Probably luck" when PBO is 50% or more, otherwise the plain figure. If it did
not run: "Not checked for luck", with the command.

The panel always gives the date of the test and says it used past prices. It links to the known limits
of backtests. For a test of several symbols it leaves out the largest fall, which the engine
currently overstates.

## Hard states

| State | What the page does |
|---|---|
| First run | Shows the market indices and three ways to start, with the text to paste |
| Loading | Shows names and saved results at once; prices say "getting price" |
| Offline | Keeps the last numbers, says "at 18:42" in the headline, retries |
| Old price | Leaves that holding out of the total and names it |
| Old exchange rate | Splits into two currencies |
| Market closed | Says "closed, last price Tue 15:30". It gives no next opening, because StockWise has no holiday calendar and would be wrong before a holiday. The mockup showed one |
| Symbol not found | Totals without it, with the line to correct |
| A loss | Same calm layout, same size of type, no red page |
| StockWise stopped | The page says so and how to start it again. The old numbers are dimmed |

## Refresh and speed

- The page asks for new content every 5 seconds, and stops while its tab is hidden.
- Prices go through the cache `statusbar` already uses, with one refresh at a time shared by every
  open tab, so three tabs make no extra requests.
- The first page is drawn from files and saved prices, however old, with their age. It does not wait
  for the network. Target: under 200 ms in a release build, measured.
- A refresh keeps the open lines, the keyboard position and the scroll position.
- `stockwise.toml` is read again on each refresh, so a corrected symbol appears by itself.

## Privacy and safety

The page shows someone's holdings, so it is as private as the files it reads (owner-only today).

- Listens on `127.0.0.1` only. No option changes that.
- The address contains a long random key. Without it the server answers 404. This stops other people
  who use the same computer. Each start makes a new key. The first plan kept one key so that bookmarks
  would work; the review showed that a tab left open keeps sending it after StockWise stops, and
  another user's program could then collect it and read the page later.
- The browser is started with a small owner-only file that forwards to the address. Programs running
  on the computer can see how other programs were started, and the key must not appear there.
- Requests must name `127.0.0.1` or `localhost` with the right port, which stops a website that
  points its own name at your computer. Opening the page with the right key is allowed. Every other
  request that comes from another site is refused.
- Only reading is possible. There is no route that changes anything.
- Opening the paper account today creates its file, updates its format and deposits the starting cash.
  The page does none of that. It opens the file read-only, says "no paper account yet" if there is
  none, and asks you to run a paper command if the format is old. A test checks that a visit leaves
  the file unchanged.
- The page loads nothing from outside. The browser is told to block outside files, inline scripts,
  framing and forms, and not to store the page or send its address on.
- The key is never logged. It is printed once, in your own terminal, as part of the address.
- Text from files or feeds is escaped before it reaches the page.

## Sizes, keys and access

- Works from 360 px wide to a large screen; two columns become one below about 820 px. It cannot be
  opened from a phone, because only this computer can reach it.
- Light and dark follow the system. Gain and loss colours passed a colour-blindness check in both.
- `j` and `k` move, `Enter` opens, `r` refreshes, `?` lists the keys. `Tab` works everywhere.
- Screen readers get the sentences first; a refresh is announced only when the headline changes.
- Without JavaScript the page still shows everything and says to reload it.

## Parts

| Part | Where | Notes |
|---|---|---|
| Sentences and rules | `crates/stockwise-engine/src/insights.rs`, new | No files, no network, no clock. Facts in, insights out. The terminal tab uses it later |
| Gathering the facts | `src/cli/dashboard/facts.rs`, new | Reuses `portfolio::report` and the price cache |
| Market time of each price | `src/cli/portfolio.rs`, `src/cli/statusbar.rs`, small additions | Shared files. `run` already maps a symbol to its exchange's clock: move that where both can use it |
| Read-only paper account | `crates/stockwise-engine/src/paper.rs`, a new way to open it | Shared file |
| Server and checks | `src/cli/dashboard/server.rs`, new | `axum`, already used by the MCP server |
| Page | `src/cli/dashboard/page.rs`, `app.css`, `app.js`, new | Script under 120 lines |
| Saved result | `src/cli/report.rs`, a small addition | Shared file |
| Command | `src/cli/mod.rs` | `stockwise dashboard [--port N] [--no-open]`; with `--json` it prints the insights once and exits |

- Shared files are being changed by other work. Each change is agreed with its owner first.
- `getrandom` (for the key) and `axum` become direct dependencies. Both are already built into
  StockWise through other parts. Nothing new is downloaded.
- Default port 8788, because the MCP server uses 8787. If it is taken, the command says so and
  suggests `--port`.
- The old `web/` folder (2,540 lines for the removed app, used by nothing) is deleted.

## Trade ideas, later

`stockwise ideas` is designed separately and will label shares BUY, HOLD, SELL or NO CALL. When it is
finished, its result gets its own section between 2 and 3, using that command's own data and wording.
This page will not rank, label or reword an idea. Until then there is no empty space for it.

## Tests

- One test for each sentence and each rule above, at the limit and just below it.
- One test for each hard state, on the finished page.
- Money: the bars add up to the headline; two currencies are never added without a rate; paper never
  enters a holdings total.
- "Today": Indian morning with US prices from yesterday, a weekend, a holiday in one market, a coin,
  and a delayed price.
- Limits: the panel and the risk check give the same answer exactly at a limit.
- Reading only: the paper file is byte for byte the same after a visit, and is not created.
- Safety: wrong key, wrong host name, request from another site, opening through the forwarding file, a method other than reading, and a
  symbol containing HTML.
- By eye: the real page next to the mockup at three widths in light and dark, and the first page timed.

## Not in the first version

Placing orders, changing settings, creating alerts from the page, access from other devices, more
than the latest backtest, news, value over time, and the terminal tab.

## Order of work

1. Insights module with its tests.
2. Facts, then `--json`.
3. Server with its safety tests.
4. Page and hard states.
5. Saved backtest result and its panel.
6. Compare with the mockup, time it, record the GIF for the README.

It starts from `integrate/road-1`. Steps 1 to 4 can begin at once; only the "Lost today" line needs the
daily-loss change to be merged first.
