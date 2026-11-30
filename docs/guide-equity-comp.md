# RSUs, ESPP and employer stock

If you work at a listed company, part of your pay arrives as restricted stock
units (RSUs) or as shares bought through an employee stock purchase plan
(ESPP), at E*TRADE (Morgan Stanley at Work), Schwab, Fidelity NetBenefits or
Shareworks. Two things go wrong with them. The broker's Form 1099-B often
shows a cost basis of $0 (RSUs) or only the price you paid (ESPP), so the
income already taxed on your payslip is taxed again as a capital gain. And
the shares pile up: your salary and a growing slice of your savings then
depend on one company.

This guide imports your stock-plan history into StockWise, shows the right
basis for every sale, tells qualifying from disqualifying ESPP sales, and
checks how much of your portfolio is your employer.

Nothing connects to a broker. The records are a local file,
`equity_comp.json`, next to `portfolio.json` in your data folder.

You need: the export from your stock-plan site (below), or the numbers from
your vest and purchase confirmations to type into a CSV.

## 1. Download your history

- **E*TRADE (Morgan Stanley at Work)**: At Work → My Account → Benefit
  History → Download Expanded (an `.xlsx` with an ESPP tab and a Restricted
  Stock tab), and Gains & Losses → choose the year → Download Expanded for
  your sales.
- **Schwab Equity Award Center**: History → Transactions → Export (CSV).
- **Fidelity NetBenefits**: Stock Plans → Transaction History → download.
- **Shareworks**: Reports → the releases report, the ESPP purchase report and
  the sales reports (an `.xlsx`, or one CSV per report).

