# Experimental personal features (`--features personal`)

> **Not tax advice.** Everything under `--features personal` is strictly educational lot math and
> portfolio awareness. Verify holding periods, exemptions, tax rates, and broker charges with a
> qualified tax professional. See [DISCLAIMER.md](../DISCLAIMER.md).

StockWise ships optional personal-portfolio helpers inside `crates/stockwise-personal` behind the
`personal` Cargo feature. It is **off in default builds and releases**, so public builds stay focused
on core trading, vault, backtesting, and paper-trading workflows.

## Build with personal features

```bash
cargo build --features personal
```

## Tax-lot & STCL/LTCG harvester (`stockwise holdings tax`)

Reconstructs open and closed FIFO lots from your imported Groww, Zerodha, and CSV trades
(`stockwise holdings trades`), adjusts open lots for splits and bonuses, and summarizes an Indian
financial year (April 1 – March 31):

```bash
stockwise holdings tax --fy 2026-27
stockwise holdings tax --fy 2026-27 --as-of 2027-03-15 --offline
stockwise holdings tax --fy 2026-27 --json
stockwise holdings tax --fy 2026-27 --csv
```

What it reports:

- **Realized FY summary**: STCG/STCL, LTCG/LTCL, net ST and net LT, and remaining ₹1.25L annual
  LTCG exemption headroom (Section 112A default).
- **STCL harvest candidates**: unrealized short-term loss lots (≤ 365 days) ranked by harvestable
  loss with educational reference tax impact and exact Groww/Zerodha round-trip delivery charges.
- **LTCG headroom candidates**: unrealized long-term gain lots (> 365 days) with suggested whole
  shares that fit inside remaining exemption headroom, plus exact round-trip delivery charges so you
  can compare net benefit before deciding anything.
- **Pre-March 31 alert**: within 45 days of financial year end, the report and `dashboard` surface a
  reminder note when remaining LTCG headroom or STCL candidates exist.

### Flags

- `--fy <YYYY-YY>`: financial year to summarize (default: current Indian FY in IST).
- `--as-of <YYYY-MM-DD>`: date for holding-period and unrealized calculations.
- `--broker <groww|zerodha|csv>`: default broker price list for charge previews on CSV trades.
- `--long-term-days <N>`: days strictly above which a lot is long-term (default: `365`).
- `--ltcg-exemption <AMOUNT>`: annual LTCG exemption amount in INR (default: `125000`).
- `--stcg-rate <PERCENT>`: educational reference STCG rate (default: `20`).
- `--ltcg-rate <PERCENT>`: educational reference LTCG rate (default: `12.5`).
- `--offline`: skip live quote and split lookups and use last imported trade prices.
