# Dashboard Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `stockwise dashboard` opens a private, read-only page that says how your money did today, why, and what needs attention.

**Architecture:** A pure module in the engine turns facts into sentences. The command line gathers the facts and serves finished HTML on `127.0.0.1`. A small script refreshes the page.

**Tech Stack:** Rust 1.97, `rust_decimal`, `axum` and `getrandom` (both already in `Cargo.lock`), plain HTML, CSS and JavaScript.

**Spec:** `docs/superpowers/specs/2026-12-22-dashboard-design.md`. Approved look: `dashboard-mockups.html` in the shared notes, "Web page".

## Global Constraints

- Money is `Decimal`. `f64` only for ratios and chart points.
- Two currencies are added only through `FxRates::convert`. Paper and real holdings never share a total.
- No new crate that is not already in `Cargo.lock`. No outside files on the page.
- Only `GET`. Bind `127.0.0.1` only. Default port 8788.
- Thresholds: 80% of a limit, 40% of the total, 3% in a day, 20% below cost, 10% invested, PBO 50%.
- Tests run offline. No ticket numbers in code comments; comments only where intent is not obvious.
- Tests: `slotcargo.py +nightly test`. Lint and format: `+stable`, clippy with `--ignore-rust-version -D warnings`.
- Each task ends with a local commit and a `changelog.d/` entry if a user can notice it. Nothing is pushed.

## Review Focus

1. The clock passes midnight in India while New York is open: Indian prices are "yesterday's", US ones are "today's". Pinned in Task 1.
2. The biggest holding moves against the total (the total is up, the largest move is down): the headline names the holding that explains the direction. Pinned in Task 2.
3. Nothing moved, or only one holding: no "everything else added ₹0". Pinned in Task 2.
4. Two terminals run `dashboard` at once: the second says the port is taken and names `--port`. Pinned in Task 5.
5. `stockwise.toml` is saved half-written while the page is open: the page keeps the last good content and shows a Fix. Pinned in Task 4.

## Files

| File | Responsibility |
|---|---|
| `src/cli/exchange_time.rs` (new) | Which clock and date an instrument's exchange uses |
| `crates/stockwise-engine/src/insights.rs` (new) | Facts in, sentences and rules out |
| `src/cli/dashboard/mod.rs` (new) | The command: options, key, opening the browser |
| `src/cli/dashboard/facts.rs` (new) | Config, prices, paper account and last test into `Facts` |
| `src/cli/dashboard/server.rs` (new) | Routes, request checks, headers, one shared refresh |
| `src/cli/dashboard/page.rs`, `app.css`, `app.js` (new) | The HTML, its look, refresh and keys |
| `src/cli/last_test.rs` (new) | Save and read the latest backtest |
| `src/cli/run.rs`, `portfolio.rs`, `report.rs`, `mod.rs`, engine `paper.rs` | Small additions named in the tasks |

---

### Task 1: The date of a price

**Files:** create `src/cli/exchange_time.rs`; modify `src/cli/run.rs` (move `time_zone` out, unchanged), `src/cli/portfolio.rs`.

**Produces:**
- `pub(super) fn time_zone(id: &InstrumentId) -> TzRule`, as today
- `pub(super) fn local_date(id: &InstrumentId, ts_ns: i64) -> NaiveDate`
- `Holding.price_ts_ns: Option<i64>`, copied from `Row.ts_ns`

`time_zone` answers UTC for Asia, which is right for `run` and wrong for dates. `local_date` uses fixed offsets first: `NS`/`BO` 330 minutes, `HK`/`SI`/`SS`/`SZ`/`TW` 480, `T`/`KS`/`KQ` 540, then `time_zone`.

- [ ] Test `an_indian_price_is_yesterdays_after_midnight_in_india`: at 2026-12-22 19:30 UTC, `local_date(RELIANCE.NS, now)` is 23 December, its 10:00 UTC price is 22 December, and AAPL's now and 19:29 UTC price are both 22 December.
- [ ] Test `a_holding_carries_the_time_the_market_made_its_price`.
- [ ] Run them, see them fail, implement, see them pass with all `run` and `portfolio` tests.
- [ ] Commit: `refactor(cli): share exchange clocks and keep the time of each price`

### Task 2: What changed, and why

**Files:** create `crates/stockwise-engine/src/insights.rs`; export it in `lib.rs`.

