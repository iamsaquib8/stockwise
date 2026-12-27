//! `vault import` and backtests on the user's own prices (`backtest --own-prices`). They are stored
//! apart from downloaded ones, see [`OwnPrices`].

use crate::cli::error::bail_invalid;
use crate::cli::history::{bar_kind, now_ns};
use crate::cli::report::short;
use crate::cli::{OutputFormat, YesNo, bhavcopy, runtime, symbols};
use anyhow::{Context, Result, bail};
use std::path::Path;
use stockwise_types::{Bar, InstrumentId, QuoteUnit};
use stockwise_vault::{BadRow, CsvBars, OwnPrices, SegmentKind, VaultError, read_bars_csv};
use stockwise_venues::history::{session_date, without_hole};

/// Where the prices of a backtest are from, for a reader.
pub const LABEL: &str = "your own file";

/// `vault import` as typed.
#[derive(Debug, Clone, Copy)]
pub struct Import<'a> {
    pub symbol: &'a str,
    pub file: &'a Path,
    pub split_adjusted: YesNo,
    pub currency: Option<&'a str>,
    pub resolution: &'a str,
    pub replace: bool,
}

fn bars_name(kind: SegmentKind) -> &'static str {
    if kind == SegmentKind::Bars1m {
        "minute bars"
    } else {
        "daily bars"
    }
}

/// What to add to a command so that it uses bars of `kind`.
fn resolution_flag(kind: SegmentKind) -> &'static str {
    if kind == SegmentKind::Bars1m {
        " --resolution 1m"
    } else {
        ""
    }
}

/// The unit the prices of the file are in, when the symbol leaves that open.
fn unit_of(id: &InstrumentId, typed: Option<&str>) -> Result<Option<QuoteUnit>> {
    let typed = match typed.map(|code| (code, QuoteUnit::from_feed(code))) {
        None => None,
        Some((_, Ok(unit))) => Some(unit),
        Some((code, Err(_))) => bail_invalid!(
            "`{code}` is not a currency StockWise knows; use a code such as USD, GBP for pounds or GBp for pence"
        ),
    };
    if id.currency_from_feed() {
        if typed.is_none() {
            bail_invalid!(
                "the symbol {id} does not say what its prices are in; add `--currency`, for example \
                 `--currency GBP` for pounds or `--currency GBp` for pence (`vault export` writes the main currency, so pounds)"
            );
        }
        return Ok(typed);
    }
    let settled = match id.quote_currency() {
        Ok(currency) => currency,
        Err(reason) => bail_invalid!("the currency of {id} is not known: {reason}"),
    };
    if let Some(unit) = typed.filter(|u| u.code() != settled.code()) {
        bail_invalid!(
            "prices of {id} are in {}, not in {unit}; convert the file first",
            settled.code()
        );
    }
    Ok(None)
}

fn refused(file: &Path, bad: &[BadRow]) -> String {
    const SHOWN: usize = 10;
    let mut text = format!("nothing was loaded from `{}`:", file.display());
    for row in bad.iter().take(SHOWN) {
        text.push_str(&format!("\n  line {}: {}", row.line, row.reason));
    }
    if bad.len() > SHOWN {
        text.push_str(&format!("\n  and {} more", bad.len() - SHOWN));
    }
    text
}

