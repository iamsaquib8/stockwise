//! Prices for a page that only reads: the saved ones, and those that are missing straight from the feed. Nothing is
//! saved. The bars are those that [`crate::frames::load`] gives, which saves what it asks for.

use crate::MarketFeed;
use crate::frames::{Known, TimeFrame};
use crate::history::{
    DAY_NS, Note, RECENT_MINUTES_NS, Reporter, both, far_apart, fetch_page, has_ended,
    leave_out_idle, missing, months_before, now_ns, overlap_ns, page_end, rescaled,
    settled_dividends,
};
use anyhow::{Context, Result, anyhow, ensure};
use std::collections::BTreeMap;
use stockwise_types::{Bar, Dividend, InstrumentId};
use stockwise_vault::{SegmentKind, Vault, series_key};

/// More requests than this for one symbol are a download, and no look.
const MOST_PAGES: usize = 24;
/// Days to look back when nothing is saved, as for a download.
const LOOKBACK_DAYS: i64 = 1_826;

/// What [`look`] found.
#[derive(Debug, Clone, Default)]
pub struct Looked {
    pub bars: Vec<Bar>,
    pub dividends: Vec<Dividend>,
    /// Whether all dividends of these days are known.
    pub complete: bool,
}

/// The bars of `id` that open up to `to`, all there are. When the feed does not answer the saved ones have to do, and
/// `report` hears of it. An error when the saved ones no longer fit what the feed says: then a download sorts it out.
pub async fn look(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    frame: TimeFrame,
    to: i64,
    report: &dyn Reporter,
) -> Result<Looked> {
    frame.ensure(id).map_err(|e| anyhow!(e))?;
    let kind = frame.base();
    let end = to.min(now_ns());
    ensure!(
        !id.currency_from_feed() || vault.unit(id)?.is_some(),
        "the currency of {id} is not saved yet"
    );
    let (saved, damaged) = vault.read_undamaged(id, kind)?;
    ensure!(
        damaged.is_empty(),
        "a saved price file of {id} is damaged or gone"
    );
    let covered = vault.coverage(id, kind)?;
    let start = match frame.base_from(vault, id, None, Some(to))? {
        Some(from) => from,
        None => {
            let first = saved.first().map(|b| b.open_ts_ns);
            let first = first.into_iter().chain(covered.first().map(|r| r.0)).min();
            first
                .filter(|first| *first <= end)
                .unwrap_or(end - LOOKBACK_DAYS * DAY_NS)
        }
    };
    let pays = feed.has_dividends(id);
    let mut paid_known = vault.dividend_coverage(id, kind)?;
    let known = if pays {
        both(&covered, &paid_known)
    } else {
        covered
    };
    let mut all: BTreeMap<i64, Bar> = (saved.iter())
        .map(|b| (series_key(kind, b.open_ts_ns), b.clone()))
        .collect();
    let mut dividends = vault.dividends(id, kind, i64::MIN, i64::MAX)?;
    let (mut unofficial, mut failed, mut pages) = (None, None, 0);
    // The newest saved bar may have been saved while still forming, so it proves nothing.
    let settled = &saved[..saved.len().saturating_sub(1)];
    let closes = (settled.iter())
        .map(|b| (series_key(kind, b.open_ts_ns), b.close.as_decimal()))
        .collect();

    'gaps: for (gap_from, gap_to) in missing(&known, start, end) {
        // Reach into the saved bars on either side, so that the prices can be compared.
        let before = saved.first().is_some_and(|b| b.open_ts_ns < gap_from);
        let after = saved.last().is_some_and(|b| b.open_ts_ns > gap_to);
        let pad = overlap_ns(kind);
        let mut from = gap_from - if before { pad } else { 0 };
        let until = gap_to.saturating_add(if after { pad } else { 0 });
        while from <= until {
            let stop = page_end(feed, id, kind, from).min(until);
            pages += 1;
            ensure!(
                pages <= MOST_PAGES,
                "too many prices of {id} are not saved yet"
            );
            // The source no longer has those, and may still have the dividends of these days.
            ensure!(
                kind != SegmentKind::Bars1m || !pays || stop >= now_ns() - RECENT_MINUTES_NS,
                "minute prices or dividends of {id} from more than four weeks ago are not saved yet"
            );
            let mut page = match fetch_page(feed, id, kind, from, stop, report).await {
                Ok(page) => page,
                Err(error) => {
                    failed = Some(error);
                    break 'gaps;
                }
            };
            leave_out_idle(id, kind, &saved, &page.odd, &mut page.bars);
            let unit = vault.unit(id)?;
            let units = page.bars.iter().chain(&page.unofficial);
            let same_unit = units
                .map(|b| b.instrument.unit())
                .all(|u| unit.is_none() || u.is_none() || u == unit);
            ensure!(
                same_unit
                    && !rescaled(&closes, kind, &page.bars)
                    && !far_apart(&saved, &page.bars)
                    && (kind != SegmentKind::Bars1d || months_before(&saved, &page.bars).is_none()),
                "the saved prices of {id} are no longer those of the price source, for example after a split"
            );
            if pays {
                dividends.retain(|d| !(from..=stop).contains(&d.ex_ns));
                paid_known.push(settled_dividends(from, stop, &page));
                dividends.append(&mut page.dividends);
            }
            for mut bar in page.bars {
                if let Some(like) = saved.first() {
                    bar.instrument = like.instrument.clone();
                }
                all.insert(series_key(kind, bar.open_ts_ns), bar);
            }
            unofficial = page.unofficial.or(unofficial);
            from = stop + 1;
        }
    }

    let mut bars: Vec<Bar> = all.into_values().collect();
    bars.retain(|b| (start..=to).contains(&b.open_ts_ns) && has_ended(kind, b, now_ns()));
    leave_out_idle(id, kind, &[], &[], &mut bars);
    if let Some(mut bar) = unofficial.filter(|b| {
        let newest = bars.last().map(|b| series_key(kind, b.open_ts_ns));
        (start..=to).contains(&b.open_ts_ns) && newest < Some(series_key(kind, b.open_ts_ns))
    }) {
        report.note(Note::Unofficial { bar: &bar });
        if let Some(like) = bars.first() {
            bar.instrument = like.instrument.clone();
        }
        bars.push(bar);
    }
    let mut known = Known::of(frame, None, Some(to));
    if let Some(error) = failed {
        let Some(last) = bars.last() else {
            return Err(error).context("no prices are saved");
        };
        report.note(Note::Stale {
            id,
            last_ns: last.open_ts_ns,
            error: &error,
        });
        known = known.at_the_end_of(&bars);
    }
    let bars = frame.build(bars, known).map_err(|e| anyhow!(e))?;
    let (first, last) = (
        bars.first().map_or(i64::MAX, |b| b.open_ts_ns),
        bars.last().map_or(i64::MIN, |b| b.close_ts_ns),
    );
    dividends.retain(|d| (first..=last).contains(&d.ex_ns));
    dividends.sort_by_key(|d| d.ex_ns);
    paid_known.sort_unstable();
    let newest = bars.last().map_or(i64::MIN, |b| b.open_ts_ns);
    Ok(Looked {
        complete: missing(&paid_known, first, newest).is_empty(),
        bars,
        dividends,
    })
}
