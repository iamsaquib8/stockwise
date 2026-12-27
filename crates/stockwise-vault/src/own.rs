//! Prices the user loaded from their own files. They are in a vault of their own, inside the folder
//! `own` of the vault for downloaded prices, so that no command can mix the two.

use crate::catalog::sqlite_err;
use crate::segment::fit_bars;
use crate::vault::partition_bars;
use crate::{SegmentKind, SegmentMeta, Vault, VaultError, infer_bars_scales};
use rusqlite::{OptionalExtension, params};
use std::path::{Path, PathBuf};
use stockwise_types::{Bar, InstrumentId};

/// The user's own prices.
#[derive(Debug)]
pub struct OwnPrices {
    vault: Vault,
}

fn folder(vault_root: &Path) -> PathBuf {
    vault_root.join("own")
}

impl OwnPrices {
    /// Open those beside the vault at `vault_root`, or start with none.
    pub fn open(vault_root: &Path) -> Result<Self, VaultError> {
        let vault = Vault::open(&folder(vault_root))?;
        vault
            .catalog()
            .lock_conn()?
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS own_series (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     split_adjusted INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol, kind)
                 );",
            )
            .map_err(|err| sqlite_err("prepare own prices".to_string(), err))?;
        Ok(Self { vault })
    }

    /// The vault they are in, to read, list and check them.
    #[must_use]
    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    /// Whether the user said that the bars of a series are adjusted for splits. `None` when there
    /// are no bars.
    pub fn split_adjusted(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<Option<bool>, VaultError> {
        if !self.has(instrument, |k| k == kind)? {
            return Ok(None);
        }
        let id = instrument.canonical();
        self.vault
            .catalog()
            .lock_conn()?
            .query_row(
                "SELECT split_adjusted FROM own_series WHERE venue = ?1 AND symbol = ?2 AND kind = ?3",
                params![id.venue(), id.symbol(), kind.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| sqlite_err("read own prices".to_string(), err))
    }

    fn has(
        &self,
        instrument: &InstrumentId,
        wanted: impl Fn(SegmentKind) -> bool,
    ) -> Result<bool, VaultError> {
        let segments = self.vault.list_segments(Some(instrument))?;
        Ok(segments.iter().any(|s| wanted(s.kind)))
    }

    /// Put `bars` in the place of the whole series, so that two files are never mixed. Bars that
    /// cannot be saved are refused before the old ones are removed.
    pub fn replace(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        bars: &[Bar],
        split_adjusted: bool,
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        for mut month in partition_bars(instrument, kind, bars)?.into_values() {
            fit_bars(&mut month)?;
            infer_bars_scales(&month)?;
        }
        let id = instrument.canonical();
        if !self.has(&id, |k| k != kind)? {
            // Nothing else is saved in the old currency.
            self.vault.catalog().forget_unit(&id)?;
        } else if let Some(bar) = bars.first() {
            self.vault.learn_unit(&bar.instrument)?;
        }
        self.vault.remove_series(&id, kind)?;
        self.vault
            .catalog()
            .lock_conn()?
            .execute(
                "INSERT OR REPLACE INTO own_series (venue, symbol, kind, split_adjusted)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id.venue(), id.symbol(), kind.as_str(), split_adjusted],
            )
            .map_err(|err| sqlite_err("save own prices".to_string(), err))?;
        self.vault.write_bars(instrument, kind, bars)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::{Price, QuoteUnit};

    const DAY_NS: i64 = 86_400 * 1_000_000_000;
    const D1: SegmentKind = SegmentKind::Bars1d;
    const M1: SegmentKind = SegmentKind::Bars1m;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let name = format!("sw_vault_own_{tag}_{}", std::process::id());
            let dir = Self(std::env::temp_dir().join(name));
            let _ = std::fs::remove_dir_all(&dir.0);
            dir
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bars(id: &InstrumentId, days: std::ops::Range<i64>, price: Decimal) -> Vec<Bar> {
        let price = Price::try_new(price).unwrap();
        days.map(|day| Bar {
            instrument: id.clone(),
            open_ts_ns: day * DAY_NS,
            close_ts_ns: day * DAY_NS + 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1),
        })
        .collect()
    }

    #[test]
    fn an_expensive_share_is_loaded_with_the_decimals_that_fit() {
        let dir = TempDir::new("expensive");
        let own = OwnPrices::open(&dir.0).unwrap();
        let id: InstrumentId = "ELCIDIN.BO".parse().unwrap();
        let mut month = bars(&id, 0..1, dec!(2.0999999046325684));
        month.extend(bars(&id, 1..2, dec!(225000)));
        own.replace(&id, D1, &month, true).unwrap();
        let saved = own.vault.read_bars(&id, D1, 0, i64::MAX).unwrap();
        let closes: Vec<_> = saved.iter().map(|b| b.close.as_decimal()).collect();
        assert_eq!(closes, [dec!(2.0999999046326), dec!(225000)]);
    }

    #[test]
    fn a_new_file_replaces_the_old_one_and_downloaded_bars_stay_apart() {
        let dir = TempDir::new("replace");
        let id: InstrumentId = "AAPL".parse().unwrap();
        let downloaded = Vault::open(&dir.0).unwrap();
        let theirs = bars(&id, 0..5, dec!(7));
        downloaded.write_bars(&id, D1, &theirs).unwrap();
        let own = OwnPrices::open(&dir.0).unwrap();
        assert_eq!(own.split_adjusted(&id, D1).unwrap(), None);
        own.replace(&id, D1, &bars(&id, 0..90, dec!(9)), true)
            .unwrap();
        assert_eq!(own.split_adjusted(&id, D1).unwrap(), Some(true));
        assert_eq!(own.split_adjusted(&id, M1).unwrap(), None);

        // One that cannot be saved leaves everything as it was.
        let mut broken = bars(&id, 0..3, dec!(900_000_000_000_000_000));
        broken[1] = bars(&id, 1..2, dec!(0.123456789012345)).remove(0);
        assert!(own.replace(&id, D1, &broken, false).is_err());
        assert_eq!(own.split_adjusted(&id, D1).unwrap(), Some(true));
        assert_eq!(
            own.vault().read_bars(&id, D1, 0, i64::MAX).unwrap().len(),
            90
        );

        let newer = bars(&id, 60..70, dec!(3));
        own.replace(&id, D1, &newer, false).unwrap();
        let own = OwnPrices::open(&dir.0).unwrap();
        assert_eq!(own.vault().read_bars(&id, D1, 0, i64::MAX).unwrap(), newer);
        assert_eq!(own.split_adjusted(&id, D1).unwrap(), Some(false));
        assert_eq!(downloaded.read_bars(&id, D1, 0, i64::MAX).unwrap(), theirs);
        assert!(downloaded.verify_all(None).unwrap().len() == 1);
    }

    #[test]
    fn a_new_file_can_be_in_another_currency_unless_other_bars_are_in_the_old_one() {
        let dir = TempDir::new("unit");
        let quoted = |unit: &str| -> InstrumentId {
            let id: InstrumentId = "VOD.L".parse().unwrap();
            id.with_unit(QuoteUnit::from_feed(unit).unwrap())
        };
        let (pence, euros) = (quoted("GBp"), quoted("EUR"));
        let own = OwnPrices::open(&dir.0).unwrap();
        let put = |id: &InstrumentId, kind| own.replace(id, kind, &bars(id, 0..3, dec!(2)), true);
        put(&pence, D1).unwrap();
        put(&euros, D1).unwrap();
        assert_eq!(own.vault().unit(&euros).unwrap(), euros.unit());
        put(&euros, M1).unwrap();
        assert!(matches!(
            put(&pence, D1),
            Err(VaultError::CurrencyChanged { .. })
        ));
        let kept = own.vault().read_bars(&euros, D1, 0, i64::MAX).unwrap();
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0].close.as_decimal(), dec!(2));
    }
}
