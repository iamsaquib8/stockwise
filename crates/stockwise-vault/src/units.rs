//! Saved prices of listings whose currency only the price feed knows, such as `VOD.L`.
//!
//! Their files keep the numbers as the exchange quotes them, for London mostly in pence, as every
//! version has done. `listings` in the catalog says which unit that is. Bars, ticks and dividends
//! leave and enter the vault in the main currency only, through the methods here; the `_stored`
//! ones they build on are private to this crate.

use crate::catalog::sqlite_err;
use crate::{SegmentKind, SegmentMeta, Vault, VaultError};
use rusqlite::{OptionalExtension, params};
use rust_decimal::Decimal;
use stockwise_types::{Bar, Dividend, InstrumentId, Price, QuoteUnit, Tick};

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
    use std::path::PathBuf;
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
}
