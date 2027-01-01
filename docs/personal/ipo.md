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
`invalid_input` errors via `bail_invalid!` when input is invalid or an IPO ID
is missing.

## Storage

Imported records are stored in `ipos.json` inside StockWise's data folder
(`STOCKWISE_DATA_DIR` moves it automatically).

## Post-Listing & Anchor Lock-In Radar

When built with `--features personal`, recently listed IPOs and their 30-day
(50% anchor) and 90-day (remaining anchor) lock-in expiry dates appear in:

- `stockwise dashboard` ("Recent IPOs & Anchor Lock-In Radar" section)
- `stockwise tui` (status bar summary when an expiry is upcoming or recent)
