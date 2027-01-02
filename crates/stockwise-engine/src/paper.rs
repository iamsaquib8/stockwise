//! SQLite WAL-backed `PaperBackplane` persisting cash balances, orders, and fills.

use crate::benchmark::display_money;
use crate::costs::CostModel;
use crate::error::{EngineError, RiskRejectReason};
use crate::fill::{Match, match_price, price_quote};
use crate::ledger::PortfolioLedger;
use crate::paper_copy;
use crate::paper_rename::Renamed;
use crate::paper_splits::{self, StoredFill};
use crate::paper_units;
use crate::session::Broker;
use crate::sim::{FillTiming, NewPrice, OpenOrder, OrderTerms, SimBroker, WaitingOrder};
use crate::today::{
    CLOCK_SKEW_NS, DayStart, PriceDate, QuoteDate, SeenPrice, StartPrice, TradingDay, after_close,
    event_day, order_day, session_day, utc_day_index, within_day,
};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use stockwise_bus::{Clock, Kind, Notice, WallClock, notice};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Position, Price, Qty, RiskLimits, Side, SplitRatio, StartingCash, private_fs,
};

const PRAGMAS_SQL: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS cash (
    currency TEXT PRIMARY KEY,
    amount   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS orders (
    client_order_id TEXT PRIMARY KEY,
    venue_order_id  TEXT NOT NULL,
    instrument      TEXT NOT NULL,
    side            TEXT NOT NULL,
    qty             TEXT NOT NULL,
    order_type      TEXT NOT NULL,
    tif             TEXT NOT NULL,
    status          TEXT NOT NULL,
    ts_ns           INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS fills (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    client_order_id TEXT NOT NULL,
    venue_order_id  TEXT NOT NULL,
    instrument      TEXT NOT NULL,
    side            TEXT NOT NULL,
    fill_price      TEXT NOT NULL,
    fill_qty        TEXT NOT NULL,
    fee_amount      TEXT NOT NULL,
    fee_currency    TEXT NOT NULL,
    ts_ns           INTEGER NOT NULL
);
"#;

/// Stored in the file as `PRAGMA user_version`. Files from before it was used have 0.
const SCHEMA_VERSION: i64 = 7;

/// `booked_ns` is the time a fill counts at for the daily loss limit. A fill from a bar is dated at
/// the bar's open. Until version 3 it was booked at the close, which can be the next day.
///
/// Unfilled `Day` orders end here. The program that stored them never ended or filled one, so their
/// day can be long over.
///
/// The other columns are what a waiting order needs to fill later. They are empty for orders that have ended and
/// for those stored by an older version, which may still be running on the same file.
const MIGRATE_TO_V1_SQL: &str = r#"
ALTER TABLE orders ADD COLUMN currency TEXT;
ALTER TABLE orders ADD COLUMN cost_model TEXT;
ALTER TABLE orders ADD COLUMN eligible_ns INTEGER;
ALTER TABLE orders ADD COLUMN first_day INTEGER;
ALTER TABLE fills ADD COLUMN booked_ns INTEGER;
UPDATE orders SET status = 'cancelled'
WHERE status IN ('open', 'accepted') AND tif IN ('"Ioc"', '"Fok"', '"Day"');
PRAGMA user_version = 1;
"#;

/// Empty for orders from version 1, whose fills are then checked as if they had been exits.
const MIGRATE_TO_V2_SQL: &str = r#"
ALTER TABLE orders ADD COLUMN limits_checked INTEGER;
PRAGMA user_version = 2;
"#;

/// `trading_day` is the UTC day the daily loss limit is counting, for every process on the file.
/// `day_start` has the price of each holding when a day began, whether that is sure, and the first
/// price of the day if it is not. It is kept for that day and the one before, in case a clock was
/// ahead. `clock_doubts` has the days on which the clock is known to have been wrong. With `direct`
/// set it was seen on the day itself, and the next day is in doubt too: the real day may have been
/// later than the clock showed. `last_prices` has the last market price of every
/// instrument and when it was made, from which the next day's `day_start` is made.
const MIGRATE_TO_V3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS trading_day (
    id  INTEGER PRIMARY KEY CHECK (id = 1),
    day INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS day_start (
    day         INTEGER NOT NULL,
    instrument  TEXT NOT NULL,
    price       TEXT,
    known       INTEGER NOT NULL,
    first_price TEXT,
    PRIMARY KEY (day, instrument)
);
CREATE TABLE IF NOT EXISTS clock_doubts (
    day    INTEGER PRIMARY KEY,
    direct INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS last_prices (
    instrument TEXT PRIMARY KEY,
    price      TEXT NOT NULL,
    day        INTEGER NOT NULL,
    ts_ns      INTEGER NOT NULL
);
PRAGMA user_version = 3;
"#;

/// See `WaitingOrder::closes_only`. Until version 4 a waiting sell that had not been checked against
/// the limits was an exit, and `run` sent no others. It is empty, which means no, for older orders.
const MIGRATE_TO_V4_SQL: &str = r#"
ALTER TABLE orders ADD COLUMN closes_only INTEGER;
UPDATE orders SET closes_only = 1
WHERE status IN ('open', 'accepted') AND side = 'SELL'
  AND (limits_checked = 0 OR client_order_id LIKE 'run-%');
PRAGMA user_version = 4;
"#;

/// Version 5 stores every listing under one name, see [`InstrumentId::canonical`]. Before, one share
/// could be held as `INFY.NS` and as `NSE:INFY`. The fills keep their order, prices and quantities,
/// so positions of the same share become what those fills add up to, and cash does not change.
///
/// An older program that still had the file open can write old names after that, so this runs again
/// whenever the file is opened and has any.
fn merge_names(conn: &Connection) -> Result<(), EngineError> {
    let names = |table: &str| -> Result<Vec<(String, InstrumentId)>, EngineError> {
        let mut stmt = conn.prepare(&format!("SELECT DISTINCT instrument FROM {table}"))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|raw| {
            let raw = raw?;
            let id = raw.parse()?;
            Ok((raw, id))
        })
        .collect()
    };
    let old = |table| -> Result<Vec<_>, EngineError> {
        let all = names(table)?.into_iter();
        Ok(all
            .map(|(raw, id)| (raw, id.canonical().to_string()))
            .filter(|(raw, name)| raw != name)
            .collect())
    };
    if !old("fills")?.is_empty() {
        check_one_currency(conn)?;
    }
    for table in ["fills", "orders"] {
        for (raw, name) in old(table)? {
            conn.execute(
                &format!("UPDATE {table} SET instrument = ?2 WHERE instrument = ?1"),
                [raw, name],
            )?;
        }
    }
    // Where both names have a row, the newer price and the surer start of a day stay.
    for (raw, name) in old("last_prices")? {
        conn.execute(
            "INSERT INTO last_prices (instrument, price, day, ts_ns)
             SELECT ?2, price, day, ts_ns FROM last_prices WHERE instrument = ?1
             ON CONFLICT(instrument) DO UPDATE SET
                price = excluded.price, day = excluded.day, ts_ns = excluded.ts_ns
             WHERE excluded.ts_ns > ts_ns",
            [&raw, &name],
        )?;
        conn.execute("DELETE FROM last_prices WHERE instrument = ?1", [raw])?;
    }
    for (raw, name) in old("day_start")? {
        conn.execute(
            "INSERT INTO day_start (day, instrument, price, known, first_price)
             SELECT day, ?2, price, known, first_price FROM day_start WHERE instrument = ?1
             ON CONFLICT(day, instrument) DO UPDATE SET
                price = excluded.price, known = excluded.known, first_price = excluded.first_price
             WHERE excluded.known > known",
            [&raw, &name],
        )?;
        conn.execute("DELETE FROM day_start WHERE instrument = ?1", [raw])?;
    }
    Ok(())
}

/// Whether anything is stored under a name that [`merge_names`] would change.
fn has_old_names(conn: &Connection) -> Result<bool, EngineError> {
    let mut stmt = conn.prepare(
        "SELECT instrument FROM fills UNION SELECT instrument FROM orders
         UNION SELECT instrument FROM last_prices UNION SELECT instrument FROM day_start",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let raw: String = row.get(0)?;
        if raw.parse::<InstrumentId>()?.canonical().to_string() != raw {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse to merge holdings of one share that were booked in two currencies: no fill can net them.
fn check_one_currency(conn: &Connection) -> Result<(), EngineError> {
    let mut stmt = conn.prepare(
        "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
         FROM fills ORDER BY id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut held: BTreeMap<InstrumentId, (Decimal, Fill)> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let fill = row_to_fill(row)?;
        let signed = fill.side.sign() * fill.fill_qty.as_decimal();
        let before = held.get(&fill.instrument);
        let before = before.filter(|(qty, _)| !qty.is_zero());
        if let Some((_, other)) = before
            && other.fee.currency != fill.fee.currency
        {
            return Err(EngineError::InvalidParameter {
                name: "paper account",
                detail: format!(
                    "{} is held in {} and {}, the same share, in {}, so they cannot become one \
                     position. Nothing was changed. Close one of them with the version of \
                     stockwise that opened it, then update again",
                    other.instrument,
                    other.fee.currency.code(),
                    fill.instrument,
                    fill.fee.currency.code(),
                ),
            });
        }
        let qty = before
            .map_or(Decimal::ZERO, |(qty, _)| *qty)
            .checked_add(signed)
            .ok_or(EngineError::Overflow("position quantity"))?;
        held.insert(fill.instrument.clone(), (qty, fill));
    }
    Ok(())
}

fn schema_version(conn: &Connection) -> Result<i64, EngineError> {
    let found = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if found > SCHEMA_VERSION {
        return Err(EngineError::NewerPaperLedger {
            found,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(found)
}

/// Turn on write-ahead logging, also while another program does the same: with a new account, and with a copy
/// of one, which is a plain file until it is opened.
fn set_pragmas(conn: &Connection) -> rusqlite::Result<()> {
    let busy = |err: &rusqlite::Error| err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy);
    private_fs::set_up_sqlite(busy, || conn.execute_batch(PRAGMAS_SQL))
}

/// Bring the account to the format of this version. An account of an earlier one is first copied
/// beside `path`, and without a copy it stays as it is. Returns what to tell the user about it.
fn prepare_schema(
    conn: &mut Connection,
    path: Option<&Path>,
) -> Result<Option<String>, EngineError> {
    let has_tables = |conn: &Connection| {
        let sql = "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table')";
        conn.query_row(sql, [], |r| r.get::<_, bool>(0))
    };
    let mut told = None;
    if schema_version(conn)? < SCHEMA_VERSION {
        if !has_tables(conn)? {
            set_pragmas(conn)?;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another process may have migrated the file while this one waited for the lock.
        let found = schema_version(&tx)?;
        let copy = match path {
            Some(path) if found < SCHEMA_VERSION && has_tables(&tx)? => {
                Some(paper_copy::save(path, found, SCHEMA_VERSION)?)
            }
            _ => None,
        };
        let changed = migrate(&tx, found).and_then(|()| Ok(tx.commit()?));
        if let Err(err) = changed {
            // While the account keeps its format, each new try would leave one more copy.
            if let Some(copy) = copy
                && schema_version(conn).is_ok_and(|now| now == found)
            {
                let _ = std::fs::remove_file(copy);
            }
            return Err(err);
        }
        told = copy.map(|copy| {
            format!(
                "the paper account changed from format {found} to format {SCHEMA_VERSION}, which \
                 older versions of stockwise cannot open. A copy from before the change is at {}",
                copy.display()
            )
        });
        // At once: what follows can fail, and the next start would not say it again.
        if let Some(what) = &told {
            notice::warn(format!("note: {what}"));
        }
    }
    set_pragmas(conn)?;
    if has_old_names(conn)? {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        merge_names(&tx)?;
        tx.commit()?;
    }
    Ok(told)
}

/// Change the account from format `found` to that of this version.
fn migrate(conn: &Connection, found: i64) -> Result<(), EngineError> {
    if found < SCHEMA_VERSION {
        conn.execute_batch(SCHEMA_SQL)?;
    }
    for (version, sql) in [
        (1, MIGRATE_TO_V1_SQL),
        (2, MIGRATE_TO_V2_SQL),
        (3, MIGRATE_TO_V3_SQL),
        (4, MIGRATE_TO_V4_SQL),
    ] {
        if found < version {
            conn.execute_batch(sql)?;
        }
    }
    if found < 5 {
        merge_names(conn)?;
        conn.execute_batch("PRAGMA user_version = 5;")?;
    }
    if found < 6 {
        conn.execute_batch(paper_units::MIGRATE_TO_V6_SQL)?;
    }
    if found < 7 {
        conn.execute_batch(paper_splits::MIGRATE_TO_V7_SQL)?;
    }
    Ok(())
}

pub(crate) fn encode_currency(ccy: Currency) -> String {
    format!("{}:{}", ccy.code(), ccy.minor_scale())
}

pub(crate) fn decode_currency(raw: &str) -> Result<Currency, EngineError> {
    // Not `Currency::from_str`: it refuses `GBX:2`, which an old account can hold cash in, and then
    // the account would not open.
    let stored = raw
        .split_once(':')
        .and_then(|(code, scale)| Some((code, scale.parse().ok()?)));
    let currency = stored.map_or_else(
        || Currency::from_str(raw),
        |(code, scale)| Currency::try_new(code, scale),
    );
    currency.map_err(EngineError::from)
}

pub(crate) fn decode_decimal(raw: &str, name: &'static str) -> Result<Decimal, EngineError> {
    Decimal::from_str(raw).map_err(|e| EngineError::InvalidParameter {
        name,
        detail: format!("invalid stored decimal {raw:?}: {e}"),
    })
}

fn encode_side(side: Side) -> &'static str {
    match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

fn decode_side(raw: &str) -> Result<Side, EngineError> {
    match raw {
        "BUY" => Ok(Side::Buy),
        "SELL" => Ok(Side::Sell),
        other => Err(EngineError::InvalidParameter {
            name: "side",
            detail: format!("unknown stored side {other:?}"),
        }),
    }
}

fn row_to_fill(row: &rusqlite::Row<'_>) -> Result<Fill, EngineError> {
    let client_order_id: String = row.get(0)?;
    let venue_order_id: String = row.get(1)?;
    let inst_raw: String = row.get(2)?;
    let side_raw: String = row.get(3)?;
    let price_raw: String = row.get(4)?;
    let qty_raw: String = row.get(5)?;
    let fee_raw: String = row.get(6)?;
    let fee_ccy_raw: String = row.get(7)?;
    let ts_ns: i64 = row.get(8)?;

    let instrument: InstrumentId = inst_raw.parse()?;
    let side = decode_side(&side_raw)?;
    let fill_price = Price::try_new(decode_decimal(&price_raw, "fill_price")?)?;
    let fill_qty = Qty::new(decode_decimal(&qty_raw, "fill_qty")?);
    let fee_currency = decode_currency(&fee_ccy_raw)?;
    let fee_amount = decode_decimal(&fee_raw, "fee_amount")?;

    Ok(Fill {
        client_order_id,
        venue_order_id,
        instrument,
        side,
        fill_price,
        fill_qty,
        fee: Money::new(fee_amount, fee_currency),
        ts_ns,
    })
}

/// Check that an order can be priced with `cost_model` at `reference_price`.
///
/// Intraday charges apply only to a position closed the same day, so an intraday order that would
/// not fill at once is refused instead of waiting for a price on some later day.
pub fn check_order_pricing(
    order_type: OrderType,
    side: Side,
    reference_price: Price,
    cost_model: &CostModel,
) -> Result<(), EngineError> {
    let one = Qty::new(Decimal::ONE);
    let price = reference_price;
    match match_price(order_type, side, one, price, price, cost_model)? {
        Match::Rest(_) if cost_model.is_intraday() => Err(intraday_would_wait(price)),
        _ => Ok(()),
    }
}

fn intraday_would_wait(reference_price: Price) -> EngineError {
    EngineError::InvalidParameter {
        name: "intraday",
        detail: format!(
            "this order would not fill at the current price {reference_price}, and waiting \
             orders cannot keep intraday charges; use a market order or a limit that fills \
             now, or leave intraday out"
        ),
    }
}

fn intraday_when_closed() -> EngineError {
    EngineError::InvalidParameter {
        name: "intraday",
        detail:
            "the market is closed, and an order that waits for it to open cannot keep intraday \
                 charges; send it while the market is open, or leave intraday out"
                .into(),
    }
}

fn decode_price(raw: &str) -> Result<Price, EngineError> {
    Ok(Price::try_new(decode_decimal(raw, "price")?)?)
}

/// Load the latest day the ledger was at and the last price of every instrument.
fn load_trading_day(conn: &Connection) -> Result<TradingDay, EngineError> {
    let day = conn
        .query_row("SELECT day FROM trading_day", [], |r| r.get(0))
        .optional()?;
    let mut today = TradingDay {
        day,
        ..TradingDay::default()
    };
    let mut stmt = conn.prepare("SELECT instrument, price, day, ts_ns FROM last_prices")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let seen = SeenPrice {
            price: decode_price(&row.get::<_, String>(1)?)?,
            date: PriceDate {
                day: row.get(2)?,
                ts_ns: row.get(3)?,
            },
        };
        // Two names of one share, see `merge_names`: the newer price counts.
        let instrument: InstrumentId = row.get::<_, String>(0)?.parse()?;
        let known = today.seen.get(&instrument);
        if known.is_none_or(|known| seen.date.ts_ns > known.date.ts_ns) {
            today.seen.insert(instrument, seen);
        }
    }
    Ok(today)
}

/// Give the holdings `ledger` began `day` with their stored prices.
fn load_day_start(
    conn: &Connection,
    day: i64,
    ledger: &mut PortfolioLedger,
) -> Result<(), EngineError> {
    let mut stmt =
        conn.prepare("SELECT instrument, price, known, first_price FROM day_start WHERE day = ?1")?;
    let mut rows = stmt.query([day])?;
    while let Some(row) = rows.next()? {
        let instrument: InstrumentId = row.get::<_, String>(0)?.parse()?;
        let price = |raw: Option<String>| raw.as_deref().map(decode_price).transpose();
        if let Some(start) = ledger.today.get_mut(&instrument) {
            start.price = price(row.get(1)?)?;
            start.known = row.get::<_, bool>(2)? && start.price.is_some();
            start.first = price(row.get(3)?)?;
        }
    }
    Ok(())
}

/// Save the prices that differ from `seen_before`, the day, and how it began.
fn save_trading_day(
    conn: &Connection,
    stored_day: Option<i64>,
    seen_before: &BTreeMap<InstrumentId, SeenPrice>,
    today: &TradingDay,
    starts: &BTreeMap<InstrumentId, DayStart>,
    doubt: Doubt,
) -> Result<(), EngineError> {
    let text = |price: Option<Price>| price.map(|p| p.as_decimal().to_string());
    if today.day > stored_day {
        conn.execute(
            "INSERT INTO trading_day (id, day) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET day = excluded.day",
            params![today.day],
        )?;
        conn.execute("DELETE FROM day_start WHERE day < ?1", params![stored_day])?;
        conn.execute(
            "DELETE FROM clock_doubts WHERE day < ?1",
            params![today.day],
        )?;
    }
    if doubt != Doubt::None {
        conn.execute(
            "INSERT INTO clock_doubts (day, direct) VALUES (?1, ?2)
             ON CONFLICT(day) DO UPDATE SET direct = max(direct, excluded.direct)",
            params![today.day.max(stored_day), doubt == Doubt::Direct],
        )?;
    }
    let mut upsert = conn.prepare_cached(
        "INSERT INTO day_start (day, instrument, price, known, first_price)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(day, instrument) DO UPDATE SET
            price = excluded.price, known = excluded.known, first_price = excluded.first_price
         WHERE (price, known, first_price) IS NOT
            (excluded.price, excluded.known, excluded.first_price)",
    )?;
    for (instrument, start) in starts {
        let later = start.later.as_deref().map(|later| (stored_day, later));
        for (day, start) in [(today.day, start)].into_iter().chain(later) {
            upsert.execute(params![
                day,
                instrument.canonical().to_string(),
                text(start.price),
                start.known,
                text(start.first),
            ])?;
        }
    }
    for (instrument, seen) in &today.seen {
        if seen_before.get(instrument) == Some(seen) {
            continue;
        }
        conn.execute(
            "INSERT INTO last_prices (instrument, price, day, ts_ns) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(instrument) DO UPDATE SET
                price = excluded.price, day = excluded.day, ts_ns = excluded.ts_ns",
            params![
                instrument.canonical().to_string(),
                text(Some(seen.price)),
                seen.date.day,
                seen.date.ts_ns,
            ],
        )?;
    }
    Ok(())
}

/// Whether the computer's clock is known to have been wrong, see `clock_doubts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doubt {
    None,
    /// Left over from the day before, or from the order of the fills.
    Carried,
    Direct,
}

/// The account as it stood after the last operation, seen from the day of the next one.
struct Loaded {
    ledger: PortfolioLedger,
    /// `day` is the day of the next operation.
    today: TradingDay,
    /// The latest day of an operation before.
    stored_day: Option<i64>,
    doubt: Doubt,
    fill_seq: u64,
    /// The clock's time, or that of a quote that shows the clock to be behind.
    now_ns: i64,
}

/// Every fill in the order they were made, without split adjustments.
pub(crate) fn load_raw_fills(conn: &Connection) -> Result<Vec<StoredFill>, EngineError> {
    let mut stmt = conn.prepare(
        "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns,
                COALESCE(booked_ns, ts_ns), id
         FROM fills
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| Ok((row_to_fill(row), row.get(9)?, row.get(10)?)))?;
    let mut fills = Vec::new();
    for item in rows {
        let (fill, booked_ns, id) = item?;
        fills.push((id, fill?, utc_day_index(booked_ns)));
    }
    Ok(fills)
}

/// Every fill in the order they were made, in the shares that trade now, see [`paper_splits`].
pub(crate) fn load_fills(conn: &Connection) -> Result<Vec<StoredFill>, EngineError> {
    let mut fills = load_raw_fills(conn)?;
    paper_splits::in_new_shares(conn, &mut fills)?;
    Ok(fills)
}

/// Load the account for an operation that counts for `day` at `now_ns`.
///
/// The day never goes back for an old bar. With `by_clock` set `now_ns` is the clock's time. If the
/// clock was already on a later day, it was wrong then or is wrong now. Both days are then counted
/// from the cost, with every fill since they began, and for each holding the worse result counts.
///
/// `quote_times` are those of the quotes given with the operation. One that is later than the clock
/// shows that the clock is behind, and moves the operation to its time. Those of crypto venues do
/// not move it, because some come from this computer's clock, perhaps before it was set right.
///
/// Fills are applied in the order they were made, whatever day they were booked on: that is the
/// only order in which every position is sure to add up.
fn load_ledger_from_conn(
    conn: &Connection,
    day: i64,
    by_clock: bool,
    clock_ns: i64,
    quote_times: &[(&InstrumentId, i64)],
) -> Result<Loaded, EngineError> {
    let mut today = load_trading_day(conn)?;
    let stored_day = today.day;
    let (mut now_ns, mut behind) = (clock_ns, false);
    if by_clock {
        let late = |ts_ns: i64| ts_ns > clock_ns.saturating_add(CLOCK_SKEW_NS);
        for (instrument, ts_ns) in quote_times.iter().filter(|(_, ts_ns)| late(*ts_ns)) {
            behind = true;
            if !instrument.is_crypto_pair() {
                now_ns = now_ns.max(*ts_ns);
            }
        }
        behind |= today.seen.values().any(|seen| late(seen.date.ts_ns));
        today.doubt_after(now_ns.saturating_add(CLOCK_SKEW_NS));
    }
    let clock_day = utc_day_index(now_ns);
    // Another program can have begun the new day just before one that took its time a little earlier.
    let latest_day = utc_day_index(now_ns.saturating_add(CLOCK_SKEW_NS));
    let went_back = by_clock && stored_day.is_some_and(|stored| latest_day < stored);
    let day = if went_back {
        clock_day
    } else {
        let day = if behind { day.max(clock_day) } else { day };
        stored_day.map_or(day, |stored| stored.max(day))
    };
    today.day = Some(day);

    let mut cash = PortfolioLedger::new();
    {
        let mut cash_stmt =
            conn.prepare("SELECT currency, amount FROM cash ORDER BY currency ASC")?;
        let cash_rows = cash_stmt.query_map([], |row| {
            let ccy: String = row.get(0)?;
            let amt: String = row.get(1)?;
            Ok((ccy, amt))
        })?;
        for item in cash_rows {
            let (ccy_raw, amt_raw) = item?;
            cash.set_cash(Money::new(
                decode_decimal(&amt_raw, "cash.amount")?,
                decode_currency(&ccy_raw)?,
            ));
        }
    }

    // The highest number that any order has. Counting orders or fills gives one number twice, because an order can
    // fill in several parts.
    let last_number: i64 = conn.query_row(
        "SELECT COALESCE(MAX(CAST(SUBSTR(venue_order_id, 7) AS INTEGER)), 0)
         FROM (SELECT venue_order_id FROM orders UNION ALL SELECT venue_order_id FROM fills)
         WHERE venue_order_id LIKE 'paper-%'",
        [],
        |r| r.get(0),
    )?;
    let fill_seq = last_number.max(0) as u64;

    let fills = load_fills(conn)?;

    let seen_from = |day: i64| -> Result<PortfolioLedger, EngineError> {
        let mut ledger = cash.clone();
        let first = fills.iter().position(|(.., booked)| *booked >= day);
        let (before, since) = fills.split_at(first.unwrap_or(fills.len()));
        for (_, fill, _) in before {
            let currency = fill.fee.currency;
            let mut position = ledger
                .position_to_update(&fill.instrument, currency)
                .cloned()
                .unwrap_or_else(|| Position::new(fill.instrument.clone(), currency, Decimal::ONE));
            position.apply_fill(fill)?;
            ledger.positions.insert(fill.instrument.clone(), position);
            ledger.fills.push(fill.clone());
        }
        ledger.start_day(|instrument| today.price_before(instrument, day));
        load_day_start(conn, day, &mut ledger)?;
        ledger.doubtful = since.iter().any(|(.., booked)| *booked < day);
        for (_, fill, _) in since {
            let late = utc_day_index(fill.ts_ns) < day;
            ledger.book_fill(fill, fill.fee.currency, Decimal::ONE, late)?;
        }
        load_day_start(conn, day, &mut ledger)?;
        // First traded today, so the day's beginning was not noted for them.
        for (instrument, start) in &mut ledger.today {
            if start.price.is_none()
                && let Some((price, known)) = today.price_before(instrument, day)
            {
                (start.price, start.known) = (Some(price), known);
            }
        }
        Ok(ledger)
    };
    let mut ledger = seen_from(day)?;
    let noted = |day: i64| -> Result<Option<bool>, EngineError> {
        let sql = "SELECT direct FROM clock_doubts WHERE day = ?1";
        Ok(conn.query_row(sql, [day], |r| r.get(0)).optional()?)
    };
    let day_before = stored_day.filter(|stored| *stored < day);
    let doubt = if went_back || behind {
        Doubt::Direct
    } else if ledger.doubtful
        || noted(day)?.is_some()
        || day_before.map(noted).transpose()?.flatten() == Some(true)
    {
        Doubt::Carried
    } else {
        Doubt::None
    };
    ledger.doubtful = doubt != Doubt::None;
    for start in ledger.today.values_mut() {
        start.doubtful = ledger.doubtful;
    }
    if went_back && let Some(stored) = stored_day {
        let mut later = seen_from(stored)?.today;
        for (instrument, start) in &mut ledger.today {
            start.later = later.remove(instrument).map(|mut later| {
                later.doubtful = true;
                Box::new(later)
            });
        }
    }
    Ok(Loaded {
        ledger,
        today,
        stored_day,
        doubt,
        fill_seq,
        now_ns,
    })
}

/// Load the open orders in the order they were placed. The flag marks an order stored without the
/// means to fill it; what it lacks is filled in here and has to be saved.
pub(crate) fn load_waiting_from_conn(
    conn: &Connection,
    ledger: &PortfolioLedger,
) -> Result<Vec<(WaitingOrder, bool)>, EngineError> {
    let mut stmt = conn.prepare(
        "SELECT client_order_id, venue_order_id, instrument, side, qty, order_type, tif, ts_ns,
                currency, cost_model, eligible_ns, first_day, limits_checked, closes_only
         FROM orders
         WHERE status IN ('open', 'accepted')
         ORDER BY rowid ASC",
    )?;
    let rows = stmt.query_map([], |row| Ok(row_to_waiting(row, ledger)))?;
    rows.map(|row| row?).collect()
}

fn row_to_waiting(
    row: &rusqlite::Row<'_>,
    ledger: &PortfolioLedger,
) -> Result<(WaitingOrder, bool), EngineError> {
    let text = |i: usize| row.get::<_, String>(i);
    let instrument: InstrumentId = text(2)?.parse()?;
    let currency: Option<String> = row.get(8)?;
    let cost_model: Option<String> = row.get(9)?;
    let eligible_ns: Option<i64> = row.get(10)?;
    let incomplete = currency.is_none() || cost_model.is_none() || eligible_ns.is_none();
    let currency = match currency {
        Some(raw) => decode_currency(&raw)?,
        // The position knows; otherwise go by the symbol, then by the account's only currency.
        None => match ledger.position(&instrument) {
            Some(position) if !position.net_qty().is_zero() => position.currency,
            _ => instrument.infer_currency(match ledger.cash.keys().collect::<Vec<_>>()[..] {
                [only] => *only,
                _ => Currency::USD,
            }),
        },
    };
    let placed_ns = row.get(7)?;
    let cost_model: CostModel = match cost_model {
        Some(raw) => serde_json::from_str(&raw)?,
        None => CostModel::for_instrument(&instrument),
    };
    let charged = cost_model.size.as_ref().and_then(|size| size.charged);
    // An older program on the same file never ends its `Day` orders: they count from their placing.
    let first_day = row
        .get::<_, Option<i64>>(11)?
        .or_else(|| incomplete.then(|| session_day(&instrument, placed_ns)));
    let waiting = WaitingOrder {
        order: OpenOrder {
            client_order_id: text(0)?,
            side: decode_side(&text(3)?)?,
            qty: Qty::new(decode_decimal(&text(4)?, "orders.qty")?),
            order_type: serde_json::from_str(&text(5)?)?,
            tif: serde_json::from_str(&text(6)?)?,
            placed_ns,
            by_volume: None,
            instrument,
        },
        venue_order_id: text(1)?,
        currency,
        cost_model,
        // The real time, not that of the event being handled: a past price must not fill it.
        eligible_ns: eligible_ns.unwrap_or_else(|| WallClock::new().now_ns()),
        first_day,
        limits_checked: row.get::<_, Option<bool>>(12)?.unwrap_or(false),
        closes_only: row.get::<_, Option<bool>>(13)?.unwrap_or(false),
        charged,
    };
    Ok((waiting, incomplete))
}

fn insert_order(
    conn: &Connection,
    order: &OpenOrder,
    venue_order_id: &str,
    status: &str,
) -> Result<(), EngineError> {
    conn.execute(
        "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            order.client_order_id,
            venue_order_id,
            order.instrument.canonical().to_string(),
            encode_side(order.side),
            order.qty.as_decimal().to_string(),
            serde_json::to_string(&order.order_type)?,
            serde_json::to_string(&order.tif)?,
            status,
            order.placed_ns,
        ],
    )?;
    Ok(())
}

/// Save the parts of a waiting order that can change, or that [`insert_order`] leaves out.
///
/// The size of an order and how far it is are saved in its cost model. A StockWise that does not know them
/// passes over them and fills the order as it always did.
pub(crate) fn update_waiting(conn: &Connection, waiting: &WaitingOrder) -> Result<(), EngineError> {
    let mut cost_model = waiting.cost_model.clone();
    if let Some(size) = &mut cost_model.size {
        size.charged = waiting.charged;
    }
    conn.execute(
        "UPDATE orders SET qty = ?2, order_type = ?3, currency = ?4, cost_model = ?5,
                eligible_ns = ?6, first_day = ?7, limits_checked = ?8, closes_only = ?9
         WHERE client_order_id = ?1",
        params![
            waiting.order.client_order_id,
            waiting.order.qty.as_decimal().to_string(),
            serde_json::to_string(&waiting.order.order_type)?,
            encode_currency(waiting.currency),
            serde_json::to_string(&cost_model)?,
            waiting.eligible_ns,
            waiting.first_day,
            waiting.limits_checked,
            waiting.closes_only,
        ],
    )?;
    Ok(())
}

fn insert_fill(conn: &Connection, fill: &Fill, booked_ns: i64) -> Result<(), EngineError> {
    conn.execute(
        "INSERT INTO fills (client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns, booked_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            fill.client_order_id,
            fill.venue_order_id,
            fill.instrument.canonical().to_string(),
            encode_side(fill.side),
            fill.fill_price.as_decimal().to_string(),
            fill.fill_qty.as_decimal().to_string(),
            fill.fee.amount.to_string(),
            encode_currency(fill.fee.currency),
            fill.ts_ns,
            booked_ns,
        ],
    )?;
    Ok(())
}

fn status_of(conn: &Connection, client_order_id: &str) -> Result<Option<String>, EngineError> {
    let status = conn
        .query_row(
            "SELECT status FROM orders WHERE client_order_id = ?1",
            params![client_order_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(status)
}

/// The next id after `taken` that no order has: `cli-8` after `cli-7`.
fn next_free_id(conn: &Connection, taken: &str) -> Result<String, EngineError> {
    let numbered = taken.rsplit_once('-');
    let numbered = numbered.and_then(|(name, number)| Some((name, number.parse::<u64>().ok()?)));
    let (name, mut number) = numbered.unwrap_or((taken, 1));
    loop {
        number = number.saturating_add(1);
        let id = format!("{name}-{number}");
        if status_of(conn, &id)?.is_none() {
            return Ok(id);
        }
    }
}

/// The fills of an order, the newest first.
fn fills_of(conn: &Connection, client_order_id: &str) -> Result<Vec<Fill>, EngineError> {
    let mut stmt = conn.prepare(
        "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
         FROM fills
         WHERE client_order_id = ?1
         ORDER BY id DESC",
    )?;
    let rows = stmt.query_map(params![client_order_id], |row| Ok(row_to_fill(row)))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item??);
    }
    Ok(out)
}

/// Stored status of an order that has ended, from the last thing that happened to it, also when a part of it
/// traded before. [`PaperBackplane::outcome`] tells a strategy from this whether to try the rest again.
fn final_status(events: &[ExecutionEvent], client_order_id: &str) -> &'static str {
    let mut own = events
        .iter()
        .filter(|e| e.client_order_id() == client_order_id);
    match own.next_back() {
        Some(ExecutionEvent::Filled(_)) => "filled",
        Some(ExecutionEvent::Rejected { .. }) => "rejected",
        _ => "cancelled",
    }
}

fn short_name(instrument: &str) -> &str {
    instrument.strip_prefix("AUTO:").unwrap_or(instrument)
}

/// Tell the alert targets what became of the orders, once it is saved.
fn announce_orders(
    events: &[ExecutionEvent],
    before: &[(WaitingOrder, bool)],
    submitted: Option<&OrderIntent>,
    waiting: &[WaitingOrder],
) {
    for (n, event) in events.iter().enumerate() {
        let id = event.client_order_id();
        let known = before
            .iter()
            .map(|(w, _)| &w.order)
            .find(|o| o.client_order_id == id)
            .map(|o| (o.side, o.qty, o.instrument.to_string()))
            .or_else(|| match submitted {
                Some(OrderIntent::Submit {
                    client_order_id,
                    instrument,
                    side,
                    qty,
                    ..
                }) if client_order_id == id => Some((*side, *qty, instrument.to_string())),
                _ => None,
            });
        let (symbol, order) = match &known {
            Some((side, qty, instrument)) => {
                let side = format!("{side:?}").to_ascii_lowercase();
                let symbol = short_name(instrument).to_string();
                let order = format!("{side} {} {symbol}", qty.as_decimal().normalize());
                (symbol, order)
            }
            None => (id.to_string(), format!("order {id}")),
        };
        let notice = match event {
            ExecutionEvent::Accepted { .. } => continue,
            ExecutionEvent::Filled(fill) => {
                let later = events[n + 1..].iter().any(|e| {
                    e.client_order_id() == id && !matches!(e, ExecutionEvent::Accepted { .. })
                });
                let partly = later || waiting.iter().any(|w| w.order.client_order_id == id);
                let (kind, how) = if partly {
                    (Kind::OrderPartlyFilled, "partly filled")
                } else {
                    (Kind::OrderFilled, "filled")
                };
                let done = match fill.side {
                    Side::Buy => "bought",
                    Side::Sell => "sold",
                };
                let symbol = short_name(&fill.instrument.to_string()).to_string();
                let qty = fill.fill_qty.as_decimal().normalize();
                let price = fill.fill_price.as_decimal().normalize();
                let message = format!("paper order {how}: {done} {qty} {symbol} at {price}");
                let mut notice = Notice::new(kind, symbol, message)
                    .with("qty", qty.to_string())
                    .with("price", price.to_string());
                // A fill from a bar is dated at its open, well before the bar is known.
                let since = u64::try_from(fill.ts_ns).unwrap_or_default();
                notice.at = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(since);
                notice
            }
            ExecutionEvent::Cancelled { .. } => Notice::new(
                Kind::OrderCancelled,
                symbol,
                format!("paper order cancelled: {order}"),
            ),
            ExecutionEvent::Rejected { reason, .. } => {
                // The cash that is left is nobody else's business.
                let reason = match reason.split_once(" cash: ") {
                    Some((what, _)) => format!("{what} cash"),
                    None => reason.clone(),
                };
                if RiskRejectReason::is_limit(&reason) {
                    let rule: Vec<_> = reason.split(' ').take(2).collect();
                    let message = format!("paper order blocked by a risk limit: {order}: {reason}");
                    Notice::new(Kind::OrderBlocked, symbol, message).with("rule", rule.join(" "))
                } else {
                    let message = format!("paper order refused: {order}: {reason}");
                    Notice::new(Kind::OrderRefused, symbol, message)
                }
            }
        };
        notice::send(notice.with("account", "paper").with("order_id", id));
    }
}

fn announce_cancelled(id: &str, side: &str, qty: &str, instrument: &str) {
    let (side, symbol) = (side.to_ascii_lowercase(), short_name(instrument));
    let message = format!("paper order cancelled: {side} {qty} {symbol}");
    let notice = Notice::new(Kind::OrderCancelled, symbol, message).with("account", "paper");
    notice::send(notice.with("order_id", id));
}

/// The purchases among `orders` that would do more than close a short position. Several can close one together.
#[must_use]
pub fn opening_buys(
    orders: impl IntoIterator<Item = OpenOrder>,
    ledger: &PortfolioLedger,
) -> Vec<OpenOrder> {
    let mut short: BTreeMap<InstrumentId, Decimal> = BTreeMap::new();
    let mut opens = |order: &OpenOrder| {
        let left = short.entry(order.instrument.clone()).or_insert_with(|| {
            let held = ledger.position(&order.instrument);
            held.map_or(Decimal::ZERO, |held| (-held.net_qty()).max(Decimal::ZERO))
        });
        let qty = order.qty.as_decimal();
        let closes = qty <= *left;
        if closes {
            *left -= qty;
        }
        !closes
    };
    let buys = orders.into_iter().filter(|order| order.side == Side::Buy);
    buys.filter(|order| opens(order)).collect()
}

/// Tell the alert targets that today's loss is at the daily loss limit.
fn announce_daily_loss(sim: &SimBroker, limit: Decimal, day: i64) {
    let ledger = &sim.ledger;
    for &currency in ledger.cash.keys() {
        let priced = ledger
            .positions
            .values()
            .filter(|p| p.currency == currency && !p.net_qty().is_zero())
            .all(|p| sim.last_prices.contains_key(&p.instrument));
        if !priced {
            continue;
        }
        let price_of = |i: &InstrumentId| sim.last_prices.get(i).copied();
        if let Ok((result, _)) = ledger.today_pnl(currency, price_of)
            && result <= -limit
        {
            let message = format!(
                "paper account: today's loss has reached the daily loss limit of {limit} {currency}: \
                 orders that add risk are refused"
            );
            let notice = Notice::new(Kind::DailyLoss, currency.to_string(), message);
            notice::send(notice.with("account", "paper").with("day", day.to_string()));
        }
    }
}

/// Persistent SQLite WAL paper-trading execution backplane.
pub struct PaperBackplane {
    conn: Connection,
    ledger: PortfolioLedger,
    fill_seq: u64,
    allow_short: bool,
    not_current: BTreeSet<InstrumentId>,
    pub(crate) quote_times: BTreeMap<InstrumentId, i64>,
    /// Priced outside regular trading.
    off_hours: BTreeSet<InstrumentId>,
    starts: BTreeMap<InstrumentId, StartPrice>,
    clock_in_doubt: bool,
    /// Set when the file is read without locks: where it is and its state before.
    plain_file: Option<PlainFile>,
    /// Whether this is the account whose orders the alert targets hear about.
    told: bool,
    /// Whose splits are not known; see [`Self::set_unknown_splits`].
    pub(crate) split_unknown: paper_splits::Unknown,
    /// The last split of a share that the sender of an order knows of; see [`Self::expect_split`].
    known_split: Option<(InstrumentId, Option<(i64, SplitRatio)>)>,
    /// Shares that got a new symbol while this program had the account open.
    renamed: Renamed,
    /// See [`Self::use_free_ids`].
    free_ids: bool,
    /// See [`Self::format_change`].
    format_change: Option<String>,
    /// See [`Self::take_size_notes`].
    size_notes: Vec<String>,
    /// See [`Self::set_starting_cash`].
    starting_cash: StartingCash,
}

/// What changes when a database file is written: its change counter, size and time.
type FileState = ([u8; 4], u64, std::time::SystemTime);
type PlainFile = (std::path::PathBuf, Option<FileState>);

/// Open the account at `path` so that nothing can change it, and nothing appears beside it while nobody
/// writes. Then its state is returned as well: see [`PaperBackplane::is_current`].
pub(crate) fn read_only_connection(
    path: &Path,
) -> Result<(Connection, Option<PlainFile>), EngineError> {
    // SQLite keeps the `-wal` beside the file itself, not beside a link to it.
    let path = &path.canonicalize().map_err(|source| EngineError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let mut plain_file = None;
    // Reading a WAL file normally creates its helper files, so while nobody writes it is read
    // as a plain file, without locks. See `is_current` for a program that starts writing.
    let conn = if Path::new(&wal).exists() {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    } else {
        plain_file = Some((path.clone(), file_state(path)));
        let plain = path.to_string_lossy();
        let plain = plain
            .trim_start_matches(r"\\?\")
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        #[cfg(windows)]
        let plain = format!("/{}", plain.replace('\\', "/"));
        Connection::open_with_flags(
            format!("file:{plain}?immutable=1"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?
    };
    conn.busy_timeout(Duration::from_secs(1))?;
    Ok((conn, plain_file))
}

/// `None` while another program has the file open for writing, or when it cannot be read.
pub(crate) fn file_state(path: &Path) -> Option<FileState> {
    use std::io::Read;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    if Path::new(&wal).exists() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0_u8; 28];
    file.read_exact(&mut header).ok()?;
    let about = file.metadata().ok()?;
    let counter = header[24..].try_into().ok()?;
    Some((counter, about.len(), about.modified().ok()?))
}

/// Tell `ledger` and `today` what the holdings are worth now and what the day began with.
///
/// `splits` has the first moment of the last split of each share. A price made before it is one of an old
/// share, whoever hands it in.
fn note_prices<'a>(
    (ledger, today): (&mut PortfolioLedger, &mut TradingDay),
    prices: impl Iterator<Item = (&'a InstrumentId, Price)>,
    times: &BTreeMap<InstrumentId, i64>,
    starts: &BTreeMap<InstrumentId, StartPrice>,
    splits: &BTreeMap<InstrumentId, (i64, SplitRatio)>,
    (day, now_ns): (i64, i64),
) {
    let of_old_share = |instrument: &InstrumentId, made_ns: i64| {
        paper_splits::is_of_old_share(Some(made_ns), splits.get(instrument))
    };
    for (instrument, start) in starts {
        if start.day == day && !of_old_share(instrument, start.made_ns) {
            ledger.set_start_price(instrument, start.price, true);
        }
    }
    for (instrument, price) in prices {
        if times
            .get(instrument)
            .is_some_and(|made_ns| of_old_share(instrument, *made_ns))
        {
            continue;
        }
        let date = times.get(instrument).map_or(PriceDate::unknown(day), |ts| {
            PriceDate::seen_at(*ts, now_ns)
        });
        today.see(ledger, instrument, price, date);
    }
}

/// What a [`SimBroker`] is given besides the stored state, for one operation.
struct Operation<'a> {
    limits: &'a RiskLimits,
    terms: OrderTerms,
    last_prices: BTreeMap<InstrumentId, Price>,
    /// What the orders meet. The action is given those that can be booked.
    prices: Vec<NewPrice>,
    /// The UTC day the operation counts for, begun before anything else is done.
    day: i64,
    /// Whether `now_ns` is the clock's time and not that of a bar.
    by_clock: bool,
    /// Which of `last_prices` were quoted at `now_ns`. The others may be older.
    quoted: BTreeSet<InstrumentId>,
    now_ns: i64,
}

impl PaperBackplane {
    /// Open or create a WAL-mode SQLite paper ledger at `path` and restore existing state.
    ///
    /// An account of an earlier format is brought to this one, after a copy of it was saved beside
    /// it. See [`Self::format_change`].
    pub fn open(path: &Path) -> Result<Self, EngineError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            private_fs::create_dir_all(parent).map_err(|source| EngineError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        private_fs::prepare_sqlite(path);
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let format_change = prepare_schema(&mut conn, Some(path)).map_err(|err| match err {
            EngineError::Sqlite(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly)
                ) =>
            {
                paper_copy::explain(path, e)
            }
            other => other,
        })?;
        let mut backplane = Self {
            conn,
            ledger: PortfolioLedger::new(),
            fill_seq: 0,
            allow_short: true,
            not_current: BTreeSet::new(),
            quote_times: BTreeMap::new(),
            off_hours: BTreeSet::new(),
            starts: BTreeMap::new(),
            clock_in_doubt: false,
            plain_file: None,
            told: notice::is_watched(path),
            split_unknown: paper_splits::Unknown::default(),
            known_split: None,
            renamed: Renamed::default(),
            free_ids: false,
            format_change,
            size_notes: Vec::new(),
            starting_cash: StartingCash::default(),
        };
        backplane.reload_ledger()?;
        Ok(backplane)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Bring the copy of an account at `path` to the format of this version. It is thrown away
    /// later, so nothing is saved from before and nothing is said.
    pub fn update_scratch(path: &Path) -> Result<(), EngineError> {
        prepare_schema(&mut Connection::open(path)?, None).map(|_| ())
    }

    /// What to tell the user when opening the account changed its format: from which to which, and
    /// where the copy from before is. It is printed as a note too.
    #[must_use]
    pub fn format_change(&self) -> Option<&str> {
        self.format_change.as_deref()
    }

    /// Open an isolated in-memory SQLite paper ledger (ideal for tests and ephemeral sessions).
    pub fn open_in_memory() -> Result<Self, EngineError> {
        let mut conn = Connection::open_in_memory()?;
        prepare_schema(&mut conn, None)?;
        Ok(Self {
            conn,
            ledger: PortfolioLedger::new(),
            fill_seq: 0,
            allow_short: true,
            not_current: BTreeSet::new(),
            quote_times: BTreeMap::new(),
            off_hours: BTreeSet::new(),
            starts: BTreeMap::new(),
            clock_in_doubt: false,
            plain_file: None,
            told: false,
            split_unknown: paper_splits::Unknown::default(),
            known_split: None,
            renamed: Renamed::default(),
            free_ids: false,
            format_change: None,
            size_notes: Vec::new(),
            starting_cash: StartingCash::default(),
        })
    }

    /// Open the account at `path` to look at it only: it is not created, migrated or changed, and
    /// every operation that would is refused by SQLite. After a crash SQLite may put back its own
    /// helper file beside it. `None` when there is no account yet.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>, EngineError> {
        if !path.exists() {
            return Ok(None);
        }
        let (conn, plain_file) = read_only_connection(path)?;
        let found = schema_version(&conn)?;
        if found != SCHEMA_VERSION {
            return Err(EngineError::OlderPaperLedger {
                found,
                current: SCHEMA_VERSION,
            });
        }
        let mut look = Self {
            conn,
            ledger: PortfolioLedger::new(),
            fill_seq: 0,
            allow_short: true,
            not_current: BTreeSet::new(),
            quote_times: BTreeMap::new(),
            off_hours: BTreeSet::new(),
            starts: BTreeMap::new(),
            clock_in_doubt: false,
            plain_file,
            told: false,
            split_unknown: paper_splits::Unknown::default(),
            known_split: None,
            renamed: Renamed::default(),
            free_ids: false,
            format_change: None,
            size_notes: Vec::new(),
            starting_cash: StartingCash::default(),
        };
        look.reload_ledger()?;
        Ok(Some(look))
    }

    /// The account at `path` as it is now, in memory. The file is not created, changed or brought to
    /// another format, so this also shows an account of an earlier version. `None` when there is no
    /// account yet.
    pub fn look(path: &Path) -> Result<Option<Self>, EngineError> {
        const TRIES: usize = 3;
        for _ in 0..TRIES {
            // SQLite makes an empty file before it writes the first account.
            if !path.exists() || path.metadata().is_ok_and(|about| about.len() == 0) {
                return Ok(None);
            }
            let (from, plain_file) = read_only_connection(path)?;
            // Said in terms of the file, not of the copy.
            schema_version(&from)?;
            let mut look = Self::open_in_memory()?;
            let copied = Backup::new(&from, &mut look.conn).and_then(|copy| copy.step(-1));
            look.plain_file = plain_file;
            if !look.is_current() {
                continue;
            }
            if copied? != StepResult::Done {
                continue;
            }
            look.plain_file = None;
            prepare_schema(&mut look.conn, None)?;
            look.conn.pragma_update(None, "query_only", true)?;
            look.reload_ledger()?;
            return Ok(Some(look));
        }
        let busy = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
        let why = "another program is changing the paper account right now; try again";
        Err(rusqlite::Error::SqliteFailure(busy, Some(why.into())).into())
    }

    /// Save the account as it is in memory to `path`, a new file, to try something on it. With
    /// [`Self::look`] this makes a copy without touching the account, not even its write-ahead log.
    pub fn save_scratch(&self, path: &Path) -> Result<(), EngineError> {
        private_fs::prepare_sqlite(path);
        let mut to = Connection::open(path)?;
        match Backup::new(&self.conn, &mut to)?.step(-1)? {
            StepResult::Done => Ok(()),
            _ => {
                let busy = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
                Err(rusqlite::Error::SqliteFailure(busy, None).into())
            }
        }
    }

    /// Whether all that was read since [`Self::open_read_only`] is from one state of the account.
    /// If not, another program wrote it meanwhile: open it again.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.plain_file
            .as_ref()
            .is_none_or(|(path, before)| before.is_some() && *before == file_state(path))
    }

    /// Bring the account in memory to now, as an order does before its checks, and save nothing.
    /// `prices` are current; see [`Self::set_quote_dates`] and [`Self::set_not_current`].
    pub fn look_at(&mut self, prices: &BTreeMap<InstrumentId, Price>) -> Result<(), EngineError> {
        self.look_at_time(prices, WallClock::new().now_ns())
    }

    fn look_at_time(
        &mut self,
        prices: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        let times: Vec<_> = self.quote_times.iter().map(|(i, ts)| (i, *ts)).collect();
        let day = utc_day_index(now_ns);
        let (mut loaded, splits) = {
            let tx = self.conn.transaction()?;
            let loaded = load_ledger_from_conn(&tx, day, true, now_ns, &times)?;
            (loaded, paper_splits::last_splits(&tx)?)
        };
        let current = prices
            .iter()
            .filter(|(i, _)| !self.not_current.contains(*i));
        let at = (loaded.today.day.unwrap_or(day), loaded.now_ns);
        note_prices(
            (&mut loaded.ledger, &mut loaded.today),
            current.map(|(i, price)| (i, *price)),
            &self.quote_times,
            &self.starts,
            &splits,
            at,
        );
        self.take(loaded);
        Ok(())
    }

    pub(crate) const fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Read-only reference to the in-memory synchronized [`PortfolioLedger`].
    #[must_use]
    pub const fn ledger(&self) -> &PortfolioLedger {
        &self.ledger
    }

    /// Whether the clock is known to have been wrong, so that the day of the last operation may not
    /// be the right one or may lack a trade.
    ///
    /// The daily loss limit then counts the whole loss since purchase if that is worse, and no gain
    /// offsets a loss. Worth a warning, because it may refuse orders for some days.
    #[must_use]
    pub const fn clock_in_doubt(&self) -> bool {
        self.clock_in_doubt
    }

    /// Allow or refuse orders that open a short position. Allowed unless changed.
    pub const fn set_allow_short(&mut self, allow_short: bool) {
        self.allow_short = allow_short;
    }

    /// Name the instruments whose prices in `marks` are not current market prices, for example a
    /// holding carried at cost. They still value the account, but are not kept as the last price,
    /// from which the next day's loss is counted.
    pub fn set_not_current(&mut self, instruments: BTreeSet<InstrumentId>) {
        self.not_current = instruments;
    }

    /// Say when the prices given with the next orders were made, and what their holdings were worth
    /// when the day began. It replaces what an earlier call said.
    ///
    /// Without this a price may be from any time before the order. Then it does not tell what the
    /// next day began with, and the daily loss limit counts from the cost or an older price.
    pub fn set_quote_dates(&mut self, dates: &BTreeMap<InstrumentId, QuoteDate>) {
        self.quote_times.clear();
        self.off_hours.clear();
        self.starts.clear();
        for (instrument, date) in dates {
            self.set_quote_date(instrument.clone(), *date);
        }
    }

    /// [`Self::set_quote_dates`] for one instrument. What was said of the others stays.
    pub fn set_quote_date(&mut self, instrument: InstrumentId, date: QuoteDate) {
        match date.ts_ns {
            Some(ts_ns) => {
                self.off_hours.remove(&instrument);
                self.quote_times.insert(instrument.clone(), ts_ns);
            }
            None => {
                self.quote_times.remove(&instrument);
                self.off_hours.insert(instrument.clone());
            }
        }
        match date.start {
            Some(start) => self.starts.insert(instrument, start),
            None => self.starts.remove(&instrument),
        };
    }

    /// Say when the newest price of `instrument` was made, for a caller that goes on giving it as a mark.
    pub fn set_quote_time(&mut self, instrument: InstrumentId, ts_ns: i64) {
        self.off_hours.remove(&instrument);
        self.quote_times.insert(instrument, ts_ns);
    }

    /// Whether to ask for a quote of `instrument` and give its date to [`Self::set_quote_date`]: nobody has yet,
    /// or it is from before the last split. Then it was one of an old share and counts no more.
    pub fn needs_quote_date(&self, instrument: &InstrumentId) -> Result<bool, EngineError> {
        let made_ns = self.quote_times.get(instrument).copied();
        let start_ns = self.starts.get(instrument).map(|start| start.made_ns);
        let Some(oldest) = made_ns.into_iter().chain(start_ns).min() else {
            return Ok(!self.off_hours.contains(instrument));
        };
        let last = paper_splits::last_split(&self.conn, instrument)?;
        Ok(last.is_some_and(|(ex_ns, _)| oldest < ex_ns))
    }

    /// Deposit exact `money` into the persistent paper cash ledger.
    pub fn deposit(&mut self, money: Money) -> Result<(), EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let encoded_ccy = encode_currency(money.currency);
        let current_raw: Option<String> = tx
            .query_row(
                "SELECT amount FROM cash WHERE currency = ?1",
                params![&encoded_ccy],
                |r| r.get(0),
            )
            .optional()?;
        let current = match current_raw {
            Some(raw) => Money::new(decode_decimal(&raw, "cash.amount")?, money.currency),
            None => Money::zero(money.currency),
        };
        let updated = current.checked_add(money)?;
        tx.execute(
            "INSERT INTO cash (currency, amount) VALUES (?1, ?2)
             ON CONFLICT(currency) DO UPDATE SET amount = excluded.amount",
            params![encoded_ccy, updated.amount.to_string()],
        )?;
        // All of it, because another process may have traded since it was last loaded.
        let now_ns = WallClock::new().now_ns();
        let loaded = load_ledger_from_conn(&tx, utc_day_index(now_ns), true, now_ns, &[])?;
        tx.commit()?;
        self.take(loaded);
        Ok(())
    }

    /// Seed initial `money` into the paper cash ledger only when no balance row exists yet
    /// for `money.currency`. Returns `true` if seeded, `false` if the currency was already initialized.
    pub fn ensure_currency_cash(&mut self, money: Money) -> Result<bool, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let encoded_ccy = encode_currency(money.currency);
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM cash WHERE currency = ?1",
                params![&encoded_ccy],
                |r| r.get(0),
            )
            .optional()?;
        let seeded = exists.is_none();
        if seeded {
            tx.execute(
                "INSERT INTO cash (currency, amount) VALUES (?1, ?2)",
                params![encoded_ccy, money.amount.to_string()],
            )?;
        }
        let now_ns = WallClock::new().now_ns();
        let loaded = load_ledger_from_conn(&tx, utc_day_index(now_ns), true, now_ns, &[])?;
        tx.commit()?;
        self.take(loaded);
        Ok(seeded)
    }

    /// What each currency begins with when it is first used, instead of [`StartingCash::DEFAULT`].
    pub fn set_starting_cash(&mut self, cash: StartingCash) {
        self.starting_cash = cash;
    }

    /// Give the account its first cash in `currency`. Cash that is there already, however much, stays as it
    /// is. Returns `true` when the currency is new.
    pub fn begin_currency(&mut self, currency: Currency) -> Result<bool, EngineError> {
        self.ensure_currency_cash(self.starting_cash.of(currency))
    }

    /// What `currency` began with: its cash now, without every trade. `None` when it is new.
    pub fn began_with(&self, currency: Currency) -> Result<Option<Money>, EngineError> {
        let Some(now) = self.ledger.cash.get(&currency) else {
            return Ok(None);
        };
        // As they were booked: a split rounds the shares, and changes no cash.
        let mut stmt = self.conn.prepare(
            "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
             FROM fills WHERE fee_currency = ?1",
        )?;
        let fills = stmt.query_map(params![encode_currency(currency)], |row| {
            Ok(row_to_fill(row))
        })?;
        let mut amount = now.amount;
        for fill in fills {
            let traded = PortfolioLedger::cash_delta(&fill??, currency, Decimal::ONE)?;
            amount = amount
                .checked_sub(traded)
                .ok_or(EngineError::Overflow("cash at the start"))?;
        }
        let amount = amount.round_dp(currency.minor_scale()).normalize();
        Ok(Some(Money::new(amount, currency)))
    }

    /// Why the amount chosen for `currency` does nothing, when the account began it with another one.
    pub fn starting_cash_note(&self, currency: Currency) -> Result<Option<String>, EngineError> {
        let Some(chosen) = self.starting_cash.chosen(currency) else {
            return Ok(None);
        };
        let began = self.began_with(currency)?;
        Ok(began.filter(|began| began.amount != chosen.amount).map(|began| {
            format!(
                "`[paper] cash` for {currency} has no effect on this paper account: it began with {}, not {}. \
                 A new amount needs a new account",
                display_money(began.amount, currency),
                display_money(chosen.amount, currency),
            )
        }))
    }

    /// Place, cancel or amend an order for a caller that has just fetched `reference_price`.
    ///
    /// The order fills at once against that price or waits for a later one, which reaches it
    /// through [`Self::on_market`]. `Ioc` and `Fok` orders that do not fill are cancelled.
    ///
    /// When [`Self::set_quote_dates`] says that the price is left over from an earlier session, every
    /// order waits for the first price of the next one, see [`QuoteDate::is_tradable`].
    pub fn execute_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
    ) -> Result<ExecutionEvent, EngineError> {
        self.execute_order_with_marks(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            &BTreeMap::new(),
        )
    }

    /// Same as [`Self::execute_order`], accepting live mark prices for other open positions.
    pub fn execute_order_with_marks(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
    ) -> Result<ExecutionEvent, EngineError> {
        self.execute_order_at(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            marks,
            WallClock::new().now_ns(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_order_at(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        let quote = price_quote(intent.instrument().clone(), reference_price, now_ns);
        self.send_order(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            marks,
            Some(quote),
            now_ns,
        )
    }

    /// Place, cancel or amend an order that was decided on a finished bar.
    ///
    /// The bar's close, `reference_price`, serves only for the risk checks: it can no longer be
    /// traded. The order waits for the first price from `now_ns` on, given to [`Self::on_market`].
    /// Pass the bar's close time as `now_ns`, so that the next bar's open may fill it.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_for_next_price(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        self.send_order(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            marks,
            None,
            now_ns,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn send_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        quote: Option<MarketEvent>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        risk.validate()?;
        let client_order_id = intent.client_order_id();
        match intent {
            OrderIntent::Cancel { .. } => return self.cancel_order(client_order_id),
            OrderIntent::Amend { .. } => {
                intent.validate()?;
                match self.order_status(client_order_id)?.as_deref() {
                    None => return Err(EngineError::OrderNotFound(client_order_id.to_string())),
                    Some("open" | "accepted") => {}
                    Some(status) => {
                        return Ok(ExecutionEvent::Rejected {
                            client_order_id: client_order_id.to_string(),
                            reason: format!("cannot amend order in status {status}"),
                        });
                    }
                }
            }
            OrderIntent::Submit { .. } => {}
        }
        paper_units::check_typed_prices(intent, reference_price)?;
        let mut last_prices = marks.clone();
        last_prices.insert(intent.instrument().clone(), reference_price);
        // A finished bar can have opened the day before it closed, and so can the next to arrive.
        // It may then still belong to that day, whose loss must not be forgotten.
        let today = utc_day_index(now_ns) - i64::from(quote.is_none());
        let quoted = if quote.is_some() {
            let all = last_prices.keys();
            all.filter(|i| !self.not_current.contains(i))
                .cloned()
                .collect()
        } else {
            BTreeSet::new()
        };
        let by_clock = quote.is_some();
        let must_fill = quote.is_some() && cost_model.is_intraday();
        let closed = quote.is_some() && self.is_closed(intent.instrument(), now_ns);
        let quote = quote.filter(|_| !closed);
        let operation = Operation {
            limits: risk,
            terms: OrderTerms::Fixed {
                currency,
                cost_model: Box::new(cost_model.clone()),
            },
            last_prices,
            prices: quote.into_iter().map(NewPrice::from).collect(),
            day: today,
            by_clock,
            quoted,
            now_ns,
        };
        let (mut events, _) = self.operate(operation, Some(intent), |sim, _, now_ns, sent| {
            let intent = sent.unwrap_or(intent);
            let client_order_id = intent.client_order_id();
            sim.end_stale_day_orders(today);
            let events = sim.submit_today(intent, now_ns)?;
            let waits = matches!(events[..], [ExecutionEvent::Accepted { .. }]);
            if must_fill && waits && matches!(intent, OrderIntent::Submit { .. }) {
                return Err(if closed {
                    intraday_when_closed()
                } else {
                    intraday_would_wait(reference_price)
                });
            }
            // The caller's price has no date: at a weekend it is Friday's. Do not count its day.
            if matches!(intent, OrderIntent::Submit { .. }) {
                for w in &mut sim.waiting {
                    if w.order.client_order_id == client_order_id {
                        w.first_day = None;
                        if closed {
                            w.eligible_ns = after_close(&w.order.instrument, w.eligible_ns);
                        }
                    }
                }
            }
            Ok(events)
        })?;
        // One price without depth gives one answer: filled, waiting, cancelled or refused.
        debug_assert_eq!(events.len(), 1);
        events
            .pop()
            .ok_or_else(|| EngineError::OrderNotFound(client_order_id.to_string()))
    }

    /// Give a new price to the open orders of its instrument: fill the ones it reaches and end
    /// those whose day is over. Returns what happened, to orders from any process.
    ///
    /// `marks` are prices of the other holdings. While one is missing, orders that would add risk
    /// in its currency keep waiting; exits still fill. `now_ns` is a bar's close time, or the
    /// clock's time for a live quote, also when the quote is dated later: that shows a wrong clock.
    /// A fill from a bar carries the bar's open time.
    pub fn on_market(
        &mut self,
        event: &MarketEvent,
        limits: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.on_prices(vec![event.clone().into()], limits, marks, now_ns)
    }

    /// [`Self::on_market`] for the prices of several instruments that count at the same moment, such as
    /// one open. When the cash does not pay for every order, they get it in the order they were placed,
    /// as in a backtest, and not in the order of `prices`.
    pub fn on_prices(
        &mut self,
        prices: Vec<NewPrice>,
        limits: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.meet_market(prices, limits, marks, now_ns, SimBroker::on_prices)
    }

    /// Show finished bars that are not the newest prices to the orders that the volume limits, see
    /// [`crate::OrderSize`]: minutes of the running day, or the day itself once it is over.
    ///
    /// With `exits_only` only those see them that can do no more than reduce a position.
    pub fn on_volume(
        &mut self,
        bars: impl IntoIterator<Item = impl Into<NewPrice>>,
        exits_only: bool,
        limits: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let bars = bars.into_iter().map(Into::into);
        let show = |sim: &mut SimBroker, bars: &[NewPrice], _| sim.count_volume(bars, exits_only);
        self.meet_market(bars.collect(), limits, marks, now_ns, show)
    }

    /// What the volume did to orders since the last call, for the user.
    pub fn take_size_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.size_notes)
    }

    fn meet_market(
        &mut self,
        prices: Vec<NewPrice>,
        limits: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
        show: impl FnOnce(&mut SimBroker, &[NewPrice], i64) -> Vec<ExecutionEvent>,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let days = prices.iter().map(|p| event_day(&p.event, now_ns));
        let is_bar = |p: &NewPrice| matches!(p.event, MarketEvent::Bar(_));
        let operation = Operation {
            limits,
            // Waiting orders carry their own terms.
            terms: OrderTerms::PerInstrument {
                fallback: Currency::USD,
            },
            last_prices: marks.clone(),
            day: days.max().unwrap_or_else(|| utc_day_index(now_ns)),
            by_clock: !prices.iter().any(is_bar),
            prices,
            // A price may be an old bar, and the marks newer than it.
            quoted: BTreeSet::new(),
            now_ns,
        };
        let show = |sim: &mut SimBroker, prices: &[NewPrice], now_ns, _: Option<&OrderIntent>| {
            Ok(show(sim, prices, now_ns))
        };
        let (events, _) = self.operate(operation, None, show)?;
        Ok(events)
    }

    /// [`Self::on_market`] for the orders that only reduce a position. The others do not see the
    /// price and go on waiting, whatever `limits` say.
    pub fn on_price_for_exits(
        &mut self,
        price: &NewPrice,
        limits: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.meet_market(
            vec![price.clone()],
            limits,
            marks,
            now_ns,
            |sim, _, now_ns| sim.on_price_for_exits(price, now_ns),
        )
    }

    /// Say which split of `instrument` was the last, from [`Self::last_split`], when the quantity of the next
    /// orders in it was chosen. When another program books one before such an order is placed, the order is
    /// refused: it is for the old number of shares.
    pub fn expect_split(&mut self, instrument: &InstrumentId, last: Option<(i64, SplitRatio)>) {
        self.known_split = Some((instrument.canonical(), last));
    }

    /// Say that the ids of the next orders come from the clock. Programs that waited for each other go on in the
    /// same moment and can read the same time. An id that is taken then becomes the next free one, in the
    /// transaction that books the order. Without this the order is refused, because it can be a request that was
    /// sent twice.
    pub fn use_free_ids(&mut self) {
        self.free_ids = true;
    }

    /// Whether the price given with an order for `instrument` is left over from an earlier session.
    /// Without a date it is taken as current.
    fn is_closed(&self, instrument: &InstrumentId, now_ns: i64) -> bool {
        let ts_ns = self.quote_times.get(instrument).copied();
        let date = QuoteDate { ts_ns, start: None };
        (ts_ns.is_some() || self.off_hours.contains(instrument))
            && !date.is_tradable(instrument, now_ns)
    }

    /// The last market price seen for `instrument`, however old.
    pub fn last_seen_price(&self, instrument: &InstrumentId) -> Result<Option<Price>, EngineError> {
        Ok(load_trading_day(&self.conn)?
            .seen
            .get(instrument)
            .map(|seen| seen.price))
    }

    /// Orders waiting for a price, in the order they were placed.
    pub fn open_orders(&self) -> Result<Vec<OpenOrder>, EngineError> {
        let waiting = load_waiting_from_conn(&self.conn, &self.ledger)?;
        Ok(waiting.into_iter().map(|(w, _)| w.shown()).collect())
    }

    /// Load the stored state into a [`SimBroker`], run `action` on it and save what changed.
    ///
    /// Everything happens in one `BEGIN IMMEDIATE` transaction: a second process waits for it and
    /// then sees the orders this one filled as closed, so no order fills twice. When `action`
    /// fails only the day and the prices given are saved. `submitted` is the intent to send, if any.
    /// `action` gets it back, with another id where [`Self::use_free_ids`] asks for one.
    // ponytail: rebuilds positions from every stored fill each time. Store positions once ledgers
    // hold enough fills for that to show.
    fn operate(
        &mut self,
        mut operation: Operation<'_>,
        submitted: Option<&OrderIntent>,
        action: impl FnOnce(
            &mut SimBroker,
            &[NewPrice],
            i64,
            Option<&OrderIntent>,
        ) -> Result<Vec<ExecutionEvent>, EngineError>,
    ) -> Result<(Vec<ExecutionEvent>, SimBroker), EngineError> {
        let mut quote_times: Vec<_> = self.quote_times.iter().map(|(i, ts)| (i, *ts)).collect();
        for price in &operation.prices {
            if let MarketEvent::Tick(tick) = &price.event {
                quote_times.push((&tick.instrument, tick.ts_ns));
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let loaded = load_ledger_from_conn(
            &tx,
            operation.day,
            operation.by_clock,
            operation.now_ns,
            &quote_times,
        )?;
        let Loaded {
            ledger,
            today,
            stored_day,
            doubt,
            fill_seq,
            now_ns,
        } = loaded;
        if let Some(OrderIntent::Submit { instrument, .. }) = submitted
            && let Some(changed) = paper_units::conflict(&tx, &ledger, instrument)?
        {
            return Err(changed);
        }
        self.renamed.see(&self.ledger, &ledger);
        self.renamed.price(
            &ledger,
            &mut operation.last_prices,
            &mut self.quote_times,
            &mut self.not_current,
        );
        // A holding whose price is in another unit now counts as one without a price.
        let (mut usable, mut changed) = (BTreeMap::new(), BTreeMap::new());
        for (instrument, price) in std::mem::take(&mut operation.last_prices) {
            match paper_units::conflict(&tx, &ledger, &instrument)? {
                None => {
                    usable.insert(instrument, price);
                }
                Some(why) => {
                    changed.insert(instrument, why);
                }
            }
        }
        // Nor does one count that can be of a new share while the holding is still in old ones, or the other
        // way round. That of the order itself was settled by its sender.
        let splits = paper_splits::last_splits(&tx)?;
        let mut looked = paper_splits::look_prices(&tx)?;
        let own = submitted.map(OrderIntent::instrument);
        let mut in_doubt = BTreeSet::new();
        usable.retain(|instrument, price| {
            let seen = today.seen.get(instrument);
            let seen = seen.map(|seen| (seen.price, seen.date.ts_ns));
            let seen =
                paper_splits::last_known(&ledger, instrument, seen, looked.remove(instrument));
            let counts = own == Some(instrument)
                || !self.split_unknown.is_of_other_shares(
                    instrument,
                    (seen.map(|(price, _)| price), *price),
                    self.quote_times.get(instrument).copied(),
                    splits.get(instrument),
                    now_ns,
                );
            if !counts {
                changed.insert(instrument.clone(), EngineError::SplitUnknown);
                in_doubt.insert(instrument.clone());
            }
            counts
        });
        operation.last_prices = usable;
        let by_clock = operation.by_clock;
        // Nor do orders meet such a price. See `Self::currency_conflict`, which callers show to the user.
        let mut prices = Vec::with_capacity(operation.prices.len());
        for price in operation.prices {
            if paper_units::conflict(&tx, &ledger, price.event.instrument())?.is_none() {
                prices.push(price);
            }
        }
        let unusable = submitted.is_none() && prices.is_empty();
        let seen_before = today.seen.clone();
        let before = load_waiting_from_conn(&tx, &ledger)?;
        let (fills_before, cash_before) = (ledger.fills.len(), ledger.cash.clone());

        let mut sim = SimBroker::new(
            ledger,
            *operation.limits,
            operation.terms,
            FillTiming::NextOpen,
            self.allow_short,
        )?;
        sim.venue_prefix = "paper";
        sim.venue_seq = fill_seq;
        sim.today = today;
        let day = sim.today.day.unwrap_or(operation.day);
        let quoted = operation.quoted.iter();
        note_prices(
            (&mut sim.ledger, &mut sim.today),
            quoted.filter_map(|i| Some((i, *operation.last_prices.get(i)?))),
            &self.quote_times,
            &self.starts,
            &splits,
            (day, now_ns),
        );
        sim.last_prices = operation.last_prices;
        sim.in_doubt = in_doubt;
        sim.current = prices.last().map(|price| price.event.clone());
        sim.waiting = before.iter().map(|(w, _)| w.clone()).collect();

        let mut duplicate = match submitted {
            Some(OrderIntent::Submit {
                client_order_id, ..
            }) => status_of(&tx, client_order_id)?.is_some(),
            _ => false,
        };
        let mut renamed = submitted.filter(|_| duplicate && self.free_ids).cloned();
        if let Some(OrderIntent::Submit {
            client_order_id, ..
        }) = &mut renamed
        {
            *client_order_id = next_free_id(&tx, client_order_id)?;
            duplicate = false;
        }
        let submitted = renamed.as_ref().or(submitted);
        let began = (sim.today.clone(), sim.ledger.today.clone());
        // In this transaction, so that no other program can book one in between.
        let split_since = match (submitted, &self.known_split) {
            (Some(OrderIntent::Submit { instrument, .. }), Some((id, known)))
                if instrument.canonical() == *id =>
            {
                let last = paper_splits::last_split(&tx, instrument)?;
                last.filter(|_| last != *known).map(|(_, ratio)| {
                    let held = sim.ledger.position(instrument).map(Position::net_qty);
                    paper_splits::split_since(instrument, ratio, held.unwrap_or_default())
                })
            }
            _ => None,
        };
        // Its own quote does not have to fit, but it has to be one of the shares that are held. An order decided
        // on a finished bar has no quote.
        let old_price = own.filter(|own| {
            if !by_clock {
                return false;
            }
            let made_ns = self.quote_times.get(*own).copied();
            paper_splits::is_of_old_share(made_ns, splits.get(*own))
        });
        let acted = if unusable {
            Ok(Vec::new())
        } else if let (Some(own), None) = (old_price, &split_since) {
            Ok(vec![ExecutionEvent::Rejected {
                client_order_id: submitted.map_or("", OrderIntent::client_order_id).into(),
                reason: format!(
                    "the last price of {own} is from before its split. Try again when there is a new one"
                ),
            }])
        } else if let Some(what) = split_since {
            Ok(vec![ExecutionEvent::Rejected {
                client_order_id: submitted.map_or("", OrderIntent::client_order_id).into(),
                reason: format!("{what}. Check the quantity and send it again"),
            }])
        } else if duplicate {
            let client_order_id = submitted.map_or("", OrderIntent::client_order_id).into();
            Ok(vec![ExecutionEvent::Rejected {
                client_order_id,
                reason: "an order with this id already exists".into(),
            }])
        } else {
            action(&mut sim, &prices, now_ns, submitted)
        };
        let events = match acted {
            Ok(events) => events,
            Err(e) => {
                // The day has begun and its prices were seen, whatever became of the order.
                save_trading_day(&tx, stored_day, &seen_before, &began.0, &began.1, doubt)?;
                tx.commit()?;
                if let EngineError::UnpricedHolding { instrument, .. } = &e
                    && let Some(why) = changed.get(instrument)
                {
                    return Err(EngineError::CurrencyChanged(format!(
                        "{instrument} is held without a usable price, so orders that add risk in its currency are \
                         refused: {why}"
                    )));
                }
                return Err(e);
            }
        };

        for waiting in &sim.waiting {
            let id = &waiting.order.client_order_id;
            match before.iter().find(|(b, _)| b.order.client_order_id == *id) {
                Some((b, false)) if b == waiting => {}
                Some(_) => update_waiting(&tx, waiting)?,
                None => {
                    insert_order(&tx, &waiting.order, &waiting.venue_order_id, "open")?;
                    update_waiting(&tx, waiting)?;
                }
            }
        }
        let waits = |id: &str| sim.waiting.iter().any(|w| w.order.client_order_id == id);
        for (order, _) in &before {
            let id = &order.order.client_order_id;
            if !waits(id) {
                tx.execute(
                    "UPDATE orders SET status = ?2 WHERE client_order_id = ?1",
                    params![id, final_status(&events, id)],
                )?;
            }
        }
        if let Some(OrderIntent::Submit {
            client_order_id,
            instrument,
            side,
            qty,
            order_type,
            tif,
        }) = submitted
            && !duplicate
            && !waits(client_order_id)
        {
            let status = final_status(&events, client_order_id);
            // A refused order has no number yet, but every stored order needs its own.
            if sim.venue_seq == fill_seq {
                sim.venue_seq = sim.venue_seq.saturating_add(1);
            }
            let order = OpenOrder {
                client_order_id: client_order_id.clone(),
                instrument: instrument.clone(),
                side: *side,
                qty: *qty,
                order_type: *order_type,
                tif: *tif,
                placed_ns: now_ns,
                by_volume: None,
            };
            insert_order(&tx, &order, &format!("paper-{}", sim.venue_seq), status)?;
        }
        if let Some(OrderIntent::Submit { instrument, .. }) = submitted
            && !matches!(events[..], [ExecutionEvent::Rejected { .. }])
        {
            paper_units::save(&tx, instrument)?;
        }
        for fill in &sim.ledger.fills[fills_before..] {
            let day = sim.today.day.unwrap_or(operation.day);
            insert_fill(&tx, fill, within_day(now_ns, day))?;
        }
        save_trading_day(
            &tx,
            stored_day,
            &seen_before,
            &sim.today,
            &sim.ledger.today,
            doubt,
        )?;
        for (currency, cash) in &sim.ledger.cash {
            if cash_before.get(currency) != Some(cash) {
                tx.execute(
                    "INSERT INTO cash (currency, amount) VALUES (?1, ?2)
                     ON CONFLICT(currency) DO UPDATE SET amount = excluded.amount",
                    params![encode_currency(*currency), cash.amount.to_string()],
                )?;
            }
        }
        tx.commit()?;
        if self.told {
            // A day order that ran out leaves without an event of its own.
            let ended = before.iter().map(|(w, _)| &w.order.client_order_id);
            let ended = ended.filter(|id| {
                !events.iter().any(|e| e.client_order_id() == *id)
                    && !sim.waiting.iter().any(|w| w.order.client_order_id == **id)
            });
            let ended = ended.map(|id| ExecutionEvent::Cancelled {
                client_order_id: id.clone(),
            });
            let told: Vec<_> = ended.chain(events.iter().cloned()).collect();
            announce_orders(&told, &before, submitted, &sim.waiting);
            announce_daily_loss(&sim, operation.limits.max_daily_loss, day);
        }
        self.size_notes.append(&mut sim.notes);
        self.fill_seq = sim.venue_seq;
        self.clock_in_doubt = doubt != Doubt::None;
        self.ledger = std::mem::take(&mut sim.ledger);
        Ok((events, sim))
    }

    /// Current persisted status of an order (`open`, `accepted`, `filled`, `cancelled`, `rejected`),
    /// or `None` if no order with `client_order_id` exists in this account.
    pub fn order_status(&self, client_order_id: &str) -> Result<Option<String>, EngineError> {
        status_of(&self.conn, client_order_id)
    }

    /// Return all non-flat positions in deterministic instrument order.
    pub fn positions(&self) -> Result<Vec<Position>, EngineError> {
        Ok(self
            .ledger
            .positions
            .values()
            .filter(|p| !p.net_qty().is_zero())
            .cloned()
            .collect())
    }

    /// Return all cash balances ordered deterministically by currency. They are as old as
    /// [`Self::positions`], so that the two always fit together.
    pub fn cash_balances(&self) -> Result<Vec<Money>, EngineError> {
        Ok(self.ledger.cash.values().copied().collect())
    }

    /// Return the most recent `limit` persisted fills (newest first).
    pub fn recent_fills(&self, limit: usize) -> Result<Vec<Fill>, EngineError> {
        let mut stmt = self.conn.prepare(
            "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
             FROM fills
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| Ok(row_to_fill(row)))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item??);
        }
        Ok(out)
    }

    /// Return all persisted fills for a specific `client_order_id` (newest first).
    pub fn fills_for_order(&self, client_order_id: &str) -> Result<Vec<Fill>, EngineError> {
        fills_of(&self.conn, client_order_id)
    }

    /// Orders placed to wait for a price from after `ns`, whatever became of them, in the order in which they
    /// were placed: id, instrument and the time from which a price could fill them then.
    pub fn orders_after(&self, ns: i64) -> Result<Vec<(String, InstrumentId, i64)>, EngineError> {
        let sql =
            "SELECT client_order_id, instrument, ts_ns FROM orders WHERE ts_ns > ?1 ORDER BY rowid";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![ns], |r| {
            Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, instrument, from_ns) = row?;
            out.push((id, instrument.parse()?, from_ns));
        }
        Ok(out)
    }

    /// Whether an order was ever placed on this account.
    pub fn knows_order(&self, client_order_id: &str) -> Result<bool, EngineError> {
        Ok(self.order_status(client_order_id)?.is_some())
    }

    /// What became of an order that this program may not have watched, as [`Self::on_market`] would have
    /// told it. Empty while the order waits. The reason of a refusal is not stored.
    pub fn outcome(&self, client_order_id: &str) -> Result<Vec<ExecutionEvent>, EngineError> {
        // Both of the same moment: another program can fill the order in between.
        let moment = self.conn.unchecked_transaction()?;
        let status = status_of(&moment, client_order_id)?;
        let mut fills = fills_of(&moment, client_order_id)?;
        drop(moment);
        fills.reverse();
        let mut events: Vec<_> = fills.into_iter().map(ExecutionEvent::Filled).collect();
        let client_order_id = client_order_id.to_string();
        match status.as_deref() {
            // What the cash did not pay for. An older version saved it as cancelled when a part had filled.
            Some("rejected") => {}
            // By the user, or the rest of an order that the volume cut.
            Some("cancelled") => {
                events.push(ExecutionEvent::Cancelled { client_order_id });
                return Ok(events);
            }
            _ => return Ok(events),
        }
        events.push(ExecutionEvent::Rejected {
            client_order_id,
            reason: "refused when its price came".into(),
        });
        Ok(events)
    }

    /// Return up to `limit` persisted fills, optionally filtering by `client_order_id` before limiting.
    pub fn recent_fills_filtered(
        &self,
        client_order_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Fill>, EngineError> {
        match client_order_id {
            Some(oid) => {
                let mut stmt = self.conn.prepare(
                    "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
                     FROM fills
                     WHERE client_order_id = ?1
                     ORDER BY id DESC
                     LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![oid, limit as i64], |row| Ok(row_to_fill(row)))?;
                let mut out = Vec::new();
                for item in rows {
                    out.push(item??);
                }
                Ok(out)
            }
            None => self.recent_fills(limit),
        }
    }

    /// Cancel the waiting purchases whose id is `own`, but not those that only close a short position, see
    /// [`opening_buys`]. The position is the one of this moment: no other program trades in between.
    pub fn cancel_opening_buys(
        &mut self,
        own: impl Fn(&str) -> bool,
    ) -> Result<Vec<OpenOrder>, EngineError> {
        let mut ended = Vec::new();
        self.with_current(|conn, ledger| {
            let waiting = load_waiting_from_conn(conn, ledger)?;
            let waiting = waiting.into_iter().map(|(order, _)| order.shown());
            ended = opening_buys(waiting.filter(|o| own(&o.client_order_id)), ledger);
            for order in &ended {
                conn.execute(
                    "UPDATE orders SET status = 'cancelled' WHERE client_order_id = ?1",
                    params![order.client_order_id],
                )?;
            }
            Ok(())
        })?;
        for order in ended.iter().filter(|_| self.told) {
            let (qty, instrument) = (order.qty.as_decimal(), order.instrument.to_string());
            announce_cancelled(&order.client_order_id, "Buy", &qty.to_string(), &instrument);
        }
        Ok(ended)
    }

    /// Cancel an open/accepted order by `client_order_id` in the SQLite orders table.
    pub fn cancel_order(&mut self, client_order_id: &str) -> Result<ExecutionEvent, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match status_of(&tx, client_order_id)?.as_deref() {
            Some("open") | Some("accepted") => {
                tx.execute(
                    "UPDATE orders SET status = 'cancelled' WHERE client_order_id = ?1",
                    params![client_order_id],
                )?;
                let order: (String, String, String) = tx.query_row(
                    "SELECT side, qty, instrument FROM orders WHERE client_order_id = ?1",
                    params![client_order_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                tx.commit()?;
                if self.told {
                    let (side, qty, instrument) = order;
                    announce_cancelled(client_order_id, &side, &qty, &instrument);
                }
                Ok(ExecutionEvent::Cancelled {
                    client_order_id: client_order_id.to_string(),
                })
            }
            Some(other) => Ok(ExecutionEvent::Rejected {
                client_order_id: client_order_id.to_string(),
                reason: format!("cannot cancel order in status {other}"),
            }),
            None => Err(EngineError::OrderNotFound(client_order_id.to_string())),
        }
    }

    /// Tell the alert targets of an order that a split has ended.
    pub(crate) fn tell_cancelled(&self, order: &OpenOrder) {
        if self.told {
            let (side, qty) = (encode_side(order.side), order.qty.as_decimal().to_string());
            let instrument = order.instrument.to_string();
            announce_cancelled(&order.client_order_id, side, &qty, &instrument);
        }
    }

    /// Insert a resting open order record (useful for testing cancellation or pending order flows).
    pub fn record_open_order(
        &mut self,
        intent: &OrderIntent,
        ts_ns: i64,
    ) -> Result<String, EngineError> {
        intent.validate()?;
        let OrderIntent::Submit {
            client_order_id,
            instrument,
            side,
            qty,
            order_type,
            tif,
        } = intent
        else {
            return Err(EngineError::InvalidParameter {
                name: "intent",
                detail: "record_open_order requires OrderIntent::Submit".into(),
            });
        };
        let venue_order_id = self.next_venue_order_id();
        self.conn.execute(
            "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'open', ?8)",
            params![
                client_order_id,
                venue_order_id,
                instrument.canonical().to_string(),
                encode_side(*side),
                qty.as_decimal().to_string(),
                serde_json::to_string(order_type)?,
                serde_json::to_string(tif)?,
                ts_ns,
            ],
        )?;
        Ok(venue_order_id)
    }

    /// Persist the signal-bar close timestamp that originated `client_order_id`, without bumping
    /// `PRAGMA user_version` so older programs can keep reading the account.
    pub fn record_order_signal(
        &mut self,
        client_order_id: &str,
        signal_ns: i64,
    ) -> Result<(), EngineError> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS order_signals (
                client_order_id TEXT PRIMARY KEY,
                signal_ns       INTEGER NOT NULL
            )",
            [],
        )?;
        self.conn.execute(
            "INSERT INTO order_signals (client_order_id, signal_ns)
             VALUES (?1, ?2)
             ON CONFLICT(client_order_id) DO UPDATE SET signal_ns = excluded.signal_ns",
            params![client_order_id, signal_ns],
        )?;
        Ok(())
    }

    /// Map of stored `client_order_id` to its originating signal-bar close timestamp, if recorded.
    pub fn order_signals(&self) -> Result<BTreeMap<String, i64>, EngineError> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'order_signals')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(BTreeMap::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT client_order_id, signal_ns FROM order_signals")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, signal_ns): (String, i64) = row?;
            out.insert(id, signal_ns);
        }
        Ok(out)
    }

    fn next_venue_order_id(&mut self) -> String {
        self.fill_seq = self.fill_seq.saturating_add(1);
        format!("paper-{}", self.fill_seq)
    }

    pub(crate) fn reload_ledger(&mut self) -> Result<(), EngineError> {
        self.reload_ledger_at(WallClock::new().now_ns())
    }

    pub(crate) fn reload_ledger_at(&mut self, now_ns: i64) -> Result<(), EngineError> {
        let day = utc_day_index(now_ns);
        // Cash and fills have to come from one snapshot, or a trade in between shows in only one.
        let tx = self.conn.transaction()?;
        let loaded = load_ledger_from_conn(&tx, day, true, now_ns, &[])?;
        tx.commit()?;
        self.take(loaded);
        Ok(())
    }

    /// Do `work` on the account as it is now, in one write transaction, so that no other program trades
    /// meanwhile. Nothing is saved when it fails.
    pub(crate) fn with_current(
        &mut self,
        work: impl FnOnce(&Connection, &PortfolioLedger) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let now_ns = WallClock::new().now_ns();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let load = || load_ledger_from_conn(&tx, utc_day_index(now_ns), true, now_ns, &[]);
        work(&tx, &load()?.ledger)?;
        let loaded = load()?;
        tx.commit()?;
        self.take(loaded);
        Ok(())
    }

    fn take(&mut self, loaded: Loaded) {
        self.clock_in_doubt = loaded.doubt != Doubt::None;
        self.renamed.see(&self.ledger, &loaded.ledger);
        self.ledger = loaded.ledger;
        self.fill_seq = loaded.fill_seq;
    }
}

