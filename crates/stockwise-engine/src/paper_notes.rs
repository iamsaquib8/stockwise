//! Notes of the user on paper orders, and why a strategy sent one.
//!
//! They are for the user alone: no alert has them, and no order is decided by them.

use crate::error::EngineError;
use crate::paper::PaperBackplane;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

/// Made with the first note. Older programs do not need it, so it is no new version of the account.
const NOTES_SQL: &str = "
CREATE TABLE IF NOT EXISTS order_notes (
    client_order_id TEXT PRIMARY KEY,
    note            TEXT,
    reason          TEXT
);
";

/// The longest note, in characters.
pub const LONGEST_NOTE: usize = 500;

/// What is written down about an order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderNote {
    /// The user's own words.
    pub note: Option<String>,
    /// The condition or stop that a strategy sent it for.
    pub reason: Option<String>,
}

fn has_notes(conn: &Connection) -> Result<bool, EngineError> {
    let sql = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'order_notes'";
    Ok(conn.query_row(sql, [], |_| Ok(())).optional()?.is_some())
}

/// `raw` on one line, without control characters and those that turn the direction of a text around.
fn cleaned(raw: &str) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let words = raw.split(|c: char| c.is_whitespace() || c.is_control());
    let words = words.map(|word| word.chars().filter(|c| !hidden(*c)).collect::<String>());
    let words: Vec<String> = words.filter(|word| !word.is_empty()).collect();
    words.join(" ")
}

/// `raw` as it is saved. `None` when nothing is left of it, and an error when it is too long.
pub fn clean_note(raw: &str) -> Result<Option<String>, EngineError> {
    let text = cleaned(raw);
    let length = text.chars().count();
    if length > LONGEST_NOTE {
        return Err(EngineError::InvalidParameter {
            name: "note",
            detail: format!("it has {length} characters, and {LONGEST_NOTE} are the most"),
        });
    }
    Ok((!text.is_empty()).then_some(text))
}

impl PaperBackplane {
    /// Write the user's `note` on an order, in place of the one before. One without any text takes it away.
    /// Returns it as it is saved.
    pub fn set_note(
        &self,
        client_order_id: &str,
        note: &str,
    ) -> Result<Option<String>, EngineError> {
        let note = clean_note(note)?;
        if !self.knows_order(client_order_id)? && self.fills_for_order(client_order_id)?.is_empty()
        {
            return Err(EngineError::OrderNotFound(client_order_id.to_string()));
        }
        if note.is_some() || has_notes(self.connection())? {
            self.connection().execute_batch(NOTES_SQL)?;
            self.connection().execute(
                "INSERT INTO order_notes (client_order_id, note) VALUES (?1, ?2)
                 ON CONFLICT(client_order_id) DO UPDATE SET note = excluded.note",
                params![client_order_id, note],
            )?;
        }
        Ok(note)
    }

    /// Write down why a strategy sent an order. What is too long is cut.
    pub fn set_reason(&self, client_order_id: &str, reason: &str) -> Result<(), EngineError> {
        let reason: String = cleaned(reason).chars().take(LONGEST_NOTE).collect();
        self.connection().execute_batch(NOTES_SQL)?;
        self.connection().execute(
            "INSERT INTO order_notes (client_order_id, reason) VALUES (?1, ?2)
             ON CONFLICT(client_order_id) DO UPDATE SET reason = excluded.reason",
            params![client_order_id, reason],
        )?;
        Ok(())
    }

