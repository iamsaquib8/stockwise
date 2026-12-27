//! History saved under several names of one listing, from before each had only one.

use crate::{SegmentKind, Vault, VaultError, series_key};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use stockwise_types::{Bar, InstrumentId};

/// Whether two series are in the same units: most closes that both have are alike, as a venue
/// corrects single ones. The newest bar of each may have been saved while still forming, so it
/// proves nothing. Without a common bar the answer is no, because a split may lie between them.
fn same_units(kind: SegmentKind, a: &[Bar], b: &[Bar]) -> bool {
    let closes = |bars: &[Bar]| -> BTreeMap<i64, Decimal> {
        let finished = &bars[..bars.len().saturating_sub(1)];
        let close = |bar: &Bar| (series_key(kind, bar.open_ts_ns), bar.close.as_decimal());
        finished.iter().map(close).collect()
    };
    let (a, b) = (closes(a), closes(b));
    let common: Vec<_> = a
        .iter()
        .filter_map(|(at, x)| Some((*x, *b.get(at)?)))
        .collect();
    let alike = |(x, y): &&(Decimal, Decimal)| (x - y).abs() <= x * Decimal::new(5, 3);
    common.iter().filter(alike).count() * 2 > common.len()
}

impl Vault {
    /// Copy what was saved under other names of a listing to its canonical name, once. The files
    /// under the other names stay as they are.
    pub(crate) fn merge_names(&self) -> Result<(), VaultError> {
        for (name, kind) in self.catalog().unmerged_names()? {
            // A damaged file must not keep the rest of the vault from opening. It is tried again
            // the next time, and until then the listing is downloaded as if it were new.
            if self.merge_name(&name, kind).is_ok() {
                self.catalog().set_merged(&name, kind)?;
            }
        }
        Ok(())
    }