The broker layouts are read best effort: StockWise follows public
descriptions of these exports, not files it has checked. If yours is
refused, the message names the columns it looked for; copy the figures into
the [generic CSV](#the-generic-csv) instead.

## 2. Import it

```bash
stockwise equity-comp import BenefitHistory.xlsx --format etrade
stockwise equity-comp import G&L_Expanded.xlsx --format etrade
stockwise equity-comp import EquityAwardsCenter_Transactions.csv --format schwab
stockwise equity-comp import releases.csv --format shareworks --symbol ACME
```

```text
  · E*TRADE (Morgan Stanley at Work): 1 grant, 2 vests, 2 ESPP purchases read from BenefitHistory.xlsx
  ! ESPP row 4 (Purchase · ACME · 28-JUN-2024 · $102.00) not imported: no Purchase Date FMV (the cost basis)
  ✓ 5 new, 0 already recorded, in account `etrade` (equity_comp.json).
  ✓ ACME (etrade): 4 lot(s) from vests and purchases, 1 sale(s); 128.1234 shares held
```

What happens:

- Each vest's **net** shares (after the shares withheld or sold for tax)
  become a portfolio lot dated on the vest day, at the fair market value (FMV)
  that day. An ESPP purchase becomes a lot at the FMV on the purchase date.
  `stockwise portfolio lots ACME` shows them; the account is the broker's
  name, or `--account NAME`.
- Sales are taken from those lots. A sale made at vest to pay the tax
  (sell-to-cover) is not a portfolio sale, since those shares never reached
  your account; the report below still shows it.
- A row without the value at vest or purchase is listed with the reason and
  not imported. StockWise never records a share at a zero basis.
- Importing the same file again adds nothing. Overlapping files (two years
  of Gains & Losses) are merged.

If you also entered these shares by hand, the import leaves them alone and
says so; run it again with `--replace` to rebuild them from the records.
`--no-lots` records the events without touching the portfolio.

Your ESPP file may not give the plan's discount, which a qualifying sale needs.
Pass it once:

```bash
stockwise equity-comp import purchases.csv --format generic --espp-discount 15
```

## 3. Add the vests still to come

Exports rarely include the vesting schedule. Enter each grant once:

```bash
stockwise equity-comp grant add ACME 400 --start 2025-02-15 --months 48 --every 3 --cliff 12
stockwise equity-comp grant list
```

That is 400 shares over four years, every three months, with a one-year
cliff: 100 shares on 15 Feb 2026, then 25 a quarter. Only dates after today
are kept; vests already past should come from your broker's file, which
knows their value. `equity-comp grant remove G1` takes a grant out again.

## 4. Read the report

```bash
stockwise equity-comp
```

```text
  ● ACME is 24.3% of the portfolio, 41.0% counting unvested shares — above the 20% high-concentration line: your pay and these shares depend on one company.

  Sales (adjusted basis)
  Sold       Symbol   Plan     Shares     Proceeds        Basis       Wages         Gain  Term  Type
  2024-02-15 ACME     RSU          37    $5,627.70    $5,638.80           –      -$11.10  short sell-to-cover
  2025-03-03 ACME     RSU          40    $7,600.00    $6,096.00           –    $1,502.80  long
      ! Form 1099-B basis $0.00 is below the adjusted basis $6,096.00: adjust it on Form 8949 (code B), or $6,096.00 already taxed as wages is taxed again
  2026-07-01 ACME     ESPP         10    $2,000.00    $1,500.00     $225.00      $499.50  long  qualifying
```

- **Basis.** An RSU share's basis is its FMV at vest: that value was on your
  W-2. The sell-to-cover sale above loses $11.10, not $5,627.70.
- **ESPP.** A sale more than 2 years after the offering date and more than
  1 year after the purchase is *qualifying*: the wages are the lesser of the
  discount at the offering date and your actual gain. Anything sooner is
  *disqualifying*: the wages are the FMV at purchase less what you paid, even
  if you sold at a loss. The adjusted basis is what you paid plus those wages
  (IRS Publication 525, Form 3922). The holdings table shows the first day
  each ESPP lot qualifies, with a countdown.
- **The 1099-B flag.** When the export has the basis your broker reported and
  it is below the adjusted basis, the sale is flagged with both figures. On
  Form 8949 report the broker's figure and the adjustment (code B).

Your employer is the only ticker you imported, or the one you name:

```bash
stockwise equity-comp employer ACME --warn-pct 10 --high-pct 20
```

The share counts the portfolio, your net worth when the
[net-worth ledger](guide-networth.md) has items, and the unvested shares at
today's price. `stockwise portfolio checkup` shows the same finding in its
concentration lens. It is a reading of the figures; what to do with it is
your call.

## 5. If you live in India

An Indian resident with shares of a foreign employer is taxed differently:

- The FMV of the shares at vest (or, for ESPP, FMV less the price paid) is a
  perquisite in your salary, in rupees, and that rupee FMV is the cost of the
  shares when you sell (Sec. 17(2)(vi) and 49(2AA)).
- The shares are not listed in India, so a gain is long-term only after 24
  months.

```bash
stockwise equity-comp --residence in
```

The report adds the perquisite and, for each sale, the cost, proceeds and gain
in rupees. Rupee rates come from the `inr_rate` column of your file when you
fill it from your payslip or Form 16 (the rate your employer used); otherwise
the ECB reference rate for the day, which is close to but not the SBI TT
buying rate the rules ask for. Set `stockwise profile set --residence in` once
instead of passing `--residence`. The lots carry their rupee rate, so
`stockwise tax export in --schedule fa` uses it for Schedule FA.

## The generic CSV

One row per event, a header row first. Dates are `YYYY-MM-DD` (US
`MM/DD/YYYY` and `15-MAR-2024` also work); numbers may carry `$` and commas.

| Column | Used by | What it holds |
|---|---|---|
| `type` | all | `grant`, `vest`, `espp`, `sale` or `scheduled` |
| `symbol` | all | The ticker, e.g. `GOOGL` |
| `date` | all | Grant, vest, purchase or sale date; for `scheduled`, the vest date to come |
| `shares` | all | Shares granted, vested (gross), purchased, sold or to vest |
| `fmv` | vest, espp, sale | FMV per share at vest or purchase (for a sale: of the lot sold) |
| `withheld` | vest, espp | Shares withheld or sold for tax |
| `net_shares` | vest, espp | Shares deposited (default: `shares` less `withheld`) |
| `cover_price` | vest, espp | Price the withheld shares were sold at (sell-to-cover) |
| `price` | espp, sale | Price paid per share (ESPP) or sale price per share |
| `purchase_price` | sale | ESPP price paid for the lot sold |
| `offering_date` | espp, sale | ESPP offering (grant) date, Form 3922 box 1 |
| `offering_fmv` | espp, sale | FMV on the offering date, box 3 |
| `discount_pct` | espp, sale | Plan discount, e.g. `15` |
| `grant_price` | espp, sale | Price as if bought on the offering date, box 8 |
| `acquired` | sale | Vest or purchase date of the shares sold |
| `plan` | grant, sale | `rsu` or `espp` |
| `fees` | sale | Commissions and fees, in total |
| `reported_basis` | sale | Basis per share on your Form 1099-B |
| `sell_to_cover` | sale | `yes` for a sale that paid the tax at vest |
| `grant_id` | all | The award number |
| `currency` | all | Default `USD` |
| `inr_rate` | vest, espp, sale | Rupees per unit of `currency` that day (your payslip's rate) |

`type`, `symbol`, `date` and `shares` are required; leave other cells empty
when they do not apply. A `vest` row dated after today with no `fmv` counts as
a vest to come.

```text
type,symbol,date,shares,fmv,withheld,cover_price,price,offering_date,offering_fmv,discount_pct,acquired,plan,reported_basis
vest,ACME,2024-02-15,100,152.40,37,152.10,,,,,,,
espp,ACME,2024-06-28,18.5,170.00,,,127.50,2024-01-02,150.00,15,,,
sale,ACME,2025-03-03,40,,,,190.00,,,,2024-02-15,rsu,0
scheduled,ACME,2027-02-15,25,,,,,,,,,,
```

## Next

- Every option: [commands reference](commands.md#equity-compensation).
- Your tax for the year: [File your Indian capital-gains tax](guide-tax.md).
- Everything outside the portfolio: [Track your net worth](guide-networth.md).

StockWise is for education and information. These figures are arithmetic on
your records under the rules cited; they are not tax advice. Check them
against your Form W-2, 1099-B and 3922 (US) or Form 16 and 12BA (India) and a
tax professional. See the [disclaimer](disclaimer.md).
