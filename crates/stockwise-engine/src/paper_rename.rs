//! A share of the paper account that has a new symbol.
//!
//! Prices come under the new symbol only, so without this a holding could be neither valued nor sold.
//! Every row of the old symbol gets the new one. Cash, quantities, prices and order ids stay, so the account
//! adds up to the same, and no table or column is new.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::paper::{PaperBackplane, load_fills};
use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{InstrumentId, Price};

/// Two splits of one share this close are one, as when it is booked.
const SAME_SPLIT_NS: i64 = 10 * 86_400 * 1_000_000_000;

fn has_table(conn: &Connection, name: &str) -> Result<bool, EngineError> {
    let sql = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1";
    Ok(conn
        .query_row(sql, [name], |_| Ok(()))
        .optional()?
        .is_some())
}

fn refuse(detail: String) -> EngineError {
    EngineError::InvalidParameter {
        name: "new symbol",
        detail,
    }
}

fn waits(conn: &Connection, id: &InstrumentId) -> Result<bool, EngineError> {
    let sql = "SELECT EXISTS (SELECT 1 FROM orders WHERE instrument = ?1 AND status IN ('open', 'accepted'))";
    Ok(conn.query_row(sql, [id.canonical().to_string()], |r| r.get(0))?)
}

/// Why `old` cannot get the name `new`: they are not one share, or the account would not add up to the same.
fn check(
    conn: &Connection,
    ledger: &PortfolioLedger,
    old: &InstrumentId,
    new: &InstrumentId,
) -> Result<(), EngineError> {
    if old == new {
        return Err(refuse(format!("{old} and {new} are one symbol")));
    }
    if old.is_crypto_pair() || new.is_crypto_pair() {
        return Err(refuse("only shares can be renamed".into()));
    }
    let fills = load_fills(conn)?;
    let of = |id: &InstrumentId| {
        let id = id.clone();
        fills
            .iter()
            .map(|(_, f, _)| f)
            .filter(move |f| f.instrument == id)
    };
    let held = |id: &InstrumentId| ledger.position(id).is_some_and(|p| !p.net_qty().is_zero());
    // With a wrong symbol two companies would become one position, which nothing can separate again.
    if held(new) || waits(conn, new)? {
        return Err(refuse(format!(
            "{new} has a position or a waiting order of its own, and the two are never joined. Sell it or cancel the \
             order first. Nothing was changed"
        )));
    }
    // The oldest shares are sold first, so a sale of the new symbol would count as one of the old shares.
    if of(new).next().is_some() && (held(old) || waits(conn, old)?) {
        return Err(refuse(format!(
            "{new} was traded in this account while {old} was held or ordered. Joined, those trades would change \
             what your {old} cost. `stockwise order sell` with `--limit` closes {old} at a price of your own. \
             Nothing was changed"
        )));
    }
    let last_old = of(old).map(|f| f.ts_ns).max();
    let first_new = of(new).map(|f| f.ts_ns).min();
    if last_old.zip(first_new).is_some_and(|(old, new)| new < old) {
        return Err(refuse(format!(
            "{new} was traded in this account before the last trade in {old}, so they are not one share. Nothing was changed"
        )));
    }
    let currency = |id: &InstrumentId| ledger.position(id).map(|p| p.currency);
    if let (Some(a), Some(b)) = (currency(old), currency(new))
        && a != b
    {
        return Err(refuse(format!(
            "{old} is booked in {} and {new} in {}. Nothing was changed",
            a.code(),
            b.code()
        )));
    }
    let unit = |id: &InstrumentId| -> Result<Option<String>, EngineError> {
        let sql = "SELECT unit FROM listings WHERE instrument = ?1";
        let name = id.canonical().to_string();
        Ok(conn.query_row(sql, [name], |r| r.get(0)).optional()?)
    };
    if let (Some(a), Some(b)) = (unit(old)?, unit(new)?)
        && a != b
    {
        return Err(refuse(format!(
            "{old} is quoted in {a} and {new} in {b}. Nothing was changed"
        )));
    }
    Ok(())
}

/// What some trades add up to, in the shares of today.
struct Sums {
    held: Decimal,
    /// The value of each trade, by its id.
    values: Vec<(i64, Decimal)>,
}