/// Paper account as a [`Broker`], so that [`crate::step`] can run a strategy on it.
///
/// Each order is booked in its own instrument's currency with that instrument's default costs, and
/// the account must already hold cash in it, see [`PaperBackplane::ensure_currency_cash`].
/// Order ids are stored for good, so a new run needs ids no earlier run has used.
pub struct PaperBroker<'a> {
    /// Checked on every price and order. Change it to arm the kill switch during a run.
    pub limits: RiskLimits,
    paper: &'a mut PaperBackplane,
    fallback: Currency,
    last_prices: BTreeMap<InstrumentId, Price>,
    current: Option<MarketEvent>,
    /// Marked since the last operation.
    marked: BTreeSet<InstrumentId>,
}

impl<'a> PaperBroker<'a> {
    /// Broker over `paper`. `fallback` is the currency of instruments whose own is not known.
    #[must_use]
    pub const fn new(
        paper: &'a mut PaperBackplane,
        limits: RiskLimits,
        fallback: Currency,
    ) -> Self {
        Self {
            limits,
            paper,
            fallback,
            last_prices: BTreeMap::new(),
            current: None,
            marked: BTreeSet::new(),
        }
    }

    /// Set the price of a holding the run gets no events for. Orders that add risk need one for
    /// every holding in their currency. It counts as seen at the next price or order, and may be
    /// from any time before.
    pub fn mark(&mut self, instrument: InstrumentId, price: Price) {
        self.marked.insert(instrument.clone());
        self.last_prices.insert(instrument, price);
    }

