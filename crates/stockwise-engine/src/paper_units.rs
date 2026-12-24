//! What the price feed quoted each share of the paper account in when it was first traded.
//!
//! Prices reach the account in the main currency of the listing, so a feed that names another unit
//! than before would book money that is wrong by an exchange rate, or by a factor of 100. Until the
//! user has settled that, nothing in the share is booked at the feed's prices.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::paper::PaperBackplane;
use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::Decimal;
use stockwise_types::{InstrumentId, OrderIntent, OrderType, Position, Price, QuoteUnit};

/// `listings` has what the feed quoted a share in. From version 6 on such prices are booked in the
/// main currency. An older program must not open the file: it would close a holding of 1.267 pounds
/// at 126.7.
pub(crate) const MIGRATE_TO_V6_SQL: &str = "
CREATE TABLE IF NOT EXISTS listings (
    instrument TEXT PRIMARY KEY,
    unit       TEXT NOT NULL
);
PRAGMA user_version = 6;
";

fn saved(conn: &Connection, instrument: &InstrumentId) -> Result<Option<QuoteUnit>, EngineError> {
    let code: Option<String> = conn
        .query_row(
            "SELECT unit FROM listings WHERE instrument = ?1",
            params![instrument.canonical().to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(code.map(|code| QuoteUnit::from_feed(&code)).transpose()?)
}

fn waits(conn: &Connection, instrument: &InstrumentId) -> Result<bool, EngineError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM orders
         WHERE instrument = ?1 AND status IN ('open', 'accepted'))",
        params![instrument.canonical().to_string()],
        |row| row.get(0),
    )?)
}

/// Why prices of `said`, which names what the feed quotes it in, must not be booked. `None` when
/// they may, and when `said` names nothing: such a price is not the feed's.
pub(crate) fn conflict(
    conn: &Connection,
    ledger: &PortfolioLedger,
    said: &InstrumentId,
) -> Result<Option<EngineError>, EngineError> {
    let Some(now) = said.unit() else {
        return Ok(None);
    };
    let saved = saved(conn, said)?;
    let held = ledger.position(said).filter(|p| !p.net_qty().is_zero());
    let was = match saved {
        Some(saved) if saved == now => return Ok(None),
        Some(saved) => saved.to_string(),
        // A first trade. What is there already was booked before units were known: at prices in
        // pence, as if they were whole pounds, dollars or rupees.
        None if now.small_name().is_some() && (held.is_some() || waits(conn, said)?) => {
            "prices 100 times as high".into()
        }
        None => return Ok(None),
    };
    let name = said.to_string();
    let typed = name.strip_prefix("AUTO:").unwrap_or(&name);
    let how = match held {
        Some(position) => format!(
            "{} closes it at a price of your own, in the unit it was booked in",
            close_command(position, typed)
        ),
        None if waits(conn, said)? => {
            "Cancel its waiting orders first (`stockwise order status` lists them)".into()
        }
        None => format!(
            "If the change is right, `stockwise order currency {typed} {}` accepts it",
            now.code()
        ),
    };
    Ok(Some(EngineError::CurrencyChanged(format!(
        "{name} was booked in {was}, and the price feed now quotes it in {now}. So orders in it are refused, \
         and nothing booked was changed. {how}"
    ))))
}

fn close_command(position: &Position, typed: &str) -> String {
    let qty = position.net_qty();
    let side = if qty.is_sign_negative() {
        "buy"
    } else {
        "sell"
    };
    format!(
        "`stockwise order {side} {typed} {} --limit PRICE`",
        qty.abs().normalize()
    )
}

/// Keep what the feed quotes `instrument` in, unless something is saved already.
pub(crate) fn save(conn: &Connection, instrument: &InstrumentId) -> Result<(), EngineError> {
    if let Some(unit) = instrument.unit() {
        conn.execute(
            "INSERT OR IGNORE INTO listings (instrument, unit) VALUES (?1, ?2)",
            params![instrument.canonical().to_string(), unit.code()],
        )?;
    }
    Ok(())
}

/// Refuse a price that was typed in pence for a share whose prices are in pounds here.
///
/// Only for new orders. Nothing lets a user amend one yet: check the prices of an `Amend` here too,
/// before a command does.
pub(crate) fn check_typed_prices(intent: &OrderIntent, market: Price) -> Result<(), EngineError> {
    let OrderIntent::Submit {
        instrument,
        order_type,
        ..
    } = intent
    else {
        return Ok(());
    };
    let typed = match *order_type {
        OrderType::Market => [None, None],
        OrderType::Limit { price } => [Some(price), None],
        OrderType::Stop { trigger } => [Some(trigger), None],
        OrderType::StopLimit { trigger, limit } => [Some(trigger), Some(limit)],
    };
    for price in typed.into_iter().flatten().map(|p| p.as_decimal()) {
        if let Some(unit) = instrument.unit()
            && unit.looks_small(price, market)
        {
            return Err(EngineError::InvalidParameter {
                name: "price",
                detail: format!(
                    "{price} is far above the market price of {instrument}, {market} {}. Prices are in {} here, \
                     not in {} as the exchange quotes them; {price} {} would be {}",
                    unit.currency(),
                    unit.currency(),
                    unit.small_name().unwrap_or(unit.code()),
                    unit.code(),
                    unit.to_main(price).unwrap_or(Decimal::ZERO).normalize(),
                ),
            });
        }
    }
    Ok(())
}

impl PaperBackplane {
    /// What the feed quoted `instrument` in when this account first traded it.
    pub fn saved_unit(&self, instrument: &InstrumentId) -> Result<Option<QuoteUnit>, EngineError> {
        saved(self.connection(), instrument)
    }

    /// Why the prices the feed gives for `instrument` now cannot be booked, for the user. Orders at
    /// them are refused and waiting orders do not see them. `instrument` is the one of a tick or
    /// bar, which names its unit.
    pub fn currency_conflict(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Option<String>, EngineError> {
        let found = conflict(self.connection(), self.ledger(), instrument)?;
        Ok(found.map(|e| e.to_string()))
    }

    /// Book `instrument` in what the feed quotes it in now, after the user has said so. Refused
    /// while something is held or ordered at the old prices.
    pub fn accept_unit(&mut self, instrument: &InstrumentId) -> Result<(), EngineError> {
        let Some(unit) = instrument.unit() else {
            return Ok(());
        };
        let held = self.ledger().position(instrument);
        if held.is_some_and(|p| !p.net_qty().is_zero()) || waits(self.connection(), instrument)? {
            return match conflict(self.connection(), self.ledger(), instrument)? {
                Some(why) => Err(why),
                None => Ok(()),
            };
        }
        self.connection().execute(
            "INSERT INTO listings (instrument, unit) VALUES (?1, ?2)
             ON CONFLICT(instrument) DO UPDATE SET unit = excluded.unit",
            params![instrument.canonical().to_string(), unit.code()],
        )?;
        Ok(())
    }
}