impl Sums {
    fn of(conn: &Connection, ids: &[&InstrumentId]) -> Result<Self, EngineError> {
        let mut sums = Self {
            held: Decimal::ZERO,
            values: Vec::new(),
        };
        for (id, fill, _) in load_fills(conn)? {
            if ids.contains(&&fill.instrument) {
                let signed = fill.side.sign() * fill.fill_qty.as_decimal();
                let value = signed.checked_mul(fill.fill_price.as_decimal());
                let held = sums.held.checked_add(signed);
                sums.held = held.ok_or(EngineError::Overflow("position quantity"))?;
                let value = value.ok_or(EngineError::Overflow("value of a trade"))?;
                sums.values.push((id, value));
            }
        }
        Ok(sums)
    }

    /// But for the rounding of a price that a split has divided.
    fn same(&self, other: &Self) -> bool {
        const ROUNDING: Decimal = dec!(0.000001);
        let near = |a: Decimal, b: Decimal| (a - b).abs() < ROUNDING;
        let pairs = || self.values.iter().zip(&other.values);
        self.held == other.held
            && self.values.len() == other.values.len()
            && pairs().all(|((a, x), (b, y))| a == b && near(*x, *y))
    }
}

/// Give every row of `old` the name `new`. Where both have one, the newer price and the split that was booked
/// for `new` stay.
fn move_rows(conn: &Connection, old: &str, new: &str) -> Result<(), EngineError> {
    // A split that was booked for `new` without any trade, such as for an order that was cancelled, corrects
    // nothing. It would only keep the same split from being booked for the shares that come now.
    let traded = "SELECT EXISTS (SELECT 1 FROM fills WHERE instrument = ?1)";
    if !conn.query_row(traded, [new], |r| r.get::<_, bool>(0))? {
        for table in ["splits", "split_notes"] {
            conn.execute(&format!("DELETE FROM {table} WHERE instrument = ?1"), [new])?;
        }
    }
    for table in ["fills", "orders"] {
        let sql = format!("UPDATE {table} SET instrument = ?2 WHERE instrument = ?1");
        conn.execute(&sql, [old, new])?;
    }
    // With closed trades of both, one split of both counts once, up to the last fill that it corrects.
    conn.execute(
        "UPDATE splits SET after_fill = max(after_fill, (
            SELECT max(other.after_fill) FROM splits AS other WHERE other.instrument = ?1
            AND abs(other.ex_ns - splits.ex_ns) < ?3))
         WHERE instrument = ?2 AND EXISTS (
            SELECT 1 FROM splits AS other WHERE other.instrument = ?1
            AND abs(other.ex_ns - splits.ex_ns) < ?3)",
        params![old, new, SAME_SPLIT_NS],
    )?;
    conn.execute(
        "DELETE FROM splits WHERE instrument = ?1 AND EXISTS (
            SELECT 1 FROM splits AS other WHERE other.instrument = ?2
            AND abs(other.ex_ns - splits.ex_ns) < ?3)",
        params![old, new, SAME_SPLIT_NS],
    )?;
    // Of one day, the row that knows what the shares were worth when it began. Without it the loss of today
    // would change, which the daily limit goes by. Whoever held nothing then has a row without a price.
    for (one, other) in [("?1", "?2"), ("?2", "?1")] {
        let sql = format!(
            "DELETE FROM day_start WHERE instrument = {other} AND EXISTS (
                SELECT 1 FROM day_start AS o WHERE o.instrument = {one} AND o.day = day_start.day
                AND (o.price IS NOT NULL, o.known) >= (day_start.price IS NOT NULL, day_start.known))"
        );
        conn.execute(&sql, [old, new])?;
    }
    let mut newest = vec!["last_prices"];
    if has_table(conn, "split_look_prices")? {
        newest.push("split_look_prices");
    }
    for table in newest {
        conn.execute(
            &format!(
                "DELETE FROM {table} WHERE instrument IN (?1, ?2) AND ts_ns <
                 (SELECT max(ts_ns) FROM {table} WHERE instrument IN (?1, ?2))"
            ),
            [old, new],
        )?;
    }
    for table in [
        "splits",
        "split_notes",
        "listings",
        "day_start",
        "last_prices",
    ]
    .into_iter()
    .chain(has_table(conn, "split_look_prices")?.then_some("split_look_prices"))
    {
        let sql = format!("UPDATE OR IGNORE {table} SET instrument = ?2 WHERE instrument = ?1");
        conn.execute(&sql, [old, new])?;
        conn.execute(&format!("DELETE FROM {table} WHERE instrument = ?1"), [old])?;
    }
    // A split on the day of the new symbol is only named under that one, so it is looked up at once.
    let sql = "DELETE FROM split_checks WHERE instrument IN (?1, ?2)";
    conn.execute(sql, [old, new])?;
    Ok(())
}