    /// All that is written down, by the ids of the orders.
    pub fn order_notes(&self) -> Result<BTreeMap<String, OrderNote>, EngineError> {
        if !has_notes(self.connection())? {
            return Ok(BTreeMap::new());
        }
        let sql = "SELECT client_order_id, note, reason FROM order_notes
                   WHERE note IS NOT NULL OR reason IS NOT NULL";
        let mut stmt = self.connection().prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            let (note, reason) = (row.get(1)?, row.get(2)?);
            Ok((row.get(0)?, OrderNote { note, reason }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::heard;
    use rust_decimal_macros::dec;
    use stockwise_types::{
        Currency, Money, OrderIntent, OrderType, Price, Qty, RiskLimits, Side, TimeInForce,
    };

    fn account(tag: &str) -> (std::path::PathBuf, PaperBackplane) {
        let dir = std::env::temp_dir().join(format!("sw-notes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("paper.db");
        let mut paper = PaperBackplane::open(&path).unwrap();
        paper
            .deposit(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        (path, paper)
    }

    fn buy(paper: &mut PaperBackplane, id: &str) {
        let order = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: "BTC-USD".parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        };
        let price = Price::try_new(dec!(100)).unwrap();
        paper
            .execute_order(&order, price, Currency::USD, &CostModel::none(), &limits)
            .unwrap();
    }

    #[test]
    fn a_note_can_be_added_changed_and_taken_away_after_the_fill() {
        let (path, mut paper) = account("change");
        buy(&mut paper, "a");
        assert!(paper.order_notes().unwrap().is_empty());
        assert_eq!(
            paper
                .set_note("a", " breakout,\n stop at 1050\t")
                .unwrap()
                .as_deref(),
            Some("breakout, stop at 1050")
        );
        paper.set_reason("a", "close > highest(20)").unwrap();
        paper.set_note("a", "second thoughts").unwrap();
        drop(paper);
        let paper = PaperBackplane::open(&path).unwrap();
        let both = OrderNote {
            note: Some("second thoughts".into()),
            reason: Some("close > highest(20)".into()),
        };
        assert_eq!(paper.order_notes().unwrap()["a"], both);
        assert_eq!(paper.set_note("a", "  ").unwrap(), None);
        let left = &paper.order_notes().unwrap()["a"];
        assert_eq!((left.note.as_ref(), left.reason.is_some()), (None, true));
        assert!(matches!(
            paper.set_note("b", "x"),
            Err(EngineError::OrderNotFound(_))
        ));
        drop(paper);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_account_keeps_its_format_and_has_no_table_without_a_note() {
        let (path, mut paper) = account("format");
        buy(&mut paper, "a");
        paper.set_note("a", "").unwrap();
        assert!(!has_notes(paper.connection()).unwrap());
        paper.set_note("a", "x").unwrap();
        let version: i64 = (paper.connection())
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 7);
        // A view of the account has them too.
        let look = PaperBackplane::look(&path).unwrap().unwrap();
        assert_eq!(look.order_notes().unwrap().len(), 1);
        drop((look, paper));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn hidden_characters_are_left_out_and_a_long_note_is_refused() {
        let clean = |raw: &str| clean_note(raw).unwrap();
        assert_eq!(
            clean("a\u{1b}[31mb\u{202e}c\u{0}").as_deref(),
            Some("a [31mbc")
        );
        assert_eq!(clean("\u{200b}\r\n"), None);
        assert_eq!(clean("₹ और é").as_deref(), Some("₹ और é"));
        assert!(clean_note(&"é".repeat(LONGEST_NOTE)).is_ok());
        let err = clean_note(&"x".repeat(LONGEST_NOTE + 1)).unwrap_err();
        assert!(err.to_string().contains("501 characters"), "{err}");
    }

    #[test]
    fn an_alert_does_not_have_the_note() {
        let (path, paper) = account("alert");
        drop(paper);
        // Only the orders of a watched account are told.
        stockwise_bus::notice::watch_account(&path);
        let mut paper = PaperBackplane::open(&path).unwrap();
        heard::start();
        buy(&mut paper, "a");
        paper.set_note("a", "a private thought").unwrap();
        paper.set_reason("a", "a private rule").unwrap();
        buy(&mut paper, "b");
        let told = heard::take();
        assert_eq!(told.len(), 2, "{told:?}");
        for notice in told {
            assert!(!format!("{notice:?}").contains("private"), "{notice:?}");
        }
        drop(paper);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
