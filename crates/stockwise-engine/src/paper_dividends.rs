//! Ex-date cash dividends credited in a paper account.
//!
//! Each `(instrument, ex_ns)` dividend is recorded once in `paper_dividends` and its cash amount is
//! added to the `cash` table inside the same immediate transaction. The rule matches backtests:
//! units held over the close before the ex-date receive `qty * amount` as cash (negative for a
//! short position). A buy on the ex-date itself receives nothing; a sell on the ex-date keeps it.
//!
//! The table is created on demand without bumping `PRAGMA user_version`, so older programs can
//! still open the account and see the updated cash balance.

use crate::error::EngineError;
use crate::paper::{
    PaperBackplane, decode_currency, decode_decimal, encode_currency, load_raw_fills,
};
use crate::paper_splits;
use crate::today::{NS_PER_UTC_DAY, utc_day_index};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use stockwise_types::{Currency, Dividend, InstrumentId};

const TABLE_SQL: &str = "
CREATE TABLE IF NOT EXISTS paper_dividends (
    instrument TEXT NOT NULL,
    ex_ns      INTEGER NOT NULL,
    qty        TEXT NOT NULL,
    amount     TEXT NOT NULL,
    cash       TEXT NOT NULL,
    currency   TEXT NOT NULL,
    booked_ns  INTEGER NOT NULL,
    PRIMARY KEY (instrument, ex_ns)
);
";

/// One cash dividend recorded in a paper account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperDividendRecord {
    /// Canonical instrument that paid the dividend.
    pub instrument: InstrumentId,
    /// Ex-date start timestamp in UTC nanoseconds.
    pub ex_ns: i64,
    /// Units held over the close before the ex-date (negative for a short position).
    pub qty: Decimal,
    /// Cash per unit.
    pub amount: Decimal,
    /// Total cash credited (`qty * amount`), negative for a short position.
    pub cash: Decimal,
    /// Currency of the cash credit.
    pub currency: Currency,
    /// When the dividend was booked in the paper account, in UTC nanoseconds.
    pub booked_ns: i64,
}

fn ensure_table(conn: &Connection) -> Result<(), EngineError> {
    conn.execute_batch(TABLE_SQL)?;
    Ok(())
}

fn has_table(conn: &Connection) -> Result<bool, EngineError> {
    let sql = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'paper_dividends'";
    Ok(conn.query_row(sql, [], |_| Ok(())).optional()?.is_some())
}

fn raw_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, i64, String, String, String, String, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn decode_row(
    (raw_id, ex_ns, raw_qty, raw_amount, raw_cash, raw_currency, booked_ns): (
        String,
        i64,
        String,
        String,
        String,
        String,
        i64,
    ),
) -> Result<PaperDividendRecord, EngineError> {
    Ok(PaperDividendRecord {
        instrument: raw_id.parse()?,
        ex_ns,
        qty: decode_decimal(&raw_qty, "dividend qty")?,
        amount: decode_decimal(&raw_amount, "dividend amount")?,
        cash: decode_decimal(&raw_cash, "dividend cash")?,
        currency: decode_currency(&raw_currency)?,
        booked_ns,
    })
}

/// Net quantity of `instrument` held over the close before `ex_ns` (same rule as `backtest`).
///
/// Fills booked strictly before the UTC day of `ex_ns` count. A buy on the ex-date gets nothing;
/// a sell on the ex-date keeps the dividend. Only splits with `split.ex_ns <= ex_ns` are applied,
/// so a split occurring after the dividend's ex-date never restates the eligible share count.
fn qty_before_ex_date(
    conn: &Connection,
    instrument: &InstrumentId,
    ex_ns: i64,
) -> Result<Decimal, EngineError> {
    let canonical = instrument.canonical();
    let ex_day = utc_day_index(ex_ns);
    let mut fills = load_raw_fills(conn)?;
    paper_splits::in_shares_as_of(conn, &mut fills, Some(ex_ns))?;
    let mut qty = Decimal::ZERO;
    for (_, fill, fill_day) in fills {
        if fill.instrument.canonical() != canonical {
            continue;
        }
        if fill_day < ex_day {
            let signed = fill.side.sign() * fill.fill_qty.as_decimal();
            qty = qty
                .checked_add(signed)
                .ok_or(EngineError::Overflow("dividend position qty"))?;
        }
    }
    Ok(qty)
}

fn already_credited_on_day(
    tx: &Connection,
    instrument: &str,
    ex_day: i64,
) -> Result<bool, EngineError> {
    if let Some((day_start, day_end)) = ex_day
        .checked_mul(NS_PER_UTC_DAY)
        .and_then(|start| start.checked_add(NS_PER_UTC_DAY).map(|end| (start, end)))
    {
        let found: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM paper_dividends
                 WHERE instrument = ?1 AND ex_ns >= ?2 AND ex_ns < ?3
                 LIMIT 1",
                params![instrument, day_start, day_end],
                |r| r.get(0),
            )
            .optional()?;
        return Ok(found.is_some());
    }
    let mut stmt = tx.prepare("SELECT ex_ns FROM paper_dividends WHERE instrument = ?1")?;
    let mut rows = stmt.query([instrument])?;
    while let Some(row) = rows.next()? {
        let existing_ex_ns: i64 = row.get(0)?;
        if utc_day_index(existing_ex_ns) == ex_day {
            return Ok(true);
        }
    }
    Ok(false)
}