    /// Say what a holding was worth when a day began, for the daily loss limit. Needed when the run
    /// did not see its last price before that day.
    pub fn set_start(&mut self, instrument: InstrumentId, start: StartPrice) {
        self.paper.starts.insert(instrument, start);
    }

    fn operate(
        &mut self,
        submitted: Option<&OrderIntent>,
        day: i64,
        now_ns: i64,
        action: impl FnOnce(
            &mut SimBroker,
            &[NewPrice],
            i64,
        ) -> Result<Vec<ExecutionEvent>, EngineError>,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let operation = Operation {
            limits: &self.limits,
            terms: OrderTerms::PerInstrument {
                fallback: self.fallback,
            },
            last_prices: self.last_prices.clone(),
            prices: self
                .current
                .clone()
                .map(NewPrice::from)
                .into_iter()
                .collect(),
            day,
            by_clock: !matches!(self.current, Some(MarketEvent::Bar(_))),
            quoted: self.marked.clone(),
            now_ns,
        };
        let action = |sim: &mut SimBroker, prices: &[NewPrice], now_ns, _: Option<&OrderIntent>| {
            action(sim, prices, now_ns)
        };
        let (events, sim) = self.paper.operate(operation, submitted, action)?;
        self.last_prices = sim.last_prices;
        self.current = sim.current;
        self.marked.clear();
        Ok(events)
    }
}