/// `stockwise vault import`.
pub fn import(vault_root: &Path, asked: Import<'_>, format: OutputFormat) -> Result<()> {
    let id = symbols::parse(asked.symbol)?;
    bhavcopy::refuse_raw(&id)?;
    let kind = bar_kind(asked.resolution)?;
    let unit = unit_of(&id, asked.currency)?;
    let text = std::fs::read_to_string(asked.file)
        .with_context(|| format!("cannot read `{}`", asked.file.display()))?;
    let about = CsvBars {
        instrument: &id,
        kind,
        unit,
        now_ns: now_ns(),
    };
    let read = match read_bars_csv(&text, about) {
        Ok(read) => read,
        Err(bad) => bail_invalid!("{}", refused(asked.file, &bad)),
    };
    let own = OwnPrices::open(vault_root)?;
    if own.split_adjusted(&id, kind)?.is_some() && !asked.replace {
        bail_invalid!(
            "you loaded {} of {id} before; add `--replace` to use this file instead of them",
            bars_name(kind)
        );
    }
    let adjusted = asked.split_adjusted == YesNo::Yes;
    let segments = own
        .replace(&id, kind, &read.bars, adjusted)
        .with_context(|| format!("could not save the prices of {id}"))?;
    if !read.unused.is_empty() {
        eprintln!("note: not used: {}", read.unused.join(", "));
    }
    let (first, last) = (&read.bars[0], &read.bars[read.bars.len() - 1]);
    let currency = match first.instrument.quote_currency() {
        Ok(currency) => currency.code().to_string(),
        Err(_) => "an unknown currency".to_string(),
    };
    let summary = format!(
        "loaded {} {} of {id} from {} to {}, in {currency}, {}adjusted for splits\n\
         test on them: stockwise backtest sma-cross --symbols {}{} --own-prices",
        read.bars.len(),
        bars_name(kind),
        session_date(&id, first.open_ts_ns),
        session_date(&id, last.open_ts_ns),
        if adjusted { "" } else { "not " },
        short(&id.to_string()),
        resolution_flag(kind),
    );
    runtime::emit_segments(format, &segments, &summary)
}

/// Whether the user loaded bars of `id`. `false` when they cannot be read: [`load_bars`] says why.
pub fn has(vault_root: &Path, id: &InstrumentId, kind: SegmentKind) -> bool {
    let own = OwnPrices::open(vault_root).map_err(anyhow::Error::from);
    own.is_ok_and(|own| {
        own.split_adjusted(id, kind)
            .is_ok_and(|known| known.is_some())
    })
}

/// The user's bars for a backtest, starting up to `lead_ns` before `from`, and whether they are
/// adjusted for splits. Nothing is downloaded, and downloaded bars never stand in for them.
pub fn load_bars(
    vault_root: &Path,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
    lead_ns: i64,
) -> Result<(Vec<Bar>, bool)> {
    let own = OwnPrices::open(vault_root)?;
    let Some(adjusted) = own.split_adjusted(id, kind)? else {
        bail_invalid!(
            "you have no {} of {id} of your own; load a file with `stockwise vault import {} <FILE> --split-adjusted <yes|no>{}`",
            bars_name(kind),
            short(&id.to_string()),
            resolution_flag(kind)
        );
    };
    let start = from.map_or(i64::MIN, |from| from.saturating_sub(lead_ns));
    let range = (start, to.unwrap_or(i64::MAX));
    let read = || {
        // Reading alone does not notice a changed header, such as another number of decimals.
        let damaged = own.vault().damaged(id, kind)?;
        if let Some(month) = damaged.into_iter().find(|d| d.touches(range)) {
            bail!("the saved file for {} is damaged or gone", month.period);
        }
        Ok(own.vault().read_bars(id, kind, range.0, range.1)?)
    };
    let mut bars = read().map_err(|e| {
        // Loading the file again would delete one that only a newer StockWise can read.
        let advice = match e.downcast_ref() {
            Some(VaultError::NewerSegment(_)) => "",
            _ => "; load the file again with `--replace`",
        };
        e.context(format!("cannot read your own prices of {id}{advice}"))
    })?;
    if let Some(from) = from {
        bars.drain(..without_hole(&bars, from, kind));
    }
    Ok((bars, adjusted))
}

/// What a test on prices that are not adjusted for splits has to say.
pub fn not_adjusted_text(id: &InstrumentId) -> String {
    format!(
        "your own prices of {id} are not adjusted for splits, so a split looks like a sudden fall or rise"
    )
}