/// The shares that another program renamed while this one had the account open.
///
/// A desk or a `run` hands over the prices of all holdings with each order and each quote, by the symbols that it
/// knows. After a rename it has the price of the share, but under the old symbol, and nobody tells it. Without
/// this the holding would count as one without a price, and an order of another share would be cancelled.
#[derive(Debug, Default)]
pub(crate) struct Renamed(BTreeMap<InstrumentId, InstrumentId>);

impl Renamed {
    /// Compare the account as it was `before` with that of `now`. A trade never changes its share, so one with
    /// another symbol was renamed.
    pub(crate) fn see(&mut self, before: &PortfolioLedger, now: &PortfolioLedger) {
        for (was, is) in before.fills.iter().zip(&now.fills) {
            let same = was.client_order_id == is.client_order_id && was.ts_ns == is.ts_ns;
            if !same || was.instrument == is.instrument {
                continue;
            }
            for later in self.0.values_mut().filter(|id| **id == was.instrument) {
                *later = is.instrument.clone();
            }
            self.0.insert(was.instrument.clone(), is.instrument.clone());
        }
    }

    /// Let the price that the caller has under an old symbol count for the holding under the new one, with all that
    /// is known of that price. Only until the caller has one of the new symbol, and not when the old one is
    /// held again: then it is another share.
    pub(crate) fn price(
        &self,
        ledger: &PortfolioLedger,
        prices: &mut BTreeMap<InstrumentId, Price>,
        times: &mut BTreeMap<InstrumentId, i64>,
        not_current: &mut BTreeSet<InstrumentId>,
    ) {
        for (old, new) in &self.0 {
            if ledger.position(old).is_some() || prices.contains_key(new) {
                continue;
            }
            let Some(price) = prices.remove(old) else {
                continue;
            };
            prices.insert(new.clone(), price);
            if let (Some(ts_ns), false) = (times.get(old).copied(), times.contains_key(new)) {
                times.insert(new.clone(), ts_ns);
            }
            if not_current.contains(old) {
                not_current.insert(new.clone());
            }
        }
    }
}

impl PaperBackplane {
    /// Why [`Self::rename`] would refuse, without changing anything.
    pub fn check_rename(&self, old: &InstrumentId, new: &InstrumentId) -> Result<(), EngineError> {
        check(self.connection(), self.ledger(), old, new)
    }

    /// Move everything that is booked for `old` to `new`, the symbol the same share has now. Returns what is
    /// held under `new` then. Nothing changes when the two cannot be one share, or when `new` is held or
    /// ordered itself.
    pub fn rename(
        &mut self,
        old: &InstrumentId,
        new: &InstrumentId,
    ) -> Result<Decimal, EngineError> {
        self.rename_with(old, new, || Ok(()))
    }

    /// [`Self::rename`] together with `others`, what else has the old symbol. They come once the account has
    /// agreed and before it is saved. When they fail, the account stays as it was.
    pub fn rename_with(
        &mut self,
        old: &InstrumentId,
        new: &InstrumentId,
        others: impl FnOnce() -> Result<(), String>,
    ) -> Result<Decimal, EngineError> {
        self.with_current(|conn, ledger| {
            check(conn, ledger, old, new)?;
            let before = Sums::of(conn, &[old, new])?;
            let [from, to] = [old, new].map(|id| id.canonical().to_string());
            move_rows(conn, &from, &to)?;
            // Whatever splits were booked: what is held and what each trade was worth stay the same.
            if !Sums::of(conn, &[new])?.same(&before) {
                return Err(refuse(format!(
                    "the splits that are booked for {old} and {new} do not fit together, so what is held would \
                     change. Nothing was changed"
                )));
            }
            others().map_err(refuse)
        })?;
        let held = self.ledger().position(new);
        Ok(held.map_or(Decimal::ZERO, |p| p.net_qty()))
    }
}