**Produces:**
```rust
pub enum Day { Today, Date(NaiveDate) }                       // of one price, at its exchange
pub enum Unpriced { NotFound, NoPrice, Silent { secs: i64 }, UnknownCurrency }
pub struct HoldingFact { pub symbol: String, pub currency: Option<Currency>, pub qty: Decimal,
    pub price: Result<PriceFact, Unpriced>, pub cost: Decimal, pub index: Option<IndexMove> }
pub struct PriceFact { pub last: Decimal, pub prev: Option<Decimal>, pub age_secs: i64, pub day: Day,
    pub over_24h: bool }
pub struct IndexMove { pub name: String, pub pct: Decimal }
pub struct Rate { pub from: Currency, pub rate: Decimal, pub age_secs: i64 }   // into `base`, current only
pub struct Changes { pub headline: String, pub detail: String, pub groups: Vec<Group> }
pub struct Group { pub title: String, pub currency: Currency, pub bars: Vec<Bar> }
pub struct Bar { pub symbol: String, pub amount: Option<Decimal>, pub why: String }  // None: left out
pub fn changes(holdings: &[HoldingFact], base: Currency, rates: &[Rate]) -> Changes;
pub fn money(amount: Decimal, currency: Currency) -> String;  // ₹7,75,931 and $6,486 and $61.25
```
`money` shows two decimals under 1,000 for currencies other than INR, none otherwise, and groups rupees the Indian way.

The headline's lead is the largest change with the same sign as the total. The rest is `total - lead`, rounded only for display.

- [ ] Tests, with the numbers of 22 December 2026 (RELIANCE 100 at 1235 from 1235.5, TCS 20 at 2533 from 2513.7, NVDA 10 at 135.315 from 141.44, AAPL 15 at 342.19 from 342.01, rate 92.78):
  - `the_headline_names_the_change_and_its_cause`: `Down ₹5,096 today. NVDA took off ₹5,683; everything else added ₹587.`
  - `the_bars_add_up_to_the_total`: exact `Decimal` equality before rounding.
  - `two_currencies_without_a_rate_get_two_sentences`: `US shares are down $58.55 today. Indian shares are up ₹336.` and two groups.
  - `the_lead_explains_the_direction_even_if_another_move_is_larger`
  - `one_holding_has_no_everything_else`: `Down ₹5,683 today, all from NVDA.`
  - `no_change_says_so`: `No change today.`
  - `prices_from_one_earlier_day_name_it`: `Down ₹5,096 on Friday.`; from two different days: `Down ₹5,096 in each market's latest session.`
  - `a_holding_without_a_price_is_named_and_not_counted`: the detail ends `without NVDA`, the bar has `amount: None`.
  - `a_coin_says_24_hours`
  - `rupees_are_grouped_the_indian_way`: 775931.08 gives `₹7,75,931`; 100000 gives `₹1,00,000`; -50 gives `₹50`.
- [ ] Fail, implement, pass. Commit: `feat(engine): say what changed today and why`

### Task 3: What needs attention

**Files:** modify `insights.rs`.

**Produces:**
```rust
pub enum Kind { Fix, Limit, Look }
pub struct Insight { pub kind: Kind, pub fact: String, pub compare: String, pub age: String, pub detail: String }
pub enum Trouble { Config { message: String }, Offline { since_secs: i64 }, NoRate { currency: Currency, age_secs: Option<i64> } }
pub fn attention(holdings: &[HoldingFact], base: Currency, rates: &[Rate], troubles: &[Trouble], paper: Option<&PaperFact>) -> Vec<Insight>;
pub struct PaperFact { pub currency: Currency, pub lost_today: Option<Decimal>, pub loss_limit: Decimal,
    pub largest: Option<(String, Decimal)>, pub weight_limit: Decimal, pub stopped: bool }   // largest: percent of equity
```
Order: Fix, Limit, Look; inside a kind the largest amount in `base` first. The caller shows three.

- [ ] One test for each row of the spec's list, at the threshold and just below it (40% shows, 39.9% does not; 3% and 2.99%; 20% and 19.9%; 80% and 79.9%).
- [ ] Tests `urgent_things_come_first`, `one_holding_is_never_too_concentrated`, `nothing_to_say_gives_an_empty_list`, `no_sentence_says_buy_or_sell` (over every fixture).
- [ ] Fail, implement, pass. Commit: `feat(engine): list what needs attention`

### Task 4: Facts and `--json`

**Files:** create `src/cli/dashboard/{mod,facts}.rs`; modify `src/cli/mod.rs`.

**Produces:**
- `Command::Dashboard { port: Option<u16>, no_open: bool }`
- `struct View { changes: Changes, attention: Vec<Insight>, paper: Option<PaperFact>, test: Option<LastTest>, next: Vec<Next>, markets: Vec<Market>, state: State, made_at: i64 }`, serialisable
- `enum State { FirstRun, Loading, Offline { since: i64 }, Ready }`
- `struct Sources { pub config: PathBuf, pub cache: PathBuf, pub paper: PathBuf, pub last_test: PathBuf }`
- `async fn gather(sources: &Sources, feed: Option<Arc<dyn MarketFeed>>, now: i64) -> View`; `None` reads saved prices only

Uses `portfolio::{declared_positions, report}` and `statusbar::{load, cache_path}`. Indices `^GSPC` and `^NSEI` are always asked for. `paper` and `test` stay `None` until Tasks 7 and 8.

- [ ] Tests with a fake feed: first run, one symbol not found, feed down with saved prices, no saved prices, old rate, and `a_half_written_config_keeps_the_last_good_one`.
- [ ] Test `dashboard_json_prints_once_and_exits`.
- [ ] Fail, implement, pass; add the command to `docs/commands.md`. Commit: `feat(cli): add dashboard --json`

