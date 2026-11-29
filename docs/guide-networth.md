# Track your net worth

Most of your money is probably not in listed shares. It sits in a savings
account, fixed deposits, a provident fund, a 401(k) or an ISA, gold, a flat,
and against it there may be a home loan. This guide adds those to StockWise by
hand, so `stockwise networth` shows one balance sheet: your portfolios at live
prices plus everything else, in one currency, split by asset class.

Nothing connects to a bank or a broker. The ledger is a local file,
`networth.json`, next to `portfolio.json` in your data folder, written
atomically and readable only by you.

You need: nothing. A portfolio is optional; see [Import your
trades](guide-portfolio.md) if you want your shares and funds counted too.

## 1. Add what you own

Each line is a kind, a name you will recognise and the amount. Amounts take
Indian units (`50k`, `4.5L`, `2cr`, `1,20,000.50`).

```bash
stockwise networth add bank "SBI savings" 1.2L
stockwise networth add fd "HDFC FD" 2L --rate 7.25 --maturity 2027-03-31
stockwise networth add ppf "PPF SBI" 4.5L --rate 7.1 --start 2026-04-01 --maturity 2031-04-01
stockwise networth add epf "EPF" 6.8L --rate 8.25
stockwise networth add sgb "SGB 2023-24 IV" 63000 --start 2024-02-21
stockwise networth add gold-physical "Jewellery" 3L
stockwise networth add real-estate "Flat, Pune" 85L
```

```text
  ✓ Added #2 HDFC FD (Fixed deposit, fixed income): ₹2,00,000.00 at 7.25% compounded quarterly from 2026-11-30, matures 2027-03-31
```

The amount is the balance on `--start`, which defaults to today. For a PPF or
EPF account, take the balance from your passbook and its date as `--start`.

A few kinds fill in their own terms:

- **PPF** compounds the PPF way (`fy`, below) and matures 15 financial years
  after the year `--start` falls in. For an account you opened years ago, pass
  the maturity date on your passbook with `--maturity`.
- **SGB** carries its 2.5% coupon, paid out twice a year, and matures 8 years
  after `--start` (use the issue date). Its value follows gold, so it counts as
  gold, at the amount you enter. SGBs you hold in your demat account are priced
  live by `portfolio` instead; don't enter those twice.
- **RD**: the amount is the monthly instalment.

Outside India the same works with the local accounts. Their currency follows
the account (USD for a `401k`, GBP for an `isa`, CAD for an `rrsp`):

```bash
stockwise networth add 401k "Fidelity 401k" 85000
stockwise networth add roth-ira "Roth IRA" 42000
stockwise networth add hysa "Ally savings" 15000 --rate 4.2 --currency usd
stockwise networth add isa "Vanguard ISA" 20000
```

`stockwise networth kinds` lists every kind, its asset class, its currency and
how its rate compounds.

## 2. Add what you owe

```bash
stockwise networth add mortgage "Home loan" 45L
stockwise networth add credit-card "HDFC card" 32000
```

A loan is carried at the outstanding balance you enter. StockWise does not run
your EMI schedule, so update the balance now and then:

```bash
stockwise networth edit 8 --amount 44.2L    # 8: the loan's number in `networth list`
```

A new amount is taken as of today unless `--start` gives its date. That keeps
interest already in the new balance from being counted again.

## 3. See your net worth

```bash
stockwise networth
```

