# What your shares earned

`stockwise holdings returns` answers one question: did your real shares do better than the same money in
the Nifty 50, after charges? It is a record of the past. It gives no advice and says nothing about future
earnings.

```bash
stockwise holdings returns
stockwise holdings returns --to 2026-03-31
stockwise holdings returns --from 2026-04-01 --to 2026-12-31
```

It needs your trades with their dates, [imported from your broker's file](commands.md#dated-trades). A list of
holdings is not enough, because it does not say when you bought. Import that too, so that missing trades are
noticed. Shares in India only, in rupees. Password-protected `.xlsx` broker files are decrypted in memory
during import with a hidden prompt, `--password-stdin`, or `--password-keyring <PROFILE>`.

## Your return

- **Profit** is what the shares are worth now, plus what you sold for, plus dividends, less what you put in.
  Charges are taken off.
- **Charges** come from your broker's file. Charges in a `--broker csv` file are used as written (`0` means
  zero); without them, StockWise says that they are not known, and estimates them only if
  `charges = "groww"` or `charges = "zerodha"` is named in your settings (and says so). The files of Groww
  and Zerodha have none, so StockWise estimates them with the [delivery charges of that broker](methodology.md#costs)
  and says for how many trades. It uses today's price list for old trades too. Only the
  [new charge of BSE](methodology.md#costs) from 1 January 2027 goes by the day of the trade. Zerodha's
  [price list](https://zerodha.com/charges) has the depository charge "per scrip" and for any quantity.
  StockWise counts it once for each share and day on which you sold it, however many trades that took.
- **Trades at two or more brokers are counted together.** Groww, Zerodha and `--broker csv` trades are
  combined: the same share is one line, and each trade keeps its own charges (or estimate). When the holdings
  of one broker do not fit its trades, the share is left out for all of them. A share that you traded only on
  BSE at one broker and on NSE at the other shows as two lines. In `--broker csv` files without an ISIN, use
  the same symbol (same exchange, `.NS` or `.BO`) in both the holdings and trades files, or trades on BSE and
  holdings on NSE stay two shares.
- **The yearly return is money-weighted**, like `XIRR` in a spreadsheet: money that was in for longer counts
  for more. A year has 365 days.
- **There is no yearly return for less than a year.** Only days on which you held shares count: ten days this
  year and ten days last year are twenty days. Sometimes no rate fits your dates and amounts, or more
  than one does. The report then says so instead of picking one.
- **Dividends** count for the shares you held before the ex-date, before tax, on the ex-date. The money
  arrives later. They are listed by share and calendar year.
- **It ends on the last day with a closing price**, or on `--to`. Later trades are named and not counted yet.
- **Choosing a first day with `--from`** starts from that date instead of your first trade. Shares you held on the
  first day count as put in at the closing price of the trading day before (within ten days), and the index fund gets
  the same starting money on the same day. Only trades, dividends and charges inside the period are counted, and
  shares sold before the first day do not appear. Two periods that follow each other fit together: the end value of
  the first is the start value of the second, and their profits add up to the profit of the whole period. If a share
  held on the first day has no price before it (within ten days), it is left out and named. The yearly return and
  the verdict keep their rules. When `--from` is used, a short line ("Of money put in") shows profit as a percent
  of all money put in (including what you held at the start) next to the yearly return, and explains the difference
  in one sentence. Without `--from`, the output stays the same as before.
- **Splits and bonus issues** are applied to the number of shares. Yahoo's old prices are restated after a
  split, and your trades are not, so StockWise first turns the traded shares into shares of today.

## The same money in the index

The same rupees go into an index fund, and out of it, on the days of your buys, sales and dividends. If your
shares did much better, a sale can take out more than the fund is worth. What the fund could not pay then counts
as its debt, which moves with its price. So both always get the same money. The report names the day.

**The index is a real fund:** [Nippon India ETF Nifty 50 BeES](https://mf.nipponindiaim.com/FundsAndPerformance/Pages/NipponIndia-ETF-Nifty-50-BeES.aspx),
`NIFTYBEES.NS`. The Nifty 50 that Yahoo gives has no dividends, and NSE Indices asks for a
[licence](https://niftyindices.com/disclaimer) for the use of its index data.

- The fund keeps the dividends of its shares: they pay its costs or are invested again
  ([scheme document](https://mf.nipponindiaim.com/InvestorServices/SIDETF/NipponIndia-ETF-Nifty-50-BeES.pdf)
  of 30 November 2026, "Implementation of Policies"). So they are in its price. If it ever pays out, StockWise
  puts that back into the fund.
- Its costs are in its price too: 0.04% a year on 24 December 2026
  ([official list](https://mf.nipponindiaim.com/investor-services/downloads/total-expense-ratio-of-mutual-fund-schemes)).
- Charges for buying and selling the fund are not counted. That favours the index a little.
- Its price on the exchange can differ a little from the value of its shares.

## Ahead, behind, or too early to tell

The report always says how far the money is apart so far. A verdict needs more, because luck alone
makes a difference. It is **too early to tell** unless all of these are true:

1. Everything is known. A share that was left out, or a month without a price, stops the verdict.
2. There are at least 24 whole months.
3. The difference is larger than chance usually explains. StockWise takes the difference to the index in each
   whole month in which you held shares, and each month counts the same, however much was invested. Their average, divided by its standard error, must be 2.5 or more.
4. The money points the same way as the average month.

The rule is strict on purpose. We tried it on 2,000 made-up accounts that were no better and no worse than the
index, and looked every month for ten years. About 9 in 100 still got a verdict. With 12 months and a score of 2
it was about 31 in 100. The price of a strict rule is time: a small but real difference can stay "too
early to tell" for many years.

## Paper strategies in the monthly report

[`stockwise report`](commands.md#report) puts your shares and your paper strategies on one page. They are never added
together, and a strategy is measured in another way:

- **It has its own money from its first day:** the most that its trades had in at one time. The index gets the same
  money that day and keeps it. Your real shares are compared on the days of your trades, because only you know
  what else you did with your money. A strategy also decides when to be out of the market, so that time counts.
- **Its index** is the fund above for shares in India, and the S&P 500 with dividends (`^SP500TR`, without costs) for
  shares in the United States. Other markets and crypto have none, and the report says so.
- **Each currency is a part of its own** when a strategy trades in two.
- **Dividends are added,** because the index has them. Paper accounts now also credit ex-date cash dividends during `stockwise run` and `run --once`.
- **Days on which it was off are named.** A day counts as on when the strategy could trade on at least one bar of it, for
  each share it ran with.
- **A share that somebody else sold is left out.** The paper account keeps one position for all strategies and for your own
  paper orders. When two of them trade the same share, nobody knows whose it was.
- **More money later counts from the first day.** If you raise its size after a year, the index gets the larger amount for
  that year too. Give a strategy with new settings a new name.

A strategy gets no verdict when it was off on more than 10 in 100 market days since it began, when nobody knows how often it
was off, or when its settings changed. This comes on top of the four rules above.

## What is missing or unsure

- A share is left out, with all its trades, and named when it has no symbol or no price of the last ten days,
  when more was sold than bought, when your imported holdings have another number of it than your trades make, or when a trade does not fit the prices of its day. The last one means that
  a split or a demerger may be missing. Yahoo has that for ITC: its prices before January 2025 are restated for
  the hotel business that became a company of its own, and no split is named. So ITC bought before then is left out.
- **Shares that came or left without a trade are not seen**: a gift, a transfer, a buyback, or the shares of a new
  company after a demerger. The price source does not always name a demerger or a bonus issue. The report names a
  fall of 20% or more in one day, which can be a sign of one.
- Estimated charges treat every trade as a delivery, also a buy and a sale on the same day.
- When the fund has no price on a day, its last close before is used, and the day is named. Days with a
  price that cannot be right are not used, and neither are days without trading. Yahoo has two wrong days for this
  fund, in December 2019.
- When a split or a bonus issue leaves a part of a share, the part counts as sold at the close of that day.
  Your broker pays it out in cash, usually some weeks later.

StockWise sends the symbols of your shares to Yahoo to get prices, and nothing else about them.

## Portfolio risk and concentration radar

`stockwise holdings risk` (also surfaced in `stockwise dashboard` and `stockwise tui`) checks your
holdings offline using local vault daily bars and sector overrides:

- **Concentration caps.** Configurable in `stockwise.toml` (or `config.toml` in your settings
  folder) under `[portfolio_risk]`
  (`max_single_holding_pct = 20`, `max_sector_pct = 35`, `top5_concentration_pct = 65`,
  `rolling_window_days = 60`). Breaches appear in the CLI report, dashboard "What needs my
  attention?", and the TUI desk.
- **Sector exposure.** Holdings are mapped from `[sectors]` in `stockwise.toml` (or `config.toml`
  in your settings folder), `holdings/sectors.csv` (or `--sectors-file`), and
  `holdings/sector_cache.json`. Any symbol without metadata is explicitly listed as `Unclassified`.
- **Per-currency isolation and benchmark beta.** INR holdings are compared against `^NSEI` and USD
  holdings against `^GSPC` separately. Values and weights use exact decimals; rolling beta,
  correlation, and risk contribution (`weight × beta`) use `f64` over aligned daily returns.
