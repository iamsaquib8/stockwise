//! A share of the paper account that has a new symbol.
//!
//! Prices come under the new symbol only, so without this a holding could be neither valued nor sold.
//! Every row of the old symbol gets the new one. Cash, quantities, prices and order ids stay, so the account
//! adds up to the same. `renames` keeps what was renamed, for `compare`, which reads older runs.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::paper::{PaperBackplane, load_fills};
use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::Decimal;
use stockwise_types::InstrumentId;

/// Older programs do not need it, so it is no new version of the account.
const RENAMES_SQL: &str = "
CREATE TABLE IF NOT EXISTS renames (
    old_name   TEXT NOT NULL,
    new_name   TEXT NOT NULL,
    renamed_ns INTEGER NOT NULL
);
";

/// Two splits of one share this close are one, as when it is booked.
const SAME_SPLIT_NS: i64 = 10 * 86_400 * 1_000_000_000;

/// A share that has another symbol since `at_ns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    /// Symbol before.
    pub old: InstrumentId,
    /// Symbol after.
    pub new: InstrumentId,
    /// When the account was told.
    pub at_ns: i64,
}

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

/// Why the fills of `old` and `new` cannot be of one share.
fn check(
    conn: &Connection,
    ledger: &PortfolioLedger,
    old: &InstrumentId,
    new: &InstrumentId,
) -> Result<(), EngineError> {
    let fills = load_fills(conn)?;
    let of = |id: &InstrumentId| {
        let id = id.clone();
        fills
            .iter()
            .map(|(_, f, _)| f)
            .filter(move |f| f.instrument == id)
    };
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
    // The old shares are from before a split that is booked for the new symbol, and up to its last fill.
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
    /// Move everything that is booked for `old` to `new`, the symbol the same share has now. Returns what is
    /// held under `new` then. Nothing changes when the two cannot be one share.
    pub fn rename(
        &mut self,
        old: &InstrumentId,
        new: &InstrumentId,
        now_ns: i64,
    ) -> Result<Decimal, EngineError> {
        if old == new {
            return Err(refuse(format!("{old} and {new} are one symbol")));
        }
        if old.is_crypto_pair() || new.is_crypto_pair() {
            return Err(refuse("only shares can be renamed".into()));
        }
        self.with_current(|conn, ledger| {
            check(conn, ledger, old, new)?;
            let [from, to] = [old, new].map(|id| id.canonical().to_string());
            move_rows(conn, &from, &to)?;
            conn.execute_batch(RENAMES_SQL)?;
            conn.execute(
                "INSERT INTO renames (old_name, new_name, renamed_ns) VALUES (?1, ?2, ?3)",
                params![from, to, now_ns],
            )?;
            Ok(())
        })?;
        let held = self.ledger().position(new);
        Ok(held.map_or(Decimal::ZERO, |p| p.net_qty()))
    }

    /// Every [`Self::rename`] of this account, the first one first.
    pub fn renames(&self) -> Result<Vec<Rename>, EngineError> {
        let conn = self.connection();
        if !has_table(conn, "renames")? {
            return Ok(Vec::new());
        }
        let mut stmt =
            conn.prepare("SELECT old_name, new_name, renamed_ns FROM renames ORDER BY rowid")?;
        let mut rows = stmt.query([])?;
        let mut all = Vec::new();
        while let Some(row) = rows.next()? {
            all.push(Rename {
                old: row.get::<_, String>(0)?.parse()?,
                new: row.get::<_, String>(1)?.parse()?,
                at_ns: row.get(2)?,
            });
        }
        Ok(all)
    }
}
