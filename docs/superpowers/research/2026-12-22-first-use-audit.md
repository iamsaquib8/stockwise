# First-use audit: four visitors (2026-12-22)

Code: `plan/road-to-1.0` debug build (0.9.0), run in a throwaway HOME. README on `origin/main` differs only in command-table and symbol notes.

**Verdict.** The headline screen is broken (the desk watchlist is always empty), and everything outside the README still sells the deleted app.

## What every visitor sees
- Description, topics and the site still promise portfolios, XIRR and tax (`gh repo view`; site HTML).
- No custom social preview; `assets/social-preview.png` is also the old app.
- README first screen: banner, badges, one dense sentence, no screenshot or GIF, then `cargo install --path .` with no clone step. No mention of `install.sh`, release downloads or Docker.
- Release page: v0.8.2 (old app); tagged release runs shown are red.

## The four visitors
**Terminal watchlist.** Today `cargo install`, `install.sh` or Docker give 0.8.2, the old app. On 0.9: `stockwise -w AAPL,BTC-USD` shows `Syms: 0` for 25 s; `watch` works but has no change % or currency; `watch BTC` returns a $19.74 US ticker. Stops at the empty desk. Would star a working, good-looking desk with a GIF.

**Crypto/US backtester.** Same install. Tries `watch BINANCE:BTCUSDT` (failed: Binance unreachable from this network), `backtest sma-cross --symbols AAPL`, `--symbols BTC-USD` (0 trades). Stops at 0.04% (known). Would share a result that compares with buy-and-hold on a realistic size.

**Indian trader.** `watch RELIANCE TCS NIFTY` fails all three (only RELIANCE gets a suggestion); `RELIANCE.NS` works; `order buy RELIANCE.NS 10 --dry-run` shows a good charge breakdown, headed `[validated-phase-3-pending]`. Broker login untested. Would share the charges and breakeven view.

**AI-tool developer.** `mcp` initialize, 15 annotated tools, 2 resources, loopback HTTP and `connect --list` (14 hosts) all work. But the only install is a source build (no npm; registry entry still to publish), and published crate and image are 0.8.2. Would star a one-line install with a copyable MCP snippet.

## Would 0.9 install?
- **Binaries: probably.** Recent CI and packaging PR runs are green (macOS, Linux, Windows; Linux x86_64 and Android packaging). No release dry run on 0.9 code; aarch64 Linux and x86_64 macOS are unproven.
- **crates.io: at risk.** Seven workspace crates are new (six checked return 404). The loop waits 30 s; crates.io's new-crate limit (from memory: burst 5, then 1 per 10 min; verify) would stop it midway. The loop is not rerunnable: 0.8.1 failed on "already exists".
- **Homebrew:** tap holds only `domq.rb`; job skips without `HOMEBREW_TAP_TOKEN` (presence unknown).
- **Scoop:** manifest attached to releases; no bucket. **winget/AUR:** manual. **GHCR:** tags up to 0.8.2.

## Findings
Visitors: T terminal, B backtester, I Indian, D developer.

| What | Evidence | Who | Sev | Effort |
|---|---|---|---|---|
| Desk watchlist always empty; cannot select a second symbol | `Syms: 0` after 25 s, `j` no effect. `src/cli/runtime.rs:1389,1397` make `rows: Vec::new()`; `stockwise-tui/src/app.rs:516` only updates rows. Fixtures fill them (`lib.rs:176`) | T,I,B | blocker | S |
| No 0.9 release; every channel gives old app | `gh release list`; crates.io max 0.8.2 | all | blocker | M |
| Public face sells deleted app | description, topics, site, social PNG, `assets/demo.tape` (`stockwise quote`) | all | high | S |
| README install needs a clone it never mentions; no binary path | README quickstart | all | high | S |
| Bare crypto/India names give wrong asset or 404 | `watch BTC ETH SOL DOGE`: 19.74, 14.03, two errors; `watch TCS NIFTY`: 404; exit 0 | T,B,I | high | M |
| No change % or currency in `watch` | table: LAST BID ASK SPREAD | T,I | medium | S |
| Piped output panics | `--csv vault ls \| head`: "Broken pipe", exit 101 | T,D | medium | S |
| No-TTY start panics | `stockwise </dev/null`: ratatui panic | D | low | S |
| Internal labels leak | `[validated-phase-3-pending]`; `venue test`: `phase-4` | I | medium | S |
| 18-decimal money | `Final Equity : 100035.350986656189082340` | B,I | medium | S |
| `[[lots]]` only counted; `[display]` ignored | `runtime.rs:1111`; no use of `cfg.display` found | T | medium | S/M |
| Sell with no position opens a short silently | `order sell TSLA 1`: FILLED | B,I | low | S |
| Raw Yahoo JSON in errors | `watch ZZZZNOTREAL` | T | low | S |
| Binance failure says only "connection failed" | first README symbol | B | low | S |
| Known, lanes fixing: 1-share backtest, silent refusals, `run` bar count, stuck paper orders, 500-bar cap, old docs | task brief | all | high | - |

Worked well: offline `statusbar` marks stale data; `--json` errors; config errors; vault pull/verify/record; data files 0700/0600.

## Ten changes, best effect for effort (in order)
1. Fill desk rows from group symbols; add a test through `run_tui`'s state (S).
2. Release 0.9; first make crate publishing resumable and rate-limit safe, and dry-run all targets (M).
3. Replace description, topics, site landing and social image; upload it (S).
4. README top: desk GIF, then one-line binary install (S).
5. Resolve BTC/ETH/TCS/NIFTY, or refuse with a suggestion (M).
6. Add change % and currency to `watch` (S).
7. Backtest output: realistic size, buy-and-hold, rounded money (with the current lane) (M).
8. Copy-paste MCP block plus MCP directory listings (#242) (S).
9. Remove phase labels, broken-pipe and TTY panics (S).
10. Publish the Homebrew formula (S).

## README claims
**False**
- "5-Second Quickstart": a source build, and fails without a clone.
- Desk "Watchlist & Multi-Lot P&L": watchlist empty; config lots unused by it.
- "9 Commands": `--help` lists 10 besides `help`.
- Sample config implies `[display]` and `[[lots]]` do something beyond a count.
- crates.io badge leads to a different product (until release).

**Unproven (not tested)**
- Authenticated connectors for 7 brokers, incl. native IBKR (#269 open).
- Live execution gating; credentials never appear in logs or responses.
- Keyless Binance feed (unreachable here).
- "All workspace tests run offline" (no cargo run).

## Issues (`gh issue list`, 51 open)
Body read:
- **Close:** #223 (lists removed commands; JSON errors shipped).
- **Merge:** #54 + #388 into one symbol-resolution issue (both cite removed commands); #381 into #338.
- **Rewrite:** #408 (formats shipped; relies on removed `worker`), #169 (says crates.io has 0.5.0), #262 ("about 25 commands"), #278 (funds), #23 (tape uses removed `quote`).

Titles only, check before acting:
- #199, #272 under #281; #233 overlaps #169; #395, #401, #487 (ML); #394, #480, #481 (optimizer/simulator); #383, #483 (L2 views); #174 partly done (provenance step exists).
