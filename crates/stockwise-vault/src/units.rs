//! Saved prices of listings whose currency only the price feed knows, such as `VOD.L`.
//!
//! Their files keep the numbers as the exchange quotes them, for London mostly in pence, as every
//! version has done. `listings` in the catalog says which unit that is. Bars, ticks and dividends
//! leave and enter the vault in the main currency only, through the methods here; the `_stored`
//! ones they build on are private to this crate.

use crate::catalog::sqlite_err;
use crate::vault::{now_unix_ns, resolve_segment_path, sanitize_path_component};
use crate::{SegmentKind, SegmentMeta, Vault, VaultError};
use rusqlite::{OptionalExtension, params};
use rust_decimal::Decimal;
use std::path::PathBuf;
use stockwise_types::{Bar, Dividend, InstrumentId, Price, QuoteUnit, Tick, private_fs};

type Convert = fn(QuoteUnit, Decimal) -> Option<Decimal>;

fn amount(value: Decimal, unit: QuoteUnit, convert: Convert) -> Result<Decimal, VaultError> {
    convert(unit, value).ok_or_else(|| VaultError::InvalidRecord {
        reason: format!("price {value} is out of range in {unit}"),
    })
}

fn price(value: Price, unit: QuoteUnit, convert: Convert) -> Result<Price, VaultError> {
    Ok(Price::try_new(amount(value.as_decimal(), unit, convert)?)?)
}

fn bar(mut bar: Bar, unit: QuoteUnit, convert: Convert) -> Result<Bar, VaultError> {
    for field in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
        *field = price(*field, unit, convert)?;
    }
    bar.instrument = bar.instrument.with_unit(unit);
    Ok(bar)
}

fn tick(mut tick: Tick, unit: QuoteUnit, convert: Convert) -> Result<Tick, VaultError> {
    tick.last = price(tick.last, unit, convert)?;
    for side in [&mut tick.bid, &mut tick.ask] {
        *side = side.map(|p| price(p, unit, convert)).transpose()?;
    }
    tick.instrument = tick.instrument.with_unit(unit);
    Ok(tick)
}

fn dividend(mut paid: Dividend, unit: QuoteUnit, convert: Convert) -> Result<Dividend, VaultError> {
    paid.amount = amount(paid.amount, unit, convert)?;
    paid.instrument = paid.instrument.with_unit(unit);
    Ok(paid)
}

