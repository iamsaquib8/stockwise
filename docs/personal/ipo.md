# Experimental IPO Analysis & Anchor Lock-In Tracker (`--features personal`)

This feature is opt-in and **disabled in default public builds**. Build with
`cargo build --features personal` (or `--all-features`) to enable it.

> Educational and factual data only. StockWise never emits apply/avoid
> recommendations, price targets, or unverified grey market premium (GMP)
> claims.

## Commands

```bash
# Import IPO records from a local TOML (`[[ipos]]`) or CSV file
stockwise ipo import ipos.toml
stockwise ipo import ipos.csv --format csv

# List upcoming, open, closed, or listed IPOs
stockwise ipo list
stockwise ipo list --status listed --market nse_mainboard --avoid-lockin-days 15
stockwise ipo list --json
stockwise ipo list --csv

# Inspect one IPO in detail
stockwise ipo show acme-tech-2026 --json

# Objective valuation vs listed peers stored in figures.json
stockwise ipo analyze acme-tech-2026
stockwise ipo analyze acme-tech-2026 --peer TCS.NS,INFY.NS --avoid-lockin-days 30 --json
```

All commands support global `--json` and `--csv` output and return coded
`invalid_input` errors when user input is invalid or an IPO ID is missing.
Storage I/O errors preserve their underlying `io` / `not_found` codes.

`stockwise ipo show <id> --csv` outputs a single row using the same column
schema as `stockwise ipo list --csv`:
`id,name,market,status,currency,open_date,close_date,listing_date,price_band_low,price_band_high,lot_size,min_retail_investment,fresh_issue_pct,ofs_pct,qib_sub,nii_sub,retail_sub,total_sub,lockin_30d,lockin_90d,in_guardrail_window`.

`stockwise ipo analyze <id> --csv` outputs:
`id,name,market,band_low_pe,band_high_pe,band_low_pb,band_high_pb,peer_count,peer_median_pe,pe_premium_pct_high,fresh_issue_pct,ofs_pct,in_guardrail_window`.

For Indian SME boards (post-July 2025 SEBI rule), minimum retail investment
reflects 2 lots. For anchor lock-in schedules, 30-day and 90-day expiries count
from `allotment_date` when provided, or fall back to `listing_date` (marked as
estimated) when `allotment_date` is omitted.

## Storage

Imported records are stored atomically in `ipos.json` inside StockWise's data
folder (`STOCKWISE_DATA_DIR` moves it automatically).

## Post-Listing & Anchor Lock-In Radar

When built with `--features personal`, recently listed IPOs and their 30-day
(50% anchor) and 90-day (remaining anchor) lock-in expiry dates appear in:

- `stockwise dashboard` ("Recent IPOs & Anchor Lock-In Radar" section)
- `stockwise tui` (status bar summary when an expiry is upcoming or recent)