### Task 5: The private server

**Files:** create `src/cli/dashboard/server.rs`; modify `Cargo.toml` (`axum`, `getrandom`).

**Produces:** `fn router(key: String, port: u16, state: Shared) -> axum::Router`; routes `GET /k/{key}/`, `/k/{key}/content`, `/k/{key}/app.css`, `/k/{key}/app.js`; everything else 404. `fn load_key(path: &Path) -> Result<String>` (32 random bytes as hex, owner-only file).

- Refuse with 403: a `Host` other than `127.0.0.1:{port}` or `localhost:{port}`; `Sec-Fetch-Site: cross-site`, unless it is `Sec-Fetch-Mode: navigate` to the page itself.
- Headers on every answer: `Content-Security-Policy: default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`, `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff`, `Cross-Origin-Resource-Policy: same-origin`.
- One refresh at a time behind a `tokio::sync::Mutex`; the others wait for its result.
- The browser gets an owner-only `open.html` in the data folder that forwards to the address.

- [ ] Tests on a real local socket: wrong key, wrong host, other site's request, opening from the forwarding file, `POST`, the headers, `ten_requests_at_once_ask_the_feed_once`, `the_key_file_is_private_and_kept`, `a_taken_port_names_the_option`, `the_browser_command_does_not_contain_the_key`.
- [ ] Fail, implement, pass. Commit: `feat(cli): serve the dashboard to this computer only`

### Task 6: The page

**Files:** create `src/cli/dashboard/{page.rs,app.css,app.js}`.

**Produces:** `fn page(view: &View) -> String`, `fn content(view: &View) -> String` (what `/content` returns). Bars and meters are SVG, because the security policy forbids inline styles.

`app.js`, under 120 lines: fetch `content` every 5 seconds while visible, swap it, keep open lines, focus and scroll; `j` `k` `Enter` `r` `?`; copy; after two failures show "StockWise has stopped" and dim the page.

- [ ] Tests on the HTML: one for each hard state in the spec; `text_from_outside_is_escaped`; `every_change_has_a_sign_and_an_arrow`; `holdings_are_marked_as_typed_in`; `the_page_names_no_outside_address`; `the_page_says_it_is_not_advice`.
- [ ] Fail, implement, pass.
- [ ] Look at it at 1360, 760 and 380 px in light and dark next to the mockup. Fix what differs. Commit: `feat(cli): draw the dashboard`

### Task 7: The last backtest

**Files:** create `src/cli/last_test.rs`; modify `src/cli/report.rs` or its caller in `runtime.rs`, `insights.rs`, `page.rs`.

**Produces:** `struct LastTest { strategy, symbols, from, to, tested_at, return_pct, hold_pct, index: Option<(String, f64)>, invested_pct, pbo: Option<f64>, max_drawdown_pct: Option<f64>, no_trades: Option<String>, command, curves: Vec<(String, Vec<(i64, f64)>)> }`; `fn save(path, &LastTest) -> io::Result<()>`; `fn read(path) -> Option<LastTest>`; `insights::strategy(&LastTest) -> (String, String, String)` (answer, comparison, luck).

- [ ] Tests: `a_tiny_test_is_called_too_small_to_compare` (0.1% invested), 10% exactly compares, ahead, behind, no trades, `pbo_of_half_is_probably_luck`, no luck check, several symbols leave out the largest fall, `a_failed_save_does_not_fail_the_backtest`, a damaged file reads as `None`, curves have at most 200 points.
- [ ] Fail, implement, pass. Commit: `feat(cli): keep the last backtest for the dashboard`

### Task 8: Paper limits (after `fix/394-daily-loss-today` is merged)

**Files:** modify engine `paper.rs`, `risk_gate.rs`, `facts.rs`, `page.rs`.

**Produces:** `PaperBackplane::open_read_only(path: &Path) -> Result<Option<Self>, EngineError>` with SQLite's read-only flag: `None` if there is no file, an error naming the format if it is not the current one. `pub fn position_weight_pct(notional: Decimal, equity: Decimal) -> Option<Decimal>`, taken out of `check_order` and used by both.

- [ ] Tests: `a_visit_leaves_the_paper_file_unchanged` (bytes and folder listing), `no_paper_file_stays_no_paper_file`, `an_old_format_is_named_not_migrated`, `the_panel_and_the_risk_check_agree_at_the_limit`, a position without a price says it is waiting, waiting orders stay waiting.
- [ ] Fail, implement, pass. Commit: `feat(cli): show paper limits on the dashboard`. Tell session `local_570255f9`.

### Task 9: Finish

- [ ] Time the first page in a release build with an empty network: under 200 ms. Record the number.
- [ ] Delete `web/`. Check with `git grep` that nothing names it.
- [ ] Docs: `docs/commands.md`, a short `docs/dashboard.md`, changelog.
- [ ] `ci-local.sh`, then one independent review of the whole branch.
- [ ] Record the dashboard GIF for the README from the real page with sample holdings.