impl Vault {
    /// The unit the saved prices of `instrument` are in, once the price feed has named it. `None`
    /// also for a listing whose symbol settles its currency: those need no conversion.
    pub fn unit(&self, instrument: &InstrumentId) -> Result<Option<QuoteUnit>, VaultError> {
        if !instrument.currency_from_feed() {
            return Ok(None);
        }
        let id = instrument.canonical();
        let code: Option<String> = self
            .catalog()
            .lock_conn()?
            .query_row(
                "SELECT unit FROM listings WHERE venue = ?1 AND symbol = ?2",
                params![id.venue(), id.symbol()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| sqlite_err("read the currency of a listing".to_string(), err))?;
        Ok(code.map(|code| QuoteUnit::from_feed(&code)).transpose()?)
    }

    /// Save what the price feed quotes `said` in, if nothing is saved yet. Prices saved before that
    /// are taken to be in the same unit. `None` when no unit is needed.
    ///
    /// Fails when the currency is not known, or is another one than the saved prices are in.
    pub fn learn_unit(&self, said: &InstrumentId) -> Result<Option<QuoteUnit>, VaultError> {
        if !said.currency_from_feed() {
            return Ok(None);
        }
        match (self.unit(said)?, said.unit()) {
            (Some(saved), Some(now)) if saved.currency() != now.currency() => {
                Err(VaultError::CurrencyChanged {
                    instrument: said.to_string(),
                    saved: saved.to_string(),
                    now: now.to_string(),
                })
            }
            (Some(saved), _) => Ok(Some(saved)),
            (None, None) => Err(unknown(said)),
            (None, Some(now)) => {
                let id = said.canonical();
                self.catalog()
                    .lock_conn()?
                    .execute(
                        "INSERT OR IGNORE INTO listings (venue, symbol, unit) VALUES (?1, ?2, ?3)",
                        params![id.venue(), id.symbol(), now.code()],
                    )
                    .map_err(|err| sqlite_err("save the currency of a listing".to_string(), err))?;
                Ok(Some(now))
            }
        }
    }

    /// Move what is saved of `said` out of the way when the feed quotes it in another unit now, so that
    /// it is downloaded again. Returns the folder the files are in from then on; nothing is deleted
    /// but the index, and the dividends, which come again with the prices.
    pub fn set_aside_changed(&self, said: &InstrumentId) -> Result<Option<PathBuf>, VaultError> {
        let _writer = self.lock_writer()?;
        let (Some(saved), Some(now)) = (self.unit(said)?, said.unit()) else {
            return Ok(None);
        };
        let id = said.canonical();
        // Interrupted between the two steps below, and the feed is back at the old unit.
        let mut files = Vec::new();
        for meta in self.catalog().list_segments(Some(&id))? {
            files.push(resolve_segment_path(self.root(), &meta.rel_path)?);
        }
        let moved_before = !files.is_empty() && files.iter().all(|file| !file.exists());
        if saved == now && !moved_before {
            return Ok(None);
        }
        let (venue, symbol) = (
            sanitize_path_component(id.venue())?,
            sanitize_path_component(id.symbol())?,
        );
        let io = |context: String| {
            move |err: std::io::Error| VaultError::Io {
                context,
                message: err.to_string(),
            }
        };
        let from = self.root().join("segments").join(venue).join(&symbol);
        let aside = self.root().join("set-aside");
        let to = aside.join(format!("{symbol}-{}-{}", saved.code(), now_unix_ns()));
        // The files first: when this is interrupted, the unit is still the old one and it can run again.
        let moved = from.exists();
        if moved {
            private_fs::create_dir_all(&aside)
                .map_err(io(format!("create {}", aside.display())))?;
            std::fs::rename(&from, &to).map_err(io(format!("move {}", from.display())))?;
        }
        self.catalog().forget_listing(&id)?;
        Ok(moved.then_some(to))
    }

    /// Unit to read `instrument` in, or `None` when what is saved needs no conversion.
    fn reading(&self, instrument: &InstrumentId) -> Result<Option<QuoteUnit>, VaultError> {
        if !instrument.currency_from_feed() {
            return Ok(None);
        }
        self.unit(instrument)?
            .or(instrument.unit())
            .map(Some)
            .ok_or_else(|| unknown(instrument))
    }

    /// Unit to write `instrument` in, from what the first of the new records says.
    fn writing(
        &self,
        instrument: &InstrumentId,
        first: Option<&InstrumentId>,
    ) -> Result<Option<QuoteUnit>, VaultError> {
        self.learn_unit(first.filter(|id| id.unit().is_some()).unwrap_or(instrument))
    }

    /// Partition `bars` by UTC `YYYY-MM`, merge with existing segments on disk, write `.swv`
    /// files atomically, and register updated metadata in `catalog.db`. For a listing whose
    /// currency only the price feed knows, the bars have to name it, see [`InstrumentId::unit`].
    pub fn write_bars(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        bars: &[Bar],
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        if bars.is_empty() {
            return Ok(Vec::new());
        }
        let Some(unit) = self.writing(instrument, bars.first().map(|b| &b.instrument))? else {
            return self.write_bars_stored(instrument, kind, bars);
        };
        let stored: Result<Vec<Bar>, _> = bars
            .iter()
            .map(|b| bar(b.clone(), unit, QuoteUnit::to_quoted))
            .collect();
        self.write_bars_stored(instrument, kind, &stored?)
    }

    /// Read sorted, deduplicated bars for `instrument` and `kind` with `open_ts_ns` in
    /// `[from_ts_ns, to_ts_ns]`, in the main currency of the listing.
    pub fn read_bars(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<Vec<Bar>, VaultError> {
        let stored = &instrument.canonical();
        let bars = self.read_bars_stored_as(stored, instrument, kind, from_ts_ns, to_ts_ns)?;
        if bars.is_empty() {
            return Ok(bars);
        }
        let Some(unit) = self.reading(instrument)? else {
            return Ok(bars);
        };
        bars.into_iter()
            .map(|b| bar(b, unit, QuoteUnit::to_main))
            .collect()
    }

    /// [`Self::write_bars`] for ticks.
    pub fn write_ticks(
        &self,
        instrument: &InstrumentId,
        ticks: &[Tick],
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        if ticks.is_empty() {
            return Ok(Vec::new());
        }
        let Some(unit) = self.writing(instrument, ticks.first().map(|t| &t.instrument))? else {
            return self.write_ticks_stored(instrument, ticks);
        };
        let stored: Result<Vec<Tick>, _> = ticks
            .iter()
            .map(|t| tick(t.clone(), unit, QuoteUnit::to_quoted))
            .collect();
        self.write_ticks_stored(instrument, &stored?)
    }

    /// Read sorted ticks for `instrument` with `ts_ns` in `[from_ts_ns, to_ts_ns]`, in the main
    /// currency of the listing.
    pub fn read_ticks(
        &self,
        instrument: &InstrumentId,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<Vec<Tick>, VaultError> {
        let stored = &instrument.canonical();
        let ticks = self.read_ticks_stored_as(stored, instrument, from_ts_ns, to_ts_ns)?;
        if ticks.is_empty() {
            return Ok(ticks);
        }
        let Some(unit) = self.reading(instrument)? else {
            return Ok(ticks);
        };
        ticks
            .into_iter()
            .map(|t| tick(t, unit, QuoteUnit::to_main))
            .collect()
    }

    /// Save the dividends of a downloaded range; see [`crate::Catalog::replace_dividends`].
    pub fn replace_dividends(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        asked: (i64, i64),
        dividends: &[Dividend],
        known: (i64, i64),
    ) -> Result<(), VaultError> {
        // Without one there is nothing to convert, and nothing that could name the currency.
        let unit = match dividends.first() {
            Some(first) => self.writing(instrument, Some(&first.instrument))?,
            None => None,
        };
        let Some(unit) = unit else {
            return self.replace_dividends_stored(instrument, kind, asked, dividends, known);
        };
        let stored: Result<Vec<Dividend>, _> = dividends
            .iter()
            .map(|d| dividend(d.clone(), unit, QuoteUnit::to_quoted))
            .collect();
        self.replace_dividends_stored(instrument, kind, asked, &stored?, known)
    }

    /// Saved dividends with an ex-date in `[from_ns, to_ns]`, oldest first, in the main currency of
    /// the listing.
    pub fn dividends(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Dividend>, VaultError> {
        let paid = self
            .catalog()
            .dividends(&instrument.canonical(), kind, from_ns, to_ns)?;
        if paid.is_empty() {
            return Ok(paid);
        }
        let Some(unit) = self.reading(instrument)? else {
            return Ok(paid);
        };
        paid.into_iter()
            .map(|d| dividend(d, unit, QuoteUnit::to_main))
            .collect()
    }
}

fn unknown(instrument: &InstrumentId) -> VaultError {
    VaultError::UnknownCurrency {
        instrument: instrument.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Currency, Qty, SessionState};

    const DAY_NS: i64 = 86_400 * 1_000_000_000;
    const D1: SegmentKind = SegmentKind::Bars1d;
    const ALL: (i64, i64) = (0, 1_000 * DAY_NS);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let name = format!("sw_vault_units_{tag}_{}", std::process::id());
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

    fn id(raw: &str) -> InstrumentId {
        raw.parse().unwrap()
    }

    fn quoted(raw: &str, unit: &str) -> InstrumentId {
        id(raw).with_unit(QuoteUnit::from_feed(unit).unwrap())
    }

    fn px(value: Decimal) -> Price {
        Price::try_new(value).unwrap()
    }

    fn bar_of(instrument: &InstrumentId, day: i64, close: Decimal) -> Bar {
        Bar {
            instrument: instrument.clone(),
            open_ts_ns: day * DAY_NS,
            close_ts_ns: (day + 1) * DAY_NS - 1,
            open: px(close),
            high: px(close),
            low: px(close),
            close: px(close),
            volume: dec!(7),
        }
    }

    fn tick_of(instrument: &InstrumentId, last: Decimal) -> Tick {
        Tick {
            instrument: instrument.clone(),
            ts_ns: DAY_NS,
            last: px(last),
            size: Qty::new(dec!(3)),
            bid: Some(px(last)),
            ask: None,
            session: SessionState::Regular,
        }
    }

    fn paid(instrument: &InstrumentId, amount: Decimal) -> Dividend {
        Dividend {
            instrument: instrument.clone(),
            ex_ns: DAY_NS,
            amount,
        }
    }

    /// A vault as a version from before the currency was saved left it: numbers in pence, and no
    /// word of that.
    fn old_vault(dir: &TempDir) -> Vault {
        let vault = Vault::open(&dir.0).unwrap();
        let vod = id("VOD.L");
        let bars = [
            bar_of(&vod, 1, dec!(126.7)),
            bar_of(&vod, 40, dec!(125.8499984741211)),
        ];
        vault.write_bars_stored(&vod, D1, &bars).unwrap();
        vault
            .write_ticks_stored(&vod, &[tick_of(&vod, dec!(126.7))])
            .unwrap();
        vault
            .replace_dividends_stored(&vod, D1, ALL, &[paid(&vod, dec!(2.11))], ALL)
            .unwrap();
        vault
            .catalog()
            .lock_conn()
            .unwrap()
            .execute_batch("DROP TABLE listings;")
            .unwrap();
        drop(vault);
        Vault::open(&dir.0).unwrap()
    }

    #[test]
    fn prices_saved_in_pence_by_an_older_version_are_read_in_pounds() {
        let dir = TempDir::new("old");
        let vault = old_vault(&dir);
        let read = |vault: &Vault, name: &str| vault.read_bars(&id(name), D1, ALL.0, ALL.1);
        // Not before the currency is known: 126.7 could be anything.
        let err = read(&vault, "VOD.L").unwrap_err();
        assert!(matches!(err, VaultError::UnknownCurrency { .. }), "{err}");
        assert!(vault.dividends(&id("VOD.L"), D1, ALL.0, ALL.1).is_err());
        assert!(vault.read_ticks(&id("VOD.L"), ALL.0, ALL.1).is_err());

        vault.learn_unit(&quoted("VOD.L", "GBp")).unwrap();
        drop(vault);
        let vault = Vault::open(&dir.0).unwrap();
        for name in ["VOD.L", "LON:VOD", "YAHOO:VOD.L"] {
            let bars = read(&vault, name).unwrap();
            let closes: Vec<_> = bars.iter().map(|b| b.close.as_decimal()).collect();
            assert_eq!(closes, [dec!(1.267), dec!(1.258499984741211)], "{name}");
            assert_eq!(bars[0].volume, dec!(7));
            assert_eq!(bars[0].instrument.quote_currency(), Ok(Currency::GBP));
        }
        let ticks = vault.read_ticks(&id("VOD.L"), ALL.0, ALL.1).unwrap();
        assert_eq!(ticks[0].last, px(dec!(1.267)));
        assert_eq!(ticks[0].bid, Some(px(dec!(1.267))));
        assert_eq!(ticks[0].size.as_decimal(), dec!(3));
        let dividends = vault.dividends(&id("VOD.L"), D1, ALL.0, ALL.1).unwrap();
        assert_eq!(dividends[0].amount, dec!(0.0211));
        let csv = vault.export_bars_csv(&id("VOD.L"), D1, ALL.0, ALL.1);
        assert!(csv.unwrap().contains(",1.267,"));
        // The files are the same ones, so an older version can still read them.
        assert!(vault.verify_all(None).unwrap().iter().all(|r| r.ok));
        let stored = vault.read_bars_stored_as(&id("VOD.L"), &id("VOD.L"), D1, ALL.0, ALL.1);
        assert_eq!(stored.unwrap()[0].close, px(dec!(126.7)));
    }

    #[test]
    fn new_prices_join_the_old_ones_in_the_same_unit() {
        let dir = TempDir::new("join");
        let vault = old_vault(&dir);
        // The feed gives pounds by now; the first record says that the exchange quotes pence.
        let vod = quoted("LON:VOD", "GBp");
        vault
            .write_bars(&vod, D1, &[bar_of(&vod, 2, dec!(1.28))])
            .unwrap();
        vault
            .write_ticks(&vod, &[tick_of(&vod, dec!(1.29))])
            .unwrap();
        vault
            .replace_dividends(&vod, D1, ALL, &[paid(&vod, dec!(0.0122))], ALL)
            .unwrap();
        let bars = vault.read_bars(&id("VOD.L"), D1, ALL.0, ALL.1).unwrap();
        let closes: Vec<_> = bars.iter().map(|b| b.close.as_decimal()).collect();
        assert_eq!(closes, [dec!(1.267), dec!(1.28), dec!(1.258499984741211)]);
        let ticks = vault.read_ticks(&id("VOD.L"), ALL.0, ALL.1).unwrap();
        assert_eq!(ticks.len(), 2);
        assert!(ticks.iter().all(|t| t.last.as_decimal() < dec!(2)));
        let dividends = vault.dividends(&id("VOD.L"), D1, ALL.0, ALL.1).unwrap();
        assert_eq!(dividends[0].amount, dec!(0.0122));
        // Yahoo changing the label alone does not change what is saved.
        let pounds = quoted("VOD.L", "GBP");
        vault
            .write_bars(&pounds, D1, &[bar_of(&pounds, 3, dec!(1.30))])
            .unwrap();
        let bars = vault.read_bars(&id("VOD.L"), D1, ALL.0, ALL.1).unwrap();
        assert_eq!(bars[2].close, px(dec!(1.30)));
    }

    #[test]
    fn another_currency_or_none_is_refused_and_changes_nothing() {
        let dir = TempDir::new("changed");
        let vault = Vault::open(&dir.0).unwrap();
        let (dollars, pounds) = (quoted("CSPX.L", "USD"), quoted("CSPX.L", "GBP"));
        let unnamed = [bar_of(&id("CSPX.L"), 1, dec!(700))];
        assert!(vault.write_bars(&id("CSPX.L"), D1, &unnamed).is_err());
        vault
            .write_bars(&dollars, D1, &[bar_of(&dollars, 1, dec!(792.88))])
            .unwrap();
        let err = vault
            .write_bars(&pounds, D1, &[bar_of(&pounds, 2, dec!(600))])
            .unwrap_err()
            .to_string();
        assert!(err.contains("USD") && err.contains("GBP"), "{err}");
        let bars = vault.read_bars(&id("CSPX.L"), D1, ALL.0, ALL.1).unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, px(dec!(792.88)));
        assert_eq!(bars[0].instrument.quote_currency(), Ok(Currency::USD));
        // A listing whose symbol says it all needs none of this.
        let sap = id("SAP.DE");
        vault
            .write_bars(&sap, D1, &[bar_of(&sap, 1, dec!(200))])
            .unwrap();
        assert_eq!(vault.unit(&sap).unwrap(), None);
    }
    #[test]
    fn a_changed_share_is_set_aside_whole_and_starts_again() {
        let dir = TempDir::new("aside");
        let vault = old_vault(&dir);
        let pence = quoted("VOD.L", "GBp");
        vault.learn_unit(&pence).unwrap();
        let sap = id("SAP.DE");
        vault
            .write_bars(&sap, D1, &[bar_of(&sap, 1, dec!(200))])
            .unwrap();
        vault.add_coverage(&pence, D1, ALL.0, ALL.1).unwrap();
        // Nothing has changed, or nothing needs a unit.
        for same in [&pence, &sap, &id("VOD.L"), &quoted("MC.PA", "EUR")] {
            assert_eq!(vault.set_aside_changed(same).unwrap(), None);
        }
        let old: Vec<_> = vault.list_segments(Some(&pence)).unwrap();
        assert_eq!(old.len(), 3, "two months of bars and one of ticks");

        let euros = quoted("LON:VOD", "EUR");
        let aside = vault.set_aside_changed(&euros).unwrap().unwrap();
        let name = aside.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("VOD.L-GBp-"), "{name}");
        // Every file is there as it was, in pence.
        for meta in &old {
            let tail = meta.rel_path.split('/').skip(3).collect::<PathBuf>();
            let (header, len) = crate::verify_segment_file(&aside.join(tail)).unwrap();
            assert_eq!((header.crc32, len), (meta.crc32, meta.byte_len));
        }
        assert!(vault.list_segments(Some(&euros)).unwrap().is_empty());
        assert!(vault.coverage(&euros, D1).unwrap().is_empty());
        assert!(vault.dividend_coverage(&euros, D1).unwrap().is_empty());
        assert!(
            vault
                .dividends(&euros, D1, ALL.0, ALL.1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(vault.unit(&euros).unwrap(), None);
        assert_eq!(vault.read_bars(&sap, D1, ALL.0, ALL.1).unwrap().len(), 1);

        vault
            .write_bars(&euros, D1, &[bar_of(&euros, 1, dec!(1.5))])
            .unwrap();
        // Stopped after the files were moved, and then the feed took its change back.
        let folder = dir.0.join("segments/AUTO/VOD.L");
        std::fs::rename(&folder, dir.0.join("set-aside/by-hand")).unwrap();
        assert!(vault.read_bars(&euros, D1, ALL.0, ALL.1).is_err());
        assert_eq!(vault.set_aside_changed(&euros).unwrap(), None);
        assert!(
            vault
                .read_bars(&euros, D1, ALL.0, ALL.1)
                .unwrap()
                .is_empty()
        );
        vault
            .write_bars(&euros, D1, &[bar_of(&euros, 1, dec!(1.5))])
            .unwrap();
        drop(vault);
        let vault = Vault::open(&dir.0).unwrap();
        let bars = vault.read_bars(&id("VOD.L"), D1, ALL.0, ALL.1).unwrap();
        assert_eq!(bars.len(), 1, "none of the old ones came back");
        assert_eq!(bars[0].instrument.quote_currency(), Ok(Currency::EUR));
        assert!(vault.find_orphan_segments().unwrap().is_empty());
        assert!(vault.verify_all(None).unwrap().iter().all(|r| r.ok));
    }
}