fn add_cash(conn: &Connection, currency: Currency, delta: Decimal) -> Result<(), EngineError> {
    let key = encode_currency(currency);
    let existing: Option<String> = conn
        .query_row("SELECT amount FROM cash WHERE currency = ?1", [&key], |r| {
            r.get(0)
        })
        .optional()?;
    let current = match existing {
        Some(raw) => decode_decimal(&raw, "cash")?,
        None => Decimal::ZERO,
    };
    let next = current
        .checked_add(delta)
        .ok_or(EngineError::Overflow("cash after dividend"))?;
    conn.execute(
        "INSERT INTO cash (currency, amount) VALUES (?1, ?2)
         ON CONFLICT(currency) DO UPDATE SET amount = excluded.amount",
        params![key, next.to_string()],
    )?;
    Ok(())
}

impl PaperBackplane {
    /// Credit a single ex-date cash dividend if it has not been booked yet and units were held over
    /// the prior close before `dividend.ex_ns`.
    ///
    /// Returns `Ok(Some(record))` when newly credited, or `Ok(None)` when already recorded, when
    /// `booked_ns` has not yet reached the ex-date day, or when the position held before the
    /// ex-date was zero.
    pub fn credit_dividend(
        &mut self,
        dividend: &Dividend,
        currency: Currency,
        booked_ns: i64,
    ) -> Result<Option<PaperDividendRecord>, EngineError> {
        if utc_day_index(booked_ns) < utc_day_index(dividend.ex_ns) {
            return Ok(None);
        }
        if dividend.amount.is_zero() {
            return Ok(None);
        }
        let instrument = dividend.instrument.canonical();
        let conn = self.conn_mut();
        ensure_table(conn)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ex_day = utc_day_index(dividend.ex_ns);
        let instrument_str = instrument.to_string();
        if already_credited_on_day(&tx, &instrument_str, ex_day)? {
            return Ok(None);
        }
        let qty = qty_before_ex_date(&tx, &instrument, dividend.ex_ns)?;
        if qty.is_zero() {
            return Ok(None);
        }
        let cash = qty
            .checked_mul(dividend.amount)
            .ok_or(EngineError::Overflow("dividend cash"))?;
        let record = PaperDividendRecord {
            instrument: instrument.clone(),
            ex_ns: dividend.ex_ns,
            qty,
            amount: dividend.amount,
            cash,
            currency,
            booked_ns,
        };
        tx.execute(
            "INSERT INTO paper_dividends (instrument, ex_ns, qty, amount, cash, currency, booked_ns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                record.instrument.to_string(),
                record.ex_ns,
                record.qty.to_string(),
                record.amount.to_string(),
                record.cash.to_string(),
                encode_currency(record.currency),
                record.booked_ns,
            ],
        )?;
        add_cash(&tx, currency, cash)?;
        tx.commit()?;
        self.reload_ledger_at(booked_ns)?;
        Ok(Some(record))
    }

    /// Credit all due ex-date dividends from `dividends` using `currencies` to map each instrument
    /// to its cash currency. Returns the records newly credited.
    pub fn credit_dividends(
        &mut self,
        dividends: &[Dividend],
        currencies: &BTreeMap<InstrumentId, Currency>,
        booked_ns: i64,
    ) -> Result<Vec<PaperDividendRecord>, EngineError> {
        let mut credited = Vec::new();
        let mut sorted = dividends.to_vec();
        sorted.sort_by_key(|d| d.ex_ns);
        for dividend in &sorted {
            let key = dividend.instrument.canonical();
            let currency = currencies
                .get(&dividend.instrument)
                .or_else(|| currencies.get(&key))
                .copied()
                .or_else(|| key.quote_currency().ok());
            let Some(currency) = currency else {
                continue;
            };
            if let Some(record) = self.credit_dividend(dividend, currency, booked_ns)? {
                credited.push(record);
            }
        }
        Ok(credited)
    }

    /// All dividends recorded in this paper account, oldest ex-date first.
    pub fn recorded_dividends(&self) -> Result<Vec<PaperDividendRecord>, EngineError> {
        let conn = self.conn();
        if !has_table(conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare_cached(
            "SELECT instrument, ex_ns, qty, amount, cash, currency, booked_ns
             FROM paper_dividends ORDER BY ex_ns ASC, instrument ASC",
        )?;
        let rows = stmt.query_map([], raw_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_row(row?)?);
        }
        Ok(out)
    }

    /// Dividends recorded in this paper account for `instrument`, oldest ex-date first.
    pub fn recorded_dividends_for(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Vec<PaperDividendRecord>, EngineError> {
        let conn = self.conn();
        if !has_table(conn)? {
            return Ok(Vec::new());
        }
        let canonical = instrument.canonical().to_string();
        let mut stmt = conn.prepare_cached(
            "SELECT instrument, ex_ns, qty, amount, cash, currency, booked_ns
             FROM paper_dividends WHERE instrument = ?1 ORDER BY ex_ns ASC",
        )?;
        let rows = stmt.query_map([canonical], raw_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_row(row?)?);
        }
        Ok(out)
    }
}
