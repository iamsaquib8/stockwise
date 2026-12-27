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
use stockwise_types::InstrumentId;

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
    let waits: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM orders WHERE instrument = ?1 AND status IN ('open', 'accepted'))",
        [new.canonical().to_string()],
        |r| r.get(0),
    )?;
    // With a wrong symbol two companies would become one position, which nothing can separate again.
    if held(new) || waits {
        return Err(refuse(format!(
            "{new} has a position or a waiting order of its own, and the two are never joined. Sell it or cancel the \
             order first. Nothing was changed"
        )));
    }
    // The oldest shares are sold first, so a sale of the new symbol would count as one of the old shares.
    if held(old) && of(new).next().is_some() {
        return Err(refuse(format!(
            "{new} was traded in this account while {old} was held. Joined, those trades would change what your \
             {old} cost. `stockwise order sell` with `--limit` closes {old} at a price of your own. Nothing was changed"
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

/// Give every row of `old` the name `new`. Where both have one, the newer price and the split that was booked
/// for `new` stay.
fn move_rows(conn: &Connection, old: &str, new: &str) -> Result<(), EngineError> {
    for table in ["fills", "orders"] {
        let sql = format!("UPDATE {table} SET instrument = ?2 WHERE instrument = ?1");
        conn.execute(&sql, [old, new])?;
    }
    // Both can have closed trades from before one split, which then counts once for all of them.
    conn.execute(
        "DELETE FROM splits WHERE instrument = ?1 AND EXISTS (
            SELECT 1 FROM splits AS other WHERE other.instrument = ?2
            AND abs(other.ex_ns - splits.ex_ns) < ?3)",
        params![old, new, SAME_SPLIT_NS],
    )?;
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
            let [from, to] = [old, new].map(|id| id.canonical().to_string());
            move_rows(conn, &from, &to)?;
            others().map_err(refuse)
        })?;
        let held = self.ledger().position(new);
        Ok(held.map_or(Decimal::ZERO, |p| p.net_qty()))
    }
}
