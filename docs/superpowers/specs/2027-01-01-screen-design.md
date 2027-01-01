# Screens: design

- **Date:** 1 January 2027. **Status:** approved by the owner the same day, for [issue 682](https://github.com/iamsaquib8/stockwise/issues/682).
- **Widened the same day:** for every kind of share and fund, not only small and mid-size growth shares.
- **Why:** someone with a list of shares, ETFs, indices or coins wants to know which ones fit their own rule today, and
  whether choosing that way was ever better than holding the whole list.
- **It has failed if** a screen looks better than it was: failed shares not mentioned, a figure used before it was
  published, a missing figure counted as good, charges left out.

## One file for screening, testing and paper

A basket (`kind = "rebalance"`) already has conditions, a ranking and a number of shares, and `backtest` and `run` already let it
choose again each week or month. So a screen needs no new kind of file. `screen check` shows what a basket file would choose today, and
why. What you screen is then what you test and run.

```toml
name = "small_growth"
kind = "rebalance"
every = "month"
min_turnover = { INR = "50000000" }                 # new, step 1: a day
hold_if = ["close > sma(200)",
           "return(126) > return(126) of ^NSEI",    # stronger than the index
           "revenue_growth > 0.15"]                 # new, step 2
rank_by = "return(126)"                             # or "score", new, step 3
top = 10
keep = 20                                           # new, step 1: sell only below place 20
```

```text
$ stockwise screen check small_growth.toml --file my-list.txt      (made-up numbers)

10 of 240 shares chosen, 31 passed, 6 have no answer. Since 1 Dec: 3 new, 2 gone.
  PLACE  SYMBOL   RANK  DAYS TO SELL  WHY
      1  AAA.NS   0.62  0.4           passed all 4
     14  BBB.NS   0.31  2.5           stays: chosen before, and above place 20
      -  CCC.NS   -     -             out: close 88.10 is not above sma(200) 91.40
      -  DDD.NS   -     -             no answer: revenue_growth is missing
      -  EEE.NS   -     -             does not apply: a fund has no revenue
```

**Missing and "does not apply" are two things.** A share without a figure it should have has no answer. A fund, index or coin has no
company figures at all. Neither is chosen, and neither counts as failed. Yahoo names the kind of a symbol, but not always rightly: it calls the
Indian ETF `NIFTYBEES.NS` a share. Such a fund has no answer until the user's CSV file says that it is a fund.

Like `signal`, there are `screen check`, `screen list` and `screen score`, with `--json` and `--csv`. `--out` writes the chosen shares
for `--file`.

## Ready-made screens

Example files to copy and change, without a promise. Size is one condition like any other, to set or leave out. With 0.9.0 we ran
each price screen below as a basket: the trend one on ETFs, indices and coins, the others on US shares. The rule language has all they need.

| Ships with step 1: prices only | Later, and what is missing |
|---|---|
| Momentum: `return(126)` | Dividends, step 2: payments of the last year by price. We load them, but rules cannot name them |
| Close to the yearly high, and a large fall from it: `close / highest(252)` | Growth, step 2: needs revenue and earnings |
| Low swings: `-atr(20) / close` | Quality, step 2: needs return on equity and debt |
| Unusual volume: `volume / avg_volume(20)[1]`. For looking, as a monthly test sees one day a month | Value, step 2: needs earnings and equity by size |
| Trend for ETFs: `close > sma(200)` | Not planned: analysts' estimates and news, as we know no free source with dates; insider trades, which EDGAR has in another form |

## Several lists and markets

- **Lists:** `--file` and `--group` can be given several times, or `--symbols`. Each list is screened, ranked and saved apart.
- **Your holdings:** `--holdings` answers "which of my shares no longer meet my rule?". It shows conditions only, without `top`. It is
  never saved, in no log, not on the dashboard and not in MCP, and `--out` is refused. It is not advice to sell.
- **Two markets in one list:** one table for each currency, each with its own places and `top`, because a basket has one currency too. A
  condition that compares money with a plain number, such as `close > 100`, is refused for such a list. For turnover there is
  `min_turnover = { INR = "50000000", USD = "5000000" }`. Ratios such as `return(126)` need nothing. An index has no turnover, so there the limit does not apply.

## The three questions

**1. Where do company figures come from?** Checked on 1 January 2027.

| Source | Found | Decision |
|---|---|---|
| SEC EDGAR (US) | Free to reuse, 10 requests a second. Each figure has its filing date; Apple's go back to July 2009 | **Use**, from the trading day after the filing |
| EDGAR "frames" | Gives the value filed last, so corrections get into the past | Not for tests |
| Yahoo's figures | Its terms forbid automated collection | Not used |
| NSE, BSE | Off. Their terms did not open, so not checked | Not used |
| Screener.in | No API. CSV export for paying users, and its help names no date in the file. Terms: personal, non-commercial viewing | Never contacted by StockWise |
| India's company register (MCA) | Did not open. We found no free official API | Not used |

- **India and other countries: the user's own CSV file**, with the day each figure was published. Without that day it counts only from
  the import on. The user must be allowed to use the file.
- **EDGAR asks for a contact in the User-Agent.** With our `stockwise/0.9` the figures came (200), but the list that turns `AAPL` into a
  company number was refused (403). So EDGAR stays off until the user writes `sec_contact = "..."` in `stockwise.toml`. Only the SEC gets
  it, and StockWise never fills it in.
- **Missing stays missing.** Of 5,536 companies with income and assets for 2025, 94% have a figure for equity, 79% for revenue and 48%
  for debt, under the usual names. No debt figure can mean no debt, but does not say so.
- **Size** is the filed number of shares times that day's price. Saved prices are adjusted for later splits, so it needs the split dates.

**2. Where do the lists come from?** From the user's file. We ship none, because of licences and because they go out of date. At most 500
shares: at the 1.3 seconds a share measured for `signal check`, that is 11 minutes. The first download took us 6 seconds a share on a busy
computer, so about 50 minutes.

**3. What can be tested honestly?**

| | In the past | From today on |
|---|---|---|
| Price rules | On today's list only, so without shares that failed | Yes |
| US company figures | As filed, with the same fault | Yes |
| Indian company figures | Only with the day of publication | Yes |

- **Free data cannot repair the list.** EDGAR still has the figures of SVB Financial, but not its symbol. Yahoo has no prices for
  `SIVB`, `TUP`, `RAD` or `DHFL.NS`.
- **The cure starts today:** every screen is saved with all shares of the list, in or out. Shares that fail later stay in it.
- **A trap of our own:** shares chosen for their last six months look good in a backtest of those six months. The file of `--out`
  carries its day, and `backtest` warns when it starts before that. The right test is the basket file on the whole list.

## Steps, each useful alone

1. **`screen check` and `screen list`, prices only, for every kind.** Useful without any company figure. With the examples, lists, holdings
   and markets above. Saved in a new `screens.db`; the first screen of a day stays, and no command changes one. What is new, gone and why. `keep`. Days to sell an equal part of the paper account, or `--amount`, at the 10% of volume that
   backtests allow. A share locked at its price limit is named. Old prices give no answer.
2. **Company figures** in rules, each with source and date: `revenue_growth`, `earnings_growth`, `roe`, `debt_to_equity`, `market_cap`, `earnings_yield`,
   `book_yield`, and `dividend_yield` from the payments. Three pull requests: dividends, EDGAR, the CSV file.
3. **A score, and whether it worked.** `[score]` holds parts and weights, such as `"return(126)" = "60%"`. Each part becomes the share's place in the
   list from 0 to 100, so one extreme value cannot decide. Without one part there is no score.
4. **On paper.** Figures and score in `run`, each screen saved, and why each share came in or went out. Two gaps to close first: a basket
   waits for the prices of **all** its shares, which a long list will often miss (near
   [issue 680](https://github.com/iamsaquib8/stockwise/issues/680)), and a share that is held but no longer in the list is not sold.

**The record in `screen score`** compares groups from best to worst score until the next screen, after charges, next to the whole list
in equal parts. It has two halves that are never mixed: the past tested again, and the saved screens, which nobody could tune afterwards. Only
the second is fully out of sample. In the past, `--cpcv` tries nearby weights and `tested` counts earlier tries. The verdict is the deflated Sharpe
ratio of the best group minus the whole list. Under 24 periods or 15 shares it is "too few to judge". Without proof it says: "No
proof that a high score did better than the rest of your list."
It also says when a few shares, or one industry where it is known, made most of the result.

## The saved format

The dashboard reads it, and only this feature writes it. Readers use `screen list --json` or the function behind it, not the tables. Version 1
is fixed with step 1. Each screen has `format`, `day`, `made_at_ns`, `list`, `list_kind`, `currency`, `strategy`, `settings`, `settings_hash`, `version`, `top`, `keep`
and `rows`. Each row has `symbol`, `kind`, `status` (`chosen`, `stays`, `no_room`, `out`, `no_answer`, `does_not_apply`), `place`, `rank`, `why`, `close`,
`days_to_sell`, `source` and `change` (`new`, `gone` or nothing). Later steps only add keys.

## What does not change, and what is left out

Existing strategy files keep their meaning and fingerprint. The paper account keeps its format. No order goes to a broker. No new dependency.

Left out: lists with dates of joining and leaving, screens for AI apps and the desk, a search for good weights, and real orders
([issue 515](https://github.com/iamsaquib8/stockwise/issues/515)).

## To decide

1. EDGAR only with a contact that the user sets?
2. A CSV file as the only source for India?
3. The basket file as the screen file?
4. As with signals, a lawyer should see the wording before StockWise is promoted with this.
