# Methodology

The rules behind the numbers. StockWise gives no buy or sell recommendation of its own: a signal
is the output of a strategy you chose. See the [disclaimer](../DISCLAIMER.md).

## Signals

The three [built-in strategies](backtesting.md#built-in-strategies) are fixed rules on prices.
The same input gives the same orders.

## What your rule says today

`stockwise signal check` makes each answer in three steps:

1. It updates the daily prices of the share and takes finished days only: those whose session ended at least 20
   minutes ago, [30 in India](paper.md#the-closing-price-in-india), and for coins every day that is over. When the official close is not out yet, it uses Yahoo's last
   price of that day and says so.
2. It runs your rule on that one share with the engine of `backtest`: orders fill at the next open, with charges,
   dividends and the volume limit.
3. It reads the end of that test. A waiting order to buy is ENTER, and a waiting order to sell is EXIT. Otherwise a
   holding is HOLD, and no holding is OUT. When the engine refused an order of the last day, there is NO ANSWER, with
   the reason.

The record beside the answer comes from the same test.

- **Period.** The last 5 years (1,826 days) for every share, or from the day in `--from`. Earlier prices get the
  averages ready. A share with a shorter history starts later and shows its own first day. This differs from
  `backtest`, which without `--from` uses whatever is saved.
- **Account.** The whole account goes into the share, so that the result can be compared with holding it. The account
  is 100,000 in the share's currency, or 100 times the share's highest price in the period if that is more. 5% of the
  cash is kept back, as for every size in percent.
- **Not used.** Nothing in `[risk]` applies, the kill switch included, and neither does the size in the strategy file.
  A signal places no order. `backtest`, `run` and `order` keep all their limits.
- **Volume limit.** Orders fill as in a [backtest](backtesting.md#large-orders): at most 10% of what is traded on a day.
  An order that wanted more is cut. The rest of a buy is dropped, and the rest of a sale goes on. Holding is bought whole,
  without this limit. So when a falling share trades little, a rule that could hardly buy it looks better than it was.
  The answer says so. A list does not count a share when more than 10% of the value your rule wanted to buy did not fill:
  the missing part of the cut buys at the open that cut them, divided by that and all buys that filled.
- **Too expensive to test.** A share that fell so far that the account would be over 1,000,000,000,000 has no answer.
- **Compared with** holding the same share over the same days after costs. US shares are also compared with the
  S&P 500, and Indian shares with the Nifty 50. The Nifty 50 is without dividends, so it did better than it looks.
- **Too few to judge** means fewer than 20 closed trades. 20 or more are no proof either: that is what the timing
  score is for.
- **Timing** is the score described under [Statistics](#statistics).

A rule is known by its kind, numbers, conditions and stops, which `settings` in the JSON output shows. Its name and
its size do not matter: change them and it is still the same rule. Change a number and it is another rule with
another record.

### What a signal means, and what it does not

- **It means** that the rule you chose, with the settings it had then and the prices known then, would have ordered at
  the next open (ENTER, EXIT), would have held the share (HOLD), or would have held nothing (OUT). It uses no later
  price: the signal of a day is what a full backtest does on the next one.
- **It does not mean** that the price will rise or fall. It is not advice, not a price target and not a rating, and a good record does
  not promise a good result.
- **HOLD is not a reason to buy now.** The rule bought at an earlier price.
- **It can differ from what you would get.** The rule buys at the next open. That price is not known when the signal
  is made.
- **NO ANSWER is not a signal.** It means that StockWise cannot tell, for example because the newest price is too old.

Each answer is [saved when it is made](commands.md#saved-signals) and is never changed afterwards, not even when a price is corrected later.

### How saved signals are scored

`stockwise signal score` asks whether the days after ENTER were better than ordinary days of the same share.

- **The clock starts at the first open after the signal was saved**, not at the price of the signal, which was gone by
  then. It ends at the close of the 20th trading day. A check that was made late starts late.
- **Trading days are those of the index.** So 20 days also pass for a share that was suspended. When it did not trade on
  the last day, its next price ends the period: nobody could sell before. Shares without an index use their own days.
- **Splits and dividends.** Both prices are from today's history, which is adjusted for splits, so a split in between
  changes nothing. A dividend counts when the share was held over the close before the ex-date. The saved price of a
  signal is only shown, never used.
- **Ordinary days** are all days since the first check of the share on which no ENTER began, each followed for 20 trading days in the
  same way. They need no check of their own, because they are about the share and not about the rule. Each
  share weighs as much as it has ENTER signals. So a share that always rises does not make a rule look good.
- **The verdict** compares ENTER with ordinary days, both against the index. The difference has to be more than what
  buying and selling costs, with the charges of `signal check`, for 100,000 or 100 times the price if that is more. The table itself is before costs.
- **It can still be luck.** 30 signals are not many. Signals of the same weeks overlap and share the same news, so the count
  proves less than it seems to. That is also why they have to come from at least 10 different days.
- **It is not the result of your rule.** The rule sells when its own exit says so, and not after 20 days. For that result
  see the record of `signal check` and the [backtest](backtesting.md).
- **One signal counts once**, also when its order waited for days because too little was traded.
- A signal waits until the official close of its last day is out, so that a finished score does not move. A price that
  the source corrects later can still change it.

## How a ranking is scored

`stockwise screen score` asks whether symbols with a high rank did better than the rest of the same list.

- **Choices.** On the first day of each period with a price of every symbol that still trades, after the close, the rule judges every symbol with the prices and figures of that day, as the basket does. The record of the saved
  screens takes the first one saved in each period, and its clock starts when it was made.
- **Return of a symbol in a period:** from the first open after the choice to the first open after the next one, with the dividends whose ex-date is in
  between. A period counts once every symbol could be sold after it. When the prices of one end before, its last close
  counts, and it is named; that is so after a week without a price.
- **Groups.** Three of the same size, or five when at least 50 symbols usually pass. A period in which fewer than 15 (or 25 for five groups) passed is left out and counted.
- **The whole list** is every symbol of the list that had a price, in equal parts, also those that did not pass.
- **Charges.** Buying and selling a position of 100,000 with the charges and the fixed slippage of its market, as in `signal score`, for the part of a group that was not in it
  in the period before. Large orders in shares that trade little cost more than that.
- **Verdict.** For each period, the best group after charges minus the whole list after charges. The score is the [deflated Sharpe ratio](#statistics) of these
  differences. It counts your settings, the nearby ones that `--cpcv` would try with the same period, and each other rule whose screens you saved on the same list. Saved screens have no nearby settings to
  show how far apart results are, so there the spread is the one that luck alone gives: one over the root of the number of periods less one. "Ahead" needs 95 and 24 periods.
- **On random prices** without a pattern, 40 made-up lists of 15 symbols with one setting each, 2 passed this test. So a pass is a reason to look closer and no proof.

## Money

Prices, quantities, cash and fees use exact decimals. Indicators, chart positions and ratios use
floating point.

## Costs

The model follows the instrument, also when one test has several. Percentages are of the order value.

| Model | Used for | Charges | Slippage |
|---|---|---|---|
| `us-zero` | US stocks, ETFs and indices | none | 5 basis points |
| `uk-shares` | London (`VOD.L`, `LON:VOD`) | 0.25% each way (an assumption, not a broker's tariff) and 0.5% UK stamp duty on buys | 10 basis points |
| `generic-bps` | Other exchanges (an assumption, not a broker's tariff) | 0.25% each way, no local taxes | 10 basis points |
| `crypto-bps` | Crypto | 10 basis points | 10 basis points |
| `in-delivery` | NSE/BSE | Brokerage (lower of 20 or 0.1%), STT 0.1% each side, exchange, SEBI, stamp duty, GST 18%, DP charge 15.93 per sell | 5 basis points |
| `in-intraday` | NSE/BSE with `--intraday` | Brokerage (lower of 20 or 0.03%), STT 0.025% on sells, exchange, SEBI, stamp duty, GST | 5 basis points |
| `zerodha-delivery` | NSE/BSE with `charges = "zerodha"`, and `order check` | No brokerage, STT 0.1% each side, exchange 0.00307% (NSE) or 0.00375% (BSE, 0.003% from 1 January 2027), SEBI, stamp duty, GST 18%, depository 15.34 on every sell | 5 basis points |
| `zerodha-intraday` | The same with `--intraday`, or MIS in `order check` | Brokerage (lower of 20 or 0.03%), STT 0.025% on sells, the same exchange rates, SEBI, stamp duty, GST | 5 basis points |
| `groww-delivery` | NSE/BSE with `charges = "groww"` | Brokerage (lower of 20 or 0.1%, at least 5, or 2.5% of an order under 200), STT 0.1% each side, exchange 0.00307% (NSE) or 0.00375% (BSE, 0.003% from 1 January 2027), SEBI, stamp duty, GST 18%, depository 23.60 on every sell, or 4.13 under 100 | 5 basis points |
| `groww-intraday` | The same with `--intraday` | The same brokerage, STT 0.025% on sells, the same exchange rates, SEBI, stamp duty, GST | 5 basis points |

The Zerodha rates are from [its price list](https://zerodha.com/charges), read on 23 December 2026.
The Groww rates are from [its price page](https://groww.in/pricing) and a
[help page](https://groww.in/help/brokerage-and-taxes/charges-for-delivery/what-are-the-different-charges-mentioned-in-the-report),
read on 26 December 2026. See [what is assumed](#what-is-assumed-for-groww).

**BSE lowers its charge on 1 January 2027**, from 375 to 300 rupees per crore on each side, for groups A, B, E, F,
FC, G, GC, NS, NT, W and T. This is from
[BSE's notice 20261217-21](https://www.bseindia.com/downloads/UploadDocs/Notices/20261217-21/20261217-21.pdf) and
[Zerodha's bulletin](https://zerodha.com/marketintel/bulletin/465704/revision-in-bse-transaction-charges-from-january-1-2027),
read on 27 December 2026. The day in India on which an order is placed decides, also in a backtest and in `holdings
returns`. For `run` and a backtest that is the day of the bar on which it was decided. You need not restart anything
at New Year. An order that already waits then keeps 0.00375%.

Other groups pay more and keep their rates: 0.1% for X, XT and Z and 1% for SS and ST. For ZP, Zerodha's price list says
0.1% and Groww's 1%. The symbol does not tell the group, so the price lists of brokers always use the lower rate above;
`order check` says so. The `in-` models use 0.00297% for both exchanges.

### Your broker's charges

One line in the [settings file](commands.md#configuration) picks the price list of your broker:

```toml
charges = "zerodha"     # or "groww"
```

- It counts for `order`, `run`, `compare`, the desk, the AI server, `backtest` and `signal check`, so the same
  delivery trade costs the same in all of them. Only an `order` can pay the intraday charges, with
  `--intraday`. There are lists for Zerodha and Groww. `order check` always uses Zerodha's.
- Without the line, NSE and BSE keep the `in-` models. Other markets are not affected by it.
- An order that already waits keeps the charges it was placed with, also when you change it.
- `run`, the desk and the AI server read the line when they start. Restart them after a change.
- NSE and BSE have different rates, so one backtest with a price list cannot mix shares of both.
- An older StockWise refuses a settings file with this line.

### What is assumed for Groww

- **Brokerage is the same for delivery and intraday.** The price page says only "equity"; the help page
  gives the same rule for both.
- **The smallest brokerage** is 5 rupees on the price page. The help page adds that it is 2.5% of the order
  when that is less, and StockWise counts it that way. It matters only for orders under 200 rupees.
- **A delivery sell costs 23.60 rupees**: 3.50 for the depository, 16.50 for Groww, and 18% GST. Under 100
  rupees only the depository's part counts, 4.13 with GST. Groww's pages say "per sell transaction", so
  each sell order pays it, once a day. An order that needs several days to fill pays it on each of them, and
  the smallest brokerage too. Several fills on one day count as one order.
- **Women who are the first holder of the account pay 0.25 rupees less** for each sell, before GST.
  StockWise does not ask, so it counts the higher charge.
- **NSE takes 0.00307%**, with its investor protection fund. The help page gives 0.00297% and 0.0001%, which
  is the same together. The price page lists the fund next to 0.00307%; it is not added twice.
- **Paying from a UPI mandate balance costs more.** Groww then takes 1% of the order as brokerage, without a
  largest amount. StockWise does not know how you pay, so it does not count this: an order of 100,000 rupees
  pays 1,000 rupees and not 20.
- **Not counted either**: the prices for people who live abroad, and the fee when Groww closes an intraday
  position.

### UK stamp duty

[Buying shares in London costs 0.5% tax](https://www.gov.uk/tax-buy-shares/buy-shares-electronically) (Stamp
Duty Reserve Tax), and selling costs none. StockWise counts it for every buy in London, because the symbol
does not tell what kind of share it is. These pay none, so their cost is shown too high:

- [ETFs](https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm101060) that are UCITS funds,
  which most ETFs in London are;
- [shares that trade only on a growth market](https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm041270)
  such as AIM;
- [companies first listed since 27 November 2025](https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm042600),
  for three years;
- [foreign companies](https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm041080) without a
  share register in the UK.

Orders, dry runs, `run`, the desk, the AI server and backtests say so when they count it. A backtest uses
today's rules for all years. The 1.5% rate for moving shares into depositary receipts is not counted.

`order --dry-run` prints each charge. Real charges depend on your broker and can change.

## Large orders

A large order moves the price against itself, and it cannot get more than the market trades. A backtest
counts both, unless you choose `--slippage fixed`, and so does `run`. For a market
order that you place yourself on paper only the price counts: [the volume does not limit
it](paper.md#the-size-of-an-order).

**Price.** A market or stop order pays the slippage in the table above and, on top of it:

```text
usual move of a bar x square root of (order size / usual volume of a bar)
```

- An order for 1% of the usual volume pays a tenth of the usual move. Four times the size pays twice as
  much per share.
- Example: a share trades 1,000,000 a day and moves 2% a day. Buying 10,000 costs 0.2% more, and buying
  100 costs 0.02% more.
- This is the square-root law of market impact. It was measured on real trades by Tóth and others:
  [Anomalous price impact and the critical nature of liquidity in financial
  markets](https://arxiv.org/abs/1105.1694), Physical Review X 1, 021006 (2011). The law has a
  constant in front; setting it to 1 is our assumption, not a figure from the paper.
- The usual volume is the average, and the usual move the root mean square of the change from close to
  close, of the last 20 bars with trading. At the start of the data there can be fewer. All
  bar sizes use the same formula.
- The size never costs more than half of the price. A limit order pays its limit or better, as before.

**Quantity.** All orders on a bar together get at most 10% of its volume, in whole shares.
`--max-volume 5%` changes the share. [What happens to the rest](backtesting.md#large-orders) depends on
the order.

**Nothing from the future.** The price uses only bars that ended before the fill, never the volume, high,
low or close of the bar that fills the order. The quantity does use that bar's volume: nobody can trade
more than the market did, whatever they knew. The strategy hears of its fill only when that bar is over.

**No volume.** What a volume of zero means depends on the bars:

- Earlier bars had volume and the price stood still: nothing traded. No order fills, and it waits for the
  next bar.
- Earlier bars had volume and the price moved: the volume is missing, which happens with indices. The usual
  volume takes its place, and the report counts these fills.
- No bar so far had any, as for currencies: the volume is not known. Orders fill whole at the fixed
  slippage, and the report names the symbols.

## Indian shares at their price limit

Most Indian shares may move at most 2, 5, 10 or 20% a day. When a share is locked at the upper limit there are only
buyers, and at the lower limit only sellers. So on such a day a buy at the upper limit and a sale at the lower limit do
not fill, in a backtest and in `run`. The other side fills as usual.

**How such a day is recognised.** The exchanges' lists of limits are not used. A finished daily bar of a share on NSE
or BSE counts as locked when all of this holds:

1. Open, high, low and close are the same.
2. Something traded.
3. The bar before it is of the weekday before, so that no day is missing in between.
4. The price lies at a limit: less than one price step inside 2, 5, 10 or 20% from the close before, up or down.
   Because prices adjusted for splits are rounded, 0.01% outside the limit still counts, but never more than half a
   step.

The price step is that of the exchange on that day, such as 0.01 rupees for a share below 250 on NSE since June 2024.
We found no source for how the exchanges round a limit to the step, and take it that they round to the inside.

**What happens to the order** is the same as when [the volume is used up](backtesting.md#large-orders): a buy ends, and a
sale goes on at the next open, for as many days as the share stays locked.

**This rule makes two errors:**

| Error | When | Result |
|---|---|---|
| It misses a day | The share traded at other prices before it was locked, the exchange changed the limit or counted it from another price than the close, or a day is missing | The order fills, although perhaps nobody could trade |
| It names a day wrongly | A share that hardly trades had one price all day, by chance at 2, 5, 10 or 20% | The order does not fill, although it could have |

**When it is not certain,** because the weekday before was a holiday or is missing, the order fills as if there were no
limit. The report counts these fills.

- **Shares with futures and options** have no fixed limit. StockWise has no list of them. They trade so much that a day
  with one price does not happen.
- **Only daily bars** show such a day. On other bar sizes orders fill as before, and the report says so.
- **Shares of other countries, indices and coins** are not affected. Neither are orders that you place yourself on paper.
- `--price-limits off` turns the rule off in a backtest. `--slippage fixed` and `--fill close` never use it.
- [Short sales](backtesting.md#selling-short) need nothing here, because Indian shares cannot be sold short.

## Selling short

A [short strategy](backtesting.md#selling-short) pays for borrowed shares at the open of each session, before any
order fills:

```text
shares owed x close before x borrow_rate / 365 x nights since then
```

- On weekly bars the nights inside a week are charged at its close, on the price of that close.
- A weekend is three nights. The day of the sale and that of the purchase cost nothing by themselves.
- 100 shares at 50 with a rate of 3.65% cost 0.50 a night.
- Dividends are charged on the ex-date for the shares owed over the close before.

**Security.** With each sale, the shares owed at that day's open, slippage and charges paid, can be worth at most
as much as the account. Brokers in the US ask for less at the start, half of the value on top of the proceeds
([Regulation T](https://www.law.cornell.edu/cfr/text/12/220.12)). Here a
short strategy uses no borrowed money, as a strategy that buys does not.

**When it ends.** At each close:

```text
buy everything back from the next open on if  account value < 30% x value of the shares owed
```

The [volume limit](backtesting.md#large-orders) counts for these purchases too, so they can take several bars.

30% is the least that [FINRA rule 4210](https://www.finra.org/rules-guidance/rulebooks/finra-rules/4210) lets a US
broker ask for most shares. For shares under 16.67 it is more, which is not counted.

## Today's loss

`max_daily_loss` is compared with the account's value now less its value when the UTC day began, in
the order's currency. Fees count. Deposits do not.

- A holding is measured from its last price before the day began, so an overnight gap belongs to the
  new day. A position opened today is measured from what it cost.
- Selling does not change the figure: only what the holding lost today counts.
- A daily bar counts for the day it opened on. A weekly bar has no days, so its whole move counts.
- A waiting order can be filled by a bar from yesterday that only arrives today. What it gained
  yesterday does not count today; a loss on it does.
- For US and Indian shares paper trading takes the start from the venue's previous close, which comes
  with the quote. It also keeps the last price it saw of each holding in `paper.db`, for every
  program that uses the file.
- Without a previous close, the last price counts as the start only if it was made after the previous
  weekday's close (for crypto, at midnight UTC). Otherwise a rise or fall may have been missed: the
  start is not known. Crypto and other markets have no usable previous close, so this is the usual
  case there. The loss then counts from the highest of the
  cost, that price and today's first one (the lowest for a short), and a gain on that holding is
  ignored. So the limit is never looser there than one that counts from the purchase. After a holiday
  or a session that closed early, this holds until the venue has a quote from the new day.
- With no earlier price at all, as on the first day after an update, the cost takes its place. Live
  orders always count holdings from before today this way, because a broker's balances do not say
  what a holding was worth at midnight.

- **Wrong clock.** When the account shows that the computer's clock is or was wrong, for example
  because it is more than two minutes behind a day it showed before, or a quote is dated more than two
  minutes after it, it is not sure what happened today. Paper orders
  then take the worse of today's result and the older rule: the losses realised today plus the whole
  loss since purchase, gains left out. This lasts until a day after the latest day that the clock or a
  share quote has shown. If that day is far away, only a [new paper account](paper.md) ends it sooner.
  `order`, `run`, the desk and the AI server warn. An order that only reduces a position always passes.

- In a backtest a dividend counts on its ex-date, together with the price drop it explains.

- **Alpaca practice account.** `order confirm` takes the worst of three results: what the account gained or
  lost since 16:00 in New York on the trading day before, the same without the money that Alpaca says was
  moved in or out since then, and what the holdings lost since they were bought. If Alpaca does not say how
  much was moved, the screen says so. Orders that are still open there count for the order size, the position
  size and the cash.

Two gaps remain. In each nothing tells the program that something is missing, so it judges the order
as on any other day:

- **Clock ahead.** An order sent while the computer's clock shows a later day is judged for that day, so
  losses already realised today are missed. This shows only once an order is sent with the right
  clock before that later day. If none is, trades made ahead count for the later day.
- **Clock behind, and nothing shows it.** A sale made while the clock shows yesterday is booked on
  yesterday. If no share quote is dated later than the clock, for example while the market is closed or
  with crypto only, nobody can know the real day, and the loss is missing from today.
## Statistics

- **Sharpe, Sortino**: from one return per bar, annualised with the number of bars in a year:

  | Bar size | Bars in a year |
  |---|---|
  | Other `1d` and `1m`, every market | 252. With minute bars the annual figure is therefore not comparable |
  | `1w`, and your own prices with one day a week | 52 |
  | `5m` to `1h`, shares | 252 times the bars of a full session, the shorter one at its end included. A session has 6.5 hours in New York, 6.25 in Mumbai and 8.5 in London, so on `1h` that is 7, 7 and 9 bars, and on `5m` 78, 75 and 102 |
  | `5m` to `1h`, coins | 365 times those of 24 hours |

  The Sharpe ratios of `--walkforward` and `--cpcv` use the same numbers. PSR, the timing score, PBO and the deflated
  Sharpe work with single bars and need no year. A test of a month says little about a year, whatever the bar
  size.
- **PSR**: the probability that the true Sharpe ratio is above zero (Bailey and López de Prado). It is
  in the JSON output only: on random prices that rise 15% a year, about 4 in 10 strategies without
  skill reach 0.95.
- **Timing**: the same probability for what is left after taking away holding. A strategy that moved
  with the shares as if 30% of the account was invested is compared with 30% held all the time. On random
  prices about 4 in 100 reach 0.95, with or without that rise. It counts one try; trying many settings still finds lucky ones.
  There is no score when nothing traded after the first buy: buying once and holding is no timing,
  also when the [volume](#large-orders) spreads that buy over several days.
- **PBO**: from `--cpcv`. The history is cut into 8 groups, giving 70 train and test splits, with
  purge and embargo gaps. PBO is the share of splits where the best in-sample settings ranked at or
  below the median out of sample. On random prices it is below 50% almost half of the time.
- **Deflated Sharpe**: the probability that the true Sharpe ratio is above what the luckiest of the
  settings tried would reach without skill. With `--cpcv` it is given for the best of them.
- **Parameter grid search (`--grid`)**: expands the Cartesian product of the given parameter lists (capped at
  500 combinations by default), skips invalid pairs such as `fast >= slow`, runs every valid combination in
  parallel over shared in-memory bars, records all evaluated combinations in `tested`, and computes per-trial
  Deflated Sharpe Ratios plus CPCV/PBO across 8 contiguous groups (`C(8, 4) = 70` purged/embargoed splits).
  Each combination's luck-adjusted score combines mean out-of-sample Sharpe with its below-median OOS rate so
  the best raw in-sample combo can be compared side by side against the best luck-adjusted combo. `--max-pbo`
  flags combinations and rejects the grid when PBO exceeds the threshold.
- **How the figures for random prices were measured**: the three built-in strategies with their default
  settings and 20% of the account in each buy, on made-up daily prices without a pattern: eleven years
  that move 1.5% a day, once without a trend and once rising 15% a year. 1,000 series for each strategy
  and trend, 300 for PBO. `how_often_random_prices_look_good` in
  `crates/stockwise-engine/tests/honest.rs` repeats it.
- **Monte Carlo**: a bootstrap of period returns with a fixed seed, so reruns match.

These describe the past data you tested. They do not predict returns.

### Coins and shares in one test

Coins have a price every day, shares on about 252 days a year. When a test has both:

- **Sharpe, Sortino, PSR, timing, Monte Carlo, `--cpcv` and `--walkforward` count the sessions of the shares**, and a
  year has 252 of them. What a coin did on a weekend or a holiday is part of the return of the next session. With a
  return of its own, each weekend would add two days on which nearly nothing moves, and the result would look
  smoother than it is. After the last session, it is part of the last return. So all returns together still make
  the whole return.
- **The largest drawdown, `max_drawdown_pct` and the deepest falls count every day.** The shares have their last close
  on a day on which only coins trade. A fall on Saturday that is over on Monday is seen.
- On bars of less than a day the bars of the shares count in the same way.
- The report says under `Calendar` how many closes were of coins alone. `coins_only` in the JSON has their times.
- Coins alone are tested as before: one return a day, and 252 days a year.