impl Broker for PaperBroker<'_> {
    fn on_market(
        &mut self,
        event: &MarketEvent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        // Of the event before, whose kind says whether `now_ns` is the clock's time.
        self.current = Some(event.clone());
        self.operate(None, event_day(event, now_ns), now_ns, |sim, _, now_ns| {
            Ok(sim.on_market(event, now_ns))
        })
    }

    /// A failure is reported as a refusal, because nothing was stored: the run goes on.
    fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let day = order_day(self.current.as_ref(), now_ns);
        let sent = self.operate(Some(intent), day, now_ns, |sim, _, now_ns| {
            sim.submit_today(intent, now_ns)
        });
        Ok(sent.unwrap_or_else(|e| {
            vec![ExecutionEvent::Rejected {
                client_order_id: intent.client_order_id().to_string(),
                reason: e.to_string(),
            }]
        }))
    }

    fn ledger(&self) -> &PortfolioLedger {
        self.paper.ledger()
    }

    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price> {
        &self.last_prices
    }

    fn waiting_orders(&self) -> Result<Vec<OpenOrder>, EngineError> {
        self.paper.open_orders()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{SessionState, Tick, TimeInForce};

    fn test_risk() -> RiskLimits {
        RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(10000),
            kill_switch_armed: false,
        }
    }

    /// 10 shares bought at 100 on day 20,000, looked at on the next day at 80.
    #[test]
    fn a_look_on_the_next_day_agrees_with_the_order_check() {
        let dir = std::env::temp_dir().join(format!("sw-next-day-{}", std::process::id()));
        let id: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = |p| Price::try_new(p).unwrap();
        let hour = 3_600 * 1_000_000_000;
        let today = 20_001;
        let now = (today * 24 + 16) * hour;
        let start = StartPrice {
            price: px(dec!(90)),
            day: today,
            made_ns: 0,
        };
        // Known to have begun at 90 the day has lost 100; unknown, it counts from the last price seen.
        for (name, start, lost) in [("known", Some(start), dec!(100)), ("last", None, dec!(200))] {
            let dir = dir.join(name);
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("paper.db");
            let buy = |paper: &mut PaperBackplane, client_id: &str, qty, price, limit, at| {
                let order = OrderIntent::Submit {
                    client_order_id: client_id.into(),
                    instrument: id.clone(),
                    side: Side::Buy,
                    qty: Qty::new(qty),
                    order_type: OrderType::Limit { price: px(price) },
                    tif: TimeInForce::Day,
                };
                let risk = RiskLimits {
                    max_daily_loss: limit,
                    ..test_risk()
                };
                let marks = BTreeMap::from([(id.clone(), px(price))]);
                let costs = CostModel::none();
                paper
                    .execute_order_at(&order, px(price), Currency::USD, &costs, &risk, &marks, at)
                    .unwrap()
            };
            let mut paper = PaperBackplane::open(&path).unwrap();
            paper
                .deposit(Money::new(dec!(10000), Currency::USD))
                .unwrap();
            buy(
                &mut paper,
                "a",
                dec!(10),
                dec!(100),
                dec!(5000),
                now - 24 * hour,
            );
            drop(paper);

            let dates = BTreeMap::from([(
                id.clone(),
                QuoteDate {
                    ts_ns: Some(now),
                    start,
                },
            )]);
            let prices = BTreeMap::from([(id.clone(), px(dec!(80)))]);
            let mut look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
            look.set_quote_dates(&dates);
            look.look_at_time(&prices, now).unwrap();
            let result = look
                .ledger()
                .today_pnl(Currency::USD, |i| prices.get(i).copied());
            assert_eq!(result.unwrap().0, -lost, "{name}");
            assert!(look.is_current());
            drop(look);

            let mut paper = PaperBackplane::open(&path).unwrap();
            paper.set_quote_dates(&dates);
            let at = buy(&mut paper, "b", dec!(1), dec!(80), lost, now);
            assert!(
                matches!(at, ExecutionEvent::Rejected { .. }),
                "{name}: {at:?}"
            );
            let above = buy(&mut paper, "c", dec!(1), dec!(80), lost + dec!(0.01), now);
            assert!(
                !matches!(above, ExecutionEvent::Rejected { .. }),
                "{name}: {above:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A time such as `2026-12-21T14:30:00Z`, in December 2026.
    fn utc(raw: &str) -> i64 {
        let part = |at: usize| raw[at..at + 2].parse::<i64>().unwrap();
        assert!(raw.starts_with("2026-12-") && raw.ends_with('Z'));
        let day = 20_788 + part(8) - 1;
        (((day * 24 + part(11)) * 60 + part(14)) * 60 + part(17)) * 1_000_000_000
    }

    fn quote_at(instrument: &str, price: Decimal, ts_ns: i64, session: SessionState) -> Tick {
        Tick {
            instrument: instrument.parse().unwrap(),
            ts_ns,
            last: Price::try_new(price).unwrap(),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session,
        }
    }

    /// An account with cash in the currency of `quote`, and what became of a buy of 10 at that quote.
    fn buy_at_quote(
        quote: &Tick,
        order_type: OrderType,
        costs: &CostModel,
        now_ns: i64,
    ) -> (PaperBackplane, Result<ExecutionEvent, EngineError>) {
        let currency = quote.instrument.infer_currency(Currency::USD);
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper.deposit(Money::new(dec!(100000), currency)).unwrap();
        let date = QuoteDate::of(quote, None, now_ns);
        paper.set_quote_dates(&BTreeMap::from([(quote.instrument.clone(), date)]));
        let buy = OrderIntent::Submit {
            client_order_id: "buy".into(),
            instrument: quote.instrument.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type,
            tif: TimeInForce::Day,
        };
        let (risk, marks) = (test_risk(), BTreeMap::new());
        let event =
            paper.execute_order_at(&buy, quote.last, currency, costs, &risk, &marks, now_ns);
        (paper, event)
    }

    #[test]
    fn an_order_for_a_closed_market_waits_for_the_next_session() {
        let none = CostModel::none();
        let limit = OrderType::Limit {
            price: Price::try_new(dec!(101)).unwrap(),
        };
        for order_type in [OrderType::Market, limit] {
            // Friday's close, on Saturday.
            let friday = utc("2026-12-18T21:00:01Z");
            let old = quote_at("AAPL", dec!(100), friday, SessionState::Regular);
            let saturday = utc("2026-12-19T15:00:00Z");
            let (mut paper, event) = buy_at_quote(&old, order_type, &none, saturday);
            assert!(
                matches!(event, Ok(ExecutionEvent::Accepted { .. })),
                "{event:?}"
            );

            let mut show = |tick: Tick, at: &str| {
                let event = MarketEvent::Tick(tick);
                let marks = BTreeMap::new();
                paper
                    .on_market(&event, &test_risk(), &marks, utc(at))
                    .unwrap()
            };
            // The same old price again, then the first one of Monday.
            assert_eq!(show(old, "2026-12-21T14:30:00Z"), []);
            let monday = utc("2026-12-21T14:30:02Z");
            let open = quote_at("AAPL", dec!(99), monday, SessionState::Regular);
            let filled = show(open, "2026-12-21T14:30:03Z");
            let [ExecutionEvent::Filled(fill)] = &filled[..] else {
                panic!("{filled:?}");
            };
            assert_eq!(fill.fill_price.as_decimal(), dec!(99));
        }
    }

    #[test]
    fn only_a_price_of_the_running_session_fills_an_order_at_once() {
        use SessionState::{PostMarket, Regular};
        for (symbol, quoted, session, sent, fills) in [
            // In the session, also when the feed is 15 minutes late.
            (
                "AAPL",
                "2026-12-21T15:00:00Z",
                Regular,
                "2026-12-21T15:16:00Z",
                true,
            ),
            (
                "VOD.L",
                "2026-12-21T15:00:00Z",
                Regular,
                "2026-12-21T15:20:00Z",
                true,
            ),
            // Just after the close in New York and in India.
            (
                "AAPL",
                "2026-12-21T21:00:01Z",
                Regular,
                "2026-12-21T21:02:00Z",
                false,
            ),
            (
                "NSE:INFY",
                "2026-12-21T09:59:59Z",
                Regular,
                "2026-12-21T10:01:30Z",
                false,
            ),
            // Outside regular trading, on a holiday and after a half day.
            (
                "AAPL",
                "2026-12-21T22:00:00Z",
                PostMarket,
                "2026-12-21T22:00:01Z",
                false,
            ),
            (
                "AAPL",
                "2026-12-24T18:00:01Z",
                Regular,
                "2026-12-25T15:00:00Z",
                false,
            ),
            (
                "AAPL",
                "2026-12-24T18:00:01Z",
                Regular,
                "2026-12-24T19:00:00Z",
                false,
            ),
            // Coins trade all the time.
            (
                "BTC-USD",
                "2026-12-19T03:00:00Z",
                Regular,
                "2026-12-19T05:00:00Z",
                true,
            ),
        ] {
            let quote = quote_at(symbol, dec!(100), utc(quoted), session);
            let none = CostModel::none();
            let (_, event) = buy_at_quote(&quote, OrderType::Market, &none, utc(sent));
            let filled = matches!(event, Ok(ExecutionEvent::Filled(_)));
            assert_eq!(filled, fills, "{symbol} {quoted} {sent}: {event:?}");
        }
    }

    /// The official close comes some minutes after the session, and counts for that session.
    #[test]
    fn an_order_sent_just_after_the_close_does_not_fill_at_that_close() {
        let closed = utc("2026-12-21T21:00:01Z");
        let quote = quote_at("AAPL", dec!(100), closed, SessionState::Regular);
        let sent = utc("2026-12-21T21:02:00Z");
        let none = CostModel::none();
        let limit = OrderType::Limit {
            price: Price::try_new(dec!(101)).unwrap(),
        };
        for order_type in [OrderType::Market, limit] {
            let (mut paper, _) = buy_at_quote(&quote, order_type, &none, sent);
            let mut show = |ts: &str, session| {
                let tick = quote_at("AAPL", dec!(100), utc(ts), session);
                let marks = BTreeMap::new();
                let filled = paper
                    .on_market(&MarketEvent::Tick(tick), &test_risk(), &marks, utc(ts))
                    .unwrap();
                filled.len()
            };
            assert_eq!(show("2026-12-21T21:04:00Z", SessionState::Regular), 0);
            // Nor before the next open, which is when a backtest fills it.
            assert_eq!(show("2026-12-22T10:00:00Z", SessionState::PreMarket), 0);
            assert_eq!(show("2026-12-22T14:30:01Z", SessionState::Regular), 1);
        }
    }

    #[test]
    fn an_intraday_order_for_a_closed_market_is_refused() {
        let friday = utc("2026-12-18T10:00:00Z");
        let quote = quote_at("NSE:INFY", dec!(100), friday, SessionState::Regular);
        let sent = utc("2026-12-19T06:00:00Z");
        let costs = CostModel::in_intraday();
        let (paper, event) = buy_at_quote(&quote, OrderType::Market, &costs, sent);
        let why = event.unwrap_err().to_string();
        assert!(why.contains("closed"), "{why}");
        assert!(paper.open_orders().unwrap().is_empty());
    }

    #[test]
    fn paper_backplane_persists_cash_positions_and_fills_across_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise_paper_test_{}_{}",
            std::process::id(),
            WallClock::new().now_ns()
        ));
        let db_path = dir.join("paper.db");
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(200)).unwrap();

        {
            let mut paper = PaperBackplane::open(&db_path).unwrap();
            paper
                .deposit(Money::new(dec!(25000.00), Currency::USD))
                .unwrap();
            let buy = OrderIntent::Submit {
                client_order_id: "p-buy-1".into(),
                instrument: inst.clone(),
                side: Side::Buy,
                qty: Qty::new(dec!(10)),
                order_type: OrderType::Market,
                tif: TimeInForce::Ioc,
            };
            let exec = paper
                .execute_order(&buy, px, Currency::USD, &CostModel::us_zero(), &test_risk())
                .unwrap();
            assert!(matches!(exec, ExecutionEvent::Filled(_)));

            // Test open order cancel persistence
            let open_lim = OrderIntent::Submit {
                client_order_id: "p-lim-1".into(),
                instrument: inst.clone(),
                side: Side::Sell,
                qty: Qty::new(dec!(5)),
                order_type: OrderType::Limit {
                    price: Price::try_new(dec!(220)).unwrap(),
                },
                tif: TimeInForce::Gtc,
            };
            paper.record_open_order(&open_lim, 123).unwrap();
            let cancelled = paper.cancel_order("p-lim-1").unwrap();
            assert!(matches!(cancelled, ExecutionEvent::Cancelled { .. }));
        }

        // Reopen from disk and verify exact state recovery.
        let reopened = PaperBackplane::open(&db_path).unwrap();
        let balances = reopened.cash_balances().unwrap();
        assert_eq!(balances.len(), 1);
        // 10 * 200 * 1.0005 slippage = 2001.00 => 25000 - 2001 = 22999.00
        assert_eq!(balances[0].amount, dec!(22999.00));
        let positions = reopened.positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].instrument, inst);
        assert_eq!(positions[0].net_qty(), dec!(10));
        let fills = reopened.recent_fills(10).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].client_order_id, "p-buy-1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn submit(id: &str, side: Side, order_type: OrderType) -> OrderIntent {
        OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: "NSE:RELIANCE".parse().unwrap(),
            side,
            qty: Qty::new(dec!(10)),
            order_type,
            tif: TimeInForce::Day,
        }
    }

    #[test]
    fn preview_fee_equals_fill_fee_for_delivery_and_intraday() {
        let inst: InstrumentId = "NSE:RELIANCE".parse().unwrap();
        let px = Price::try_new(dec!(1000)).unwrap();
        // 10 shares with 5 bps slippage: buy turnover 10005, sell turnover 9995.
        // Delivery buy : 10.005 brokerage + 10.005 STT + 0.2971485 exchange + 0.010005 SEBI
        //                + 1.85618763 GST + 1.50075 stamp = 23.67409113
        // Delivery sell: 9.995 + 9.995 + 0.2968515 + 0.009995 + 1.85433237 + 15.93 DP
        //                = 38.08117887
        // Intraday buy : 3.0015 + 0.2971485 + 0.010005 + 0.59555763 + 0.30015 stamp = 4.20436113
        // Intraday sell: 2.9985 + 2.49875 STT + 0.2968515 + 0.009995 + 0.59496237 = 6.39905887
        for (intraday, side, want) in [
            (false, Side::Buy, dec!(23.67)),
            (false, Side::Sell, dec!(38.08)),
            (true, Side::Buy, dec!(4.20)),
            (true, Side::Sell, dec!(6.40)),
        ] {
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            paper
                .deposit(Money::new(dec!(100000), Currency::INR))
                .unwrap();
            if side == Side::Sell {
                let seed = submit("seed", Side::Buy, OrderType::Market);
                paper
                    .execute_order(&seed, px, Currency::INR, &CostModel::none(), &test_risk())
                    .unwrap();
            }
            let model = CostModel::for_order(&inst, intraday).unwrap();
            let preview = model
                .estimate_order(side, px, Qty::new(dec!(10)), Currency::INR, true)
                .unwrap();
            let order = submit("o", side, OrderType::Market);
            let event = paper
                .execute_order(&order, px, Currency::INR, &model, &test_risk())
                .unwrap();
            let ExecutionEvent::Filled(fill) = event else {
                panic!("expected a fill, got {event:?}");
            };
            assert_eq!(preview.fees, want, "{side:?} intraday={intraday}");
            assert_eq!(fill.fee.amount, want, "{side:?} intraday={intraday}");
            assert_eq!(fill.fill_price.as_decimal(), preview.fill_price);
        }
    }

    #[test]
    fn intraday_order_that_would_rest_is_refused_and_not_stored() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        let px = Price::try_new(dec!(1000)).unwrap();
        let limit = |p| OrderType::Limit {
            price: Price::try_new(p).unwrap(),
        };
        let intraday = CostModel::in_intraday();
        let mut run = |id: &str, order_type, model: &CostModel| {
            paper.execute_order(
                &submit(id, Side::Buy, order_type),
                px,
                Currency::INR,
                model,
                &test_risk(),
            )
        };

        let err = run("wait", limit(dec!(990)), &intraday).unwrap_err();
        assert!(err.to_string().contains("would not fill"), "{err}");
        assert!(check_order_pricing(limit(dec!(990)), Side::Buy, px, &intraday).is_err());

        // The refused ID was not stored, so it can be used again without intraday.
        let rested = run("wait", limit(dec!(990)), &CostModel::in_delivery()).unwrap();
        assert!(matches!(rested, ExecutionEvent::Accepted { .. }));

        // A limit that fills now is fine: 3 + 0.297 + 0.01 + 0.59526 GST + 0.30 stamp = 4.20226.
        let ExecutionEvent::Filled(fill) = run("now", limit(dec!(1000)), &intraday).unwrap() else {
            panic!("expected a fill");
        };
        assert_eq!(fill.fee.amount, dec!(4.20));
    }

    #[test]
    fn paper_backplane_in_memory_enforces_risk_rejection() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(10000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let mut armed = test_risk();
        armed.kill_switch_armed = true;
        let buy = OrderIntent::Submit {
            client_order_id: "blocked-1".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let ev = paper
            .execute_order(
                &buy,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &armed,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));
        assert!(paper.recent_fills(10).unwrap().is_empty());
    }

    #[test]
    fn paper_backplane_rests_non_marketable_orders_and_validates_amend() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(10000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let ref_px = Price::try_new(dec!(100)).unwrap();

        // Buy limit @ 95 when ref is 100 must rest as Accepted (status 'open').
        let resting_buy = OrderIntent::Submit {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &resting_buy,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
        assert!(paper.recent_fills(10).unwrap().is_empty());
        assert_eq!(
            paper.ledger().cash_balance(Currency::USD).amount,
            dec!(10000)
        );
        let status: String = paper
            .conn
            .query_row(
                "SELECT status FROM orders WHERE client_order_id = 'lim-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "open");

        // Un-triggered buy stop @ 105 when ref is 100 must rest.
        let resting_stop = OrderIntent::Submit {
            client_order_id: "stp-rest-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(5)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &resting_stop,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));

        // StopLimit triggered (ref=100 >= trigger=98) but not marketable (ref=100 > limit=95) rests as Limit.
        let sl_order = OrderIntent::Submit {
            client_order_id: "sl-rest-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::StopLimit {
                trigger: Price::try_new(dec!(98)).unwrap(),
                limit: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &sl_order,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
        let stored_ot: String = paper
            .conn
            .query_row(
                "SELECT order_type FROM orders WHERE client_order_id = 'sl-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<OrderType>(&stored_ot).unwrap(),
            OrderType::Limit { price } if price == Price::try_new(dec!(95)).unwrap()
        ));

        // Marketable buy limit @ 105 when ref is 100 fills immediately at ref_px (100).
        let mktable_buy = OrderIntent::Submit {
            client_order_id: "lim-fill-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &mktable_buy,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        match ev {
            ExecutionEvent::Filled(f) => assert_eq!(f.fill_price, ref_px),
            other => panic!("expected immediate fill, got {other:?}"),
        }

        // Amend with kill switch armed is rejected and leaves resting order unchanged.
        let mut armed = test_risk();
        armed.kill_switch_armed = true;
        let amend_armed = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            new_qty: Some(Qty::new(dec!(20))),
            new_limit: None,
        };
        let ev = paper
            .execute_order(
                &amend_armed,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &armed,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));

        // Amend exceeding max_order_notional against effective order (qty=10 * new_limit=120 = 1200 > 1000) is rejected.
        let mut tight = test_risk();
        tight.max_order_notional = dec!(1000);
        let amend_px = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            new_qty: None,
            new_limit: Some(Price::try_new(dec!(120)).unwrap()),
        };
        let ev = paper
            .execute_order(&amend_px, ref_px, Currency::USD, &CostModel::none(), &tight)
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));
        let saved_qty: String = paper
            .conn
            .query_row(
                "SELECT qty FROM orders WHERE client_order_id = 'lim-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_qty, "10");

        // Invalid amend (qty <= 0) returns Err.
        let bad_amend = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            new_qty: Some(Qty::new(dec!(0))),
            new_limit: None,
        };
        assert!(
            paper
                .execute_order(
                    &bad_amend,
                    ref_px,
                    Currency::USD,
                    &CostModel::none(),
                    &test_risk()
                )
                .is_err()
        );

        // Valid amend succeeds and persists atomically.
        let ok_amend = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst,
            new_qty: Some(Qty::new(dec!(8))),
            new_limit: Some(Price::try_new(dec!(94)).unwrap()),
        };
        let ev = paper
            .execute_order(
                &ok_amend,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
        let saved_qty: String = paper
            .conn
            .query_row(
                "SELECT qty FROM orders WHERE client_order_id = 'lim-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_qty, "8");
    }

    #[test]
    fn paper_amend_stop_with_new_limit_preserves_trigger_as_stop_limit() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(10000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let ref_px = Price::try_new(dec!(100)).unwrap();

        let stop_order = OrderIntent::Submit {
            client_order_id: "stop-amend-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Day,
        };
        let ev = paper
            .execute_order(
                &stop_order,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));

        let amend = OrderIntent::Amend {
            client_order_id: "stop-amend-1".into(),
            instrument: inst,
            new_qty: None,
            new_limit: Some(Price::try_new(dec!(106)).unwrap()),
        };
        let ev = paper
            .execute_order(
                &amend,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));

        let ot_json: String = paper
            .conn
            .query_row(
                "SELECT order_type FROM orders WHERE client_order_id = 'stop-amend-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let saved_ot: OrderType = serde_json::from_str(&ot_json).unwrap();
        assert_eq!(
            saved_ot,
            OrderType::StopLimit {
                trigger: Price::try_new(dec!(105)).unwrap(),
                limit: Price::try_new(dec!(106)).unwrap(),
            }
        );
    }

    #[test]
    fn paper_backplane_serializes_concurrent_handles_and_restores_daily_pnl() {
        // Pin a fixed midday UTC timestamp so the test never flakes across midnight.
        const NS_PER_UTC_DAY: i64 = 86_400 * 1_000_000_000;
        const TEST_NOW_NS: i64 = 20_000 * NS_PER_UTC_DAY + 12 * 3_600 * 1_000_000_000;
        let dir = std::env::temp_dir().join(format!(
            "stockwise_paper_conc_{}_{}",
            std::process::id(),
            WallClock::new().now_ns()
        ));
        let db_path = dir.join("paper.db");
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();

        let mut h1 = PaperBackplane::open(&db_path).unwrap();
        h1.deposit(Money::new(dec!(10000), Currency::USD)).unwrap();
        // Open h2 BEFORE h1 executes so h2's in-memory ledger is stale.
        let mut h2 = PaperBackplane::open(&db_path).unwrap();

        let risk = RiskLimits {
            max_order_notional: dec!(10000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100),
            kill_switch_armed: false,
        };

        // h1 buys 10 AAPL @ 100 and sells 10 @ 85 => cash = 9850, daily realized P&L = -150 (breaches -100)
        let buy1 = OrderIntent::Submit {
            client_order_id: "c-buy-1".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let sell1 = OrderIntent::Submit {
            client_order_id: "c-sell-1".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        h1.execute_order_at(
            &buy1,
            Price::try_new(dec!(100)).unwrap(),
            Currency::USD,
            &CostModel::none(),
            &risk,
            &BTreeMap::new(),
            TEST_NOW_NS,
        )
        .unwrap();
        h1.execute_order_at(
            &sell1,
            Price::try_new(dec!(85)).unwrap(),
            Currency::USD,
            &CostModel::none(),
            &risk,
            &BTreeMap::new(),
            TEST_NOW_NS,
        )
        .unwrap();

        // Stale handle h2 MUST see h1's daily loss after BEGIN IMMEDIATE reload and reject!
        let buy2 = OrderIntent::Submit {
            client_order_id: "c-buy-2".into(),
            instrument: msft.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let ev = h2
            .execute_order_at(
                &buy2,
                Price::try_new(dec!(200)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &risk,
                &BTreeMap::new(),
                TEST_NOW_NS,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));

        // With a wider daily-loss limit, h2 reloads h1's cash (9850) instead of overwriting with stale 10000.
        let wide_risk = RiskLimits {
            max_daily_loss: dec!(5000),
            ..risk
        };
        let buy3 = OrderIntent::Submit {
            client_order_id: "c-buy-3".into(),
            instrument: msft.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let ev = h2
            .execute_order_at(
                &buy3,
                Price::try_new(dec!(200)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &wide_risk,
                &BTreeMap::new(),
                TEST_NOW_NS,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Filled(_)));
        assert_eq!(h2.ledger().cash_balance(Currency::USD).amount, dec!(9450));

        // Verify reload_ledger_at restores the pinned day's daily realized P&L (-150).
        let mut reopened = PaperBackplane::open(&db_path).unwrap();
        reopened.reload_ledger_at(TEST_NOW_NS).unwrap();
        assert_eq!(reopened.ledger().daily_pnl(Currency::USD), dec!(-150));

        // Multi-symbol order without a live mark for open MSFT must fail and name it.
        let buy_aapl_again = OrderIntent::Submit {
            client_order_id: "c-buy-4".into(),
            instrument: aapl,
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let err = h2
            .execute_order_at(
                &buy_aapl_again,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &wide_risk,
                &BTreeMap::new(),
                TEST_NOW_NS,
            )
            .unwrap_err();
        assert!(
            matches!(err, EngineError::UnpricedHolding { ref instrument, .. } if *instrument == msft)
        );

        // Providing live mark for open MSFT via marks succeeds.
        let mut marks = BTreeMap::new();
        marks.insert(msft, Price::try_new(dec!(200)).unwrap());
        let ev = h2
            .execute_order_at(
                &buy_aapl_again,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &wide_risk,
                &marks,
                TEST_NOW_NS,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Filled(_)));

        // Move old fills back by 2 UTC days and verify reload resets daily_pnl to 0.
        let two_days_ago = TEST_NOW_NS - 2 * NS_PER_UTC_DAY;
        h2.conn
            .execute(
                "UPDATE fills SET ts_ns = ?1, booked_ns = ?1",
                params![two_days_ago],
            )
            .unwrap();
        h2.reload_ledger_at(TEST_NOW_NS).unwrap();
        assert_eq!(h2.ledger().daily_pnl(Currency::USD), dec!(0));

        // Verify fills_for_order & recent_fills_filtered filter BEFORE limiting.
        let filtered = h2.fills_for_order("c-buy-1").unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].client_order_id, "c-buy-1");
        let filtered_lim = h2.recent_fills_filtered(Some("c-buy-1"), 1).unwrap();
        assert_eq!(filtered_lim.len(), 1);
        assert_eq!(filtered_lim[0].client_order_id, "c-buy-1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paper_backplane_authorizes_triggered_stop_at_execution_price() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(50000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let risk = RiskLimits {
            max_order_notional: dec!(1500),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(10000),
            kill_switch_armed: false,
        };

        // Stop triggered at 100, fills at gap-up reference price 200 -> 10 * 200 = 2000 > 1500 -> rejected!
        let stop_buy = OrderIntent::Submit {
            client_order_id: "stp-gap-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &stop_buy,
                Price::try_new(dec!(200)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &risk,
            )
            .unwrap();
        match ev {
            ExecutionEvent::Rejected { reason, .. } => {
                assert!(reason.contains("2000"), "unexpected reason: {reason}");
            }
            other => panic!("expected Rejection on gap-up stop fill, got {other:?}"),
        }
        assert!(paper.recent_fills(10).unwrap().is_empty());

        // Untriggered stop (ref = 90 < trigger = 100) still rests because 10 * 100 <= 1500.
        let stop_rest = OrderIntent::Submit {
            client_order_id: "stp-rest-ok".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &stop_rest,
                Price::try_new(dec!(90)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &risk,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
    }

    #[test]
    fn only_the_watched_account_tells_of_its_orders() {
        crate::heard::start();
        let dir = std::env::temp_dir().join(format!("stockwise-notices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("paper.db");
        let risk = RiskLimits {
            max_order_notional: dec!(20000),
            max_daily_loss: dec!(400),
            ..test_risk()
        };
        let send = |paper: &mut PaperBackplane, id: &str, price, order_type| {
            let order = submit(id, Side::Buy, order_type);
            let price = Price::try_new(price).unwrap();
            paper
                .execute_order(&order, price, Currency::INR, &CostModel::none(), &risk)
                .unwrap()
        };
        let kinds = || {
            let told = crate::heard::take();
            told.into_iter().map(|n| n.kind).collect::<Vec<_>>()
        };
        {
            let mut unwatched = PaperBackplane::open(&path).unwrap();
            unwatched
                .deposit(Money::new(dec!(100000), Currency::INR))
                .unwrap();
            send(&mut unwatched, "quiet", dec!(100), OrderType::Market);
        }
        assert_eq!(kinds(), []);

        stockwise_bus::notice::watch_account(&path);
        let mut paper = PaperBackplane::open(&path).unwrap();
        send(&mut paper, "a", dec!(100), OrderType::Market);
        let told = crate::heard::take();
        assert_eq!(told[0].kind, Kind::OrderFilled);
        assert_eq!(told[0].field("account"), Some("paper"));
        assert!(told[0].message.starts_with("paper order filled: bought 10"));
        let resting = OrderType::Limit {
            price: Price::try_new(dec!(90)).unwrap(),
        };
        send(&mut paper, "b", dec!(100), resting);
        assert_eq!(kinds(), []);
        paper.cancel_order("b").unwrap();
        assert_eq!(kinds(), [Kind::OrderCancelled]);
        send(&mut paper, "c", dec!(3000), OrderType::Market);
        assert_eq!(kinds(), [Kind::OrderBlocked]);
        // The holdings bought at 100 are now worth half.
        send(&mut paper, "d", dec!(50), OrderType::Market);
        assert_eq!(kinds(), [Kind::OrderBlocked, Kind::DailyLoss]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_chosen_cash_counts_only_for_a_currency_that_is_new() {
        let (usd, inr) = (Currency::USD, Currency::INR);
        let mut chosen = StartingCash::default();
        chosen.choose(Money::new(dec!(500000), inr)).unwrap();
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        assert!(paper.begin_currency(usd).unwrap());
        paper.set_starting_cash(chosen.clone());
        assert_eq!(paper.began_with(inr).unwrap(), None);
        assert_eq!(paper.starting_cash_note(inr).unwrap(), None);
        assert!(paper.begin_currency(inr).unwrap());
        let cash = |paper: &PaperBackplane, c| paper.ledger().cash_balance(c).amount;
        assert_eq!(
            (cash(&paper, usd), cash(&paper, inr)),
            (dec!(100000), dec!(500000))
        );

        // Trades change the cash, not what the account began with.
        for (n, side) in [Side::Buy, Side::Buy, Side::Sell].into_iter().enumerate() {
            let intent = OrderIntent::Submit {
                client_order_id: format!("o{n}"),
                instrument: "RELIANCE.NS".parse().unwrap(),
                side,
                qty: Qty::new(dec!(7)),
                order_type: OrderType::Market,
                tif: TimeInForce::Day,
            };
            let price = Price::try_new(dec!(1301.35)).unwrap();
            let costs = CostModel::for_instrument(&"RELIANCE.NS".parse().unwrap());
            paper
                .execute_order(&intent, price, inr, &costs, &test_risk())
                .unwrap();
        }
        assert_eq!(paper.positions().unwrap().len(), 1);
        let now = cash(&paper, inr);
        assert_ne!(now, dec!(500000));
        assert_eq!(
            paper.began_with(inr).unwrap(),
            Some(Money::new(dec!(500000), inr))
        );
        assert_eq!(paper.starting_cash_note(inr).unwrap(), None);

        // Another amount changes nothing, and the account says so.
        let mut other = StartingCash::default();
        other.choose(Money::new(dec!(900000), inr)).unwrap();
        paper.set_starting_cash(other);
        assert!(!paper.begin_currency(inr).unwrap());
        assert_eq!(cash(&paper, inr), now);
        let note = paper.starting_cash_note(inr).unwrap().unwrap();
        assert!(
            note.contains("500,000.00") && note.contains("900,000.00"),
            "{note}"
        );
        assert_eq!(paper.starting_cash_note(usd).unwrap(), None);
    }
}