```text
  Net worth · INR · as of 2026-11-30
  Asset class                                   Value    Share
  Listed holdings                       ₹12,22,500.00    10.6%
  Cash & bank                            ₹1,20,000.00     1.0%
  Fixed income                           ₹2,00,000.00     1.7%
  Retirement & tax-advantaged           ₹11,51,300.00    10.0%
  Gold                                   ₹3,63,000.00     3.1%
  Real estate                           ₹85,00,000.00    73.5%
  ────────────────────────────────────────────────────────────
  Gross assets                        ₹1,15,56,800.00
  Liabilities                          -₹45,32,000.00
  Net worth                             ₹70,24,800.00
  Liquid net worth                     -₹31,89,500.00

  Portfolios
  default        ₹12,22,500.00 live prices · 2 holdings

  Ledger
    # Name           Kind                      Value            In INR  Status
    1 SBI savings    bank               ₹1,20,000.00      ₹1,20,000.00  fixed
    2 HDFC FD        fd                 ₹2,00,000.00      ₹2,00,000.00  accruing 7.25% quarterly, matures 2027-03-31
    3 PPF SBI        ppf                ₹4,71,300.00      ₹4,71,300.00  accruing 7.1% fy, matures 2031-04-01
    5 SGB 2023-24 IV sgb                  ₹63,000.00        ₹63,000.00  pays out 2.5%, matures 2032-02-21
    8 Home loan      mortgage         -₹45,00,000.00    -₹45,00,000.00  fixed
  ...
```

Below the totals come each portfolio (live prices, or cost basis when prices
can't be fetched) and each ledger item with its value, the value in the base
currency and its status: `accruing` with its rate, `pays out`, `matured`, or
`fixed` for an item without a rate.

What the lines mean:

- **Gross assets**: your portfolios plus every ledger asset.
- **Net worth**: gross assets less every liability.
- **Liquid net worth**: what you could have within days, less every liability.
  Liquid assets are listed holdings, cash and bank, T-bills, gilts and NS&I,
  the wrappers you can withdraw from freely (ISA, TFSA, NISA, NPS Tier II) and
  any deposit on or after its maturity. FDs before maturity, provident funds,
  locked retirement accounts, gold you hold and property are not liquid. A home
  loan usually makes liquid net worth negative; that is expected.

Totals are in the market's currency (INR, or USD with `-m us`). Choose another
with `--base`:

```bash
stockwise networth --base usd
```

An item in another currency is converted at today's exchange rate. If no rate
can be fetched, it is listed under "Not in the totals" and left out, never
added at a guessed value.

All your portfolios count: the default one and every named one. To count one
only, name it:

```bash
stockwise networth --portfolio long-term
```

## 4. Look ahead with `--as-of`

Deposits and provident funds grow at their rate. `--as-of` values the ledger on
another date, for example the day the FD matures:

```bash
stockwise networth --as-of 2027-03-31
```

Portfolios and exchange rates stay at today's values; the report says so.

How interest is worked out:

| `--compounding` | Used by default for | How |
|---|---|---|
| `quarterly` | `fd`, `rd`, `bank` | Each whole quarter from `--start` adds rate ÷ 4; a part quarter earns simple interest on its days ÷ 365 (the Indian bank convention) |
| `annual`, `half-yearly`, `monthly` | `gic`, `i-bond`, `cd`, `hysa`, retirement accounts | The same with 1, 2 or 12 periods a year |
| `simple` | `t-bill` | Amount × rate × days ÷ 365 |
| `fy` | `ppf`, `epf`, `vpf` | Interest for each month on the balance, added every 31 March; for PPF a month counts only when the money is in by the 5th |
| `payout` | `sgb`, `gilt`, `nsi` | Interest is paid out; the value stays at the amount |

Nothing accrues after maturity. A matured item is valued at maturity, counts as
liquid and is flagged until you edit or remove it.

## 5. Keep it up to date

```bash
stockwise networth list
stockwise networth edit 4 --amount 7.1L --start 2026-04-01
stockwise networth edit 2 --rate none
stockwise networth remove 2
```

`networth list` works offline and shows every item with its number, terms and
value today. Numbers are never reused, so `remove 2` can't hit a newer item.

## Use it in scripts

```bash
stockwise networth --json | jq '{net_worth, liquid_net_worth}'
stockwise networth --json | jq '.by_class[] | {class, allocation_percent}'
stockwise networth list --csv > networth.csv
```

The JSON fields are listed in the [commands reference](commands.md#net-worth).

## Next

- Every option: [commands reference](commands.md#net-worth).
- Your listed holdings in detail: [Import your trades](guide-portfolio.md).
- Put new money where you are underweight: [Rebalance](guide-rebalance.md).

StockWise is for education and information. Net worth is arithmetic on the
numbers you enter; it is not financial advice. See the
[disclaimer](disclaimer.md).