    fn merge_name(&self, name: &InstrumentId, kind: SegmentKind) -> Result<(), VaultError> {
        let (id, all) = (name.canonical(), (i64::MIN, i64::MAX));
        match kind {
            // Trades as they happened, in no adjusted units.
            SegmentKind::Ticks => {
                let ticks = self.read_ticks_stored_as(name, &id, all.0, all.1)?;
                self.write_ticks_stored(&self.lock_writer()?, &id, &ticks)?;
                return Ok(());
            }
            SegmentKind::BookL2 => return Ok(()),
            SegmentKind::Bars1m | SegmentKind::Bars1d => {}
        }
        let other = self.read_bars_stored_as(name, &id, kind, all.0, all.1, &[])?;
        let mut saved = self.read_bars_stored_as(&id, &id, kind, all.0, all.1, &[])?;
        if !saved.is_empty() && !same_units(kind, &saved, &other) {
            return Ok(());
        }
        // Of a bar that both have, the one already under the canonical name stays. Its last one
        // may be unfinished.
        if saved.last().map(|b| b.open_ts_ns) < other.last().map(|b| b.open_ts_ns) {
            saved.pop();
        }
        let known: std::collections::BTreeSet<i64> = saved
            .iter()
            .map(|b| series_key(kind, b.open_ts_ns))
            .collect();
        let new: Vec<Bar> = other
            .into_iter()
            .filter(|b| !known.contains(&series_key(kind, b.open_ts_ns)))
            .collect();
        self.write_bars_stored(&self.lock_writer()?, &id, kind, &new)?;
        for (from, to) in self.catalog().dividend_coverage(name, kind)? {
            let mut paid = self.catalog().dividends(name, kind, from, to)?;
            for dividend in &mut paid {
                dividend.instrument = id.clone();
            }
            self.replace_dividends_stored(
                &self.lock_writer()?,
                &id,
                kind,
                (from, to),
                &paid,
                (from, to),
            )?;
        }
        // Last, so that an interrupted merge does not claim bars that are not there.
        for (from, to) in self.catalog().coverage(name, kind)? {
            self.add_coverage(&id, kind, from, to)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use rust_decimal_macros::dec;
    use std::path::{Path, PathBuf};
    use stockwise_types::{Dividend, Price};

    const DAY_NS: i64 = 86_400 * 1_000_000_000;
    const D1: SegmentKind = SegmentKind::Bars1d;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn id(raw: &str) -> InstrumentId {
        raw.parse().unwrap()
    }

    fn bars(days: std::ops::Range<i64>, scale: Decimal) -> Vec<Bar> {
        days.map(|day| {
            let price = Price::try_new((Decimal::from(day) + dec!(100)) * scale).unwrap();
            Bar {
                instrument: id("INFY.NS"),
                open_ts_ns: day * DAY_NS,
                close_ts_ns: (day + 1) * DAY_NS - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1),
            }
        })
        .collect()
    }

    /// Save `days` as a program that kept `NSE:INFY` apart did.
    fn save_as_nse(root: &Path, days: std::ops::Range<i64>, scale: Decimal) {
        let vault = Vault::open(root).unwrap();
        let (infy, range) = (id("INFY.NS"), (days.start * DAY_NS, days.end * DAY_NS - 1));
        let paid = Dividend {
            instrument: infy.clone(),
            ex_ns: range.0,
            amount: dec!(5),
        };
        vault.write_bars(&infy, D1, &bars(days, scale)).unwrap();
        vault.add_coverage(&infy, D1, range.0, range.1).unwrap();
        vault
            .replace_dividends(&infy, D1, range, &[paid], range)
            .unwrap();
        drop(vault);
        std::fs::create_dir_all(root.join("segments/NSE")).unwrap();
        std::fs::rename(
            root.join("segments/AUTO/INFY.NS"),
            root.join("segments/NSE/INFY"),
        )
        .unwrap();
        let db = Connection::open(root.join("catalog.db")).unwrap();
        db.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        for table in ["instruments", "segments", "coverage", "dividends"] {
            db.execute_batch(&format!(
                "UPDATE {table} SET venue = 'NSE', symbol = 'INFY';"
            ))
            .unwrap();
        }
        db.execute_batch(
            "UPDATE segments SET rel_path = replace(rel_path, 'AUTO/INFY.NS', 'NSE/INFY');",
        )
        .unwrap();
    }

    fn root(tag: &str) -> TempDir {
        let dir = format!("sw_vault_names_{tag}_{}", std::process::id());
        let dir = TempDir(std::env::temp_dir().join(dir));
        let _ = std::fs::remove_dir_all(&dir.0);
        dir
    }

    fn opens(vault: &Vault, name: &str) -> Vec<i64> {
        let bars = vault.read_bars(&id(name), D1, i64::MIN, i64::MAX).unwrap();
        bars.iter().map(|b| b.open_ts_ns / DAY_NS).collect()
    }

    #[test]
    fn history_saved_under_another_name_is_found_and_kept() {
        let dir = root("alias");
        save_as_nse(&dir.0, 0..40, dec!(1));
        let vault = Vault::open(&dir.0).unwrap();
        for name in ["INFY.NS", "NSE:INFY", "YAHOO:INFY.NS"] {
            assert_eq!(opens(&vault, name), (0..40).collect::<Vec<_>>());
            // Nothing is left to download.
            let covered = [(0, 40 * DAY_NS - 1)];
            assert_eq!(vault.coverage(&id(name), D1).unwrap(), covered);
            assert_eq!(vault.dividend_coverage(&id(name), D1).unwrap(), covered);
            assert_eq!(vault.dividends(&id(name), D1, 0, DAY_NS).unwrap().len(), 1);
        }
        assert!(opens(&vault, "INFY.BO").is_empty() && opens(&vault, "INFY").is_empty());
        // The old files stay, and what is removed later does not come back from them.
        assert!(dir.0.join("segments/NSE/INFY/bars_1d/1970-01.swv").exists());
        assert!(vault.verify_all(None).unwrap().iter().all(|r| r.ok));
        vault.remove_series(&id("NSE:INFY"), D1).unwrap();
        assert!(dir.0.join("segments/NSE/INFY/bars_1d/1970-01.swv").exists());
        assert!(opens(&Vault::open(&dir.0).unwrap(), "INFY.NS").is_empty());
    }

    #[test]
    fn two_histories_of_one_share_are_joined_only_in_the_same_units() {
        for (tag, scale, days) in [("same", dec!(1), 0..60), ("split", dec!(2), 30..60)] {
            let dir = root(tag);
            save_as_nse(&dir.0, 0..40, scale);
            let vault = Vault::open(&dir.0).unwrap();
            // As if both names had been saved before either was looked at.
            vault.remove_series(&id("INFY.NS"), D1).unwrap();
            let mut newer = bars(30..60, dec!(1));
            // The venue corrected one close since.
            newer[2].close = Price::try_new(dec!(120)).unwrap();
            newer[2].low = newer[2].close;
            vault.write_bars(&id("INFY.NS"), D1, &newer).unwrap();
            drop(vault);
            let db = Connection::open(dir.0.join("catalog.db")).unwrap();
            db.execute_batch("DELETE FROM merged_names;").unwrap();
            let vault = Vault::open(&dir.0).unwrap();
            assert_eq!(opens(&vault, "NSE:INFY"), days.collect::<Vec<_>>(), "{tag}");
        }
    }
}
