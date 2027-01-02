//! `stockwise holdings returns`: what the imported trades earned after charges, next to the same money in a Nifty
//! 50 index fund. The arithmetic is in [`stockwise_engine::returns`]; this loads what it needs and words the result.

mod prices;
mod saved;
pub(super) mod show;

use super::OutputFormat;
use super::error::bail_invalid;
use super::history;
use super::holdings::trades::{Splits, Trade};
use super::holdings::{self, Broker};
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate};
use saved::Saved;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_engine::PriceList;
use stockwise_engine::returns::{
    Daily, DatedTrade, LeftOut, Returns, ShareHistory, measure, measure_daily, measure_period,
    plain_name, sold_out_before,
};
use stockwise_types::InstrumentId;
#[cfg(not(feature = "personal"))]
use stockwise_venues::YahooFeed;
#[cfg(feature = "personal")]
use stockwise_venues::{
    AMFI_ID, KeylessRouter, MISSING_WEEKDAYS_LABEL, last_expected_publish_date, missing_weekdays,
};
use stockwise_venues::{MarketFeed, VenueError};

/// The index fund that stands for the Nifty 50, because no free source of the index with dividends has terms that
/// clearly allow this use.
///
/// The fund keeps the dividends of its shares and invests them ("shall be accumulated and invested", scheme
/// information document of 30 November 2026), so they are in its price. Its costs were 0.04% a year on 24 December
/// 2026 and are in the price as well. Both from <https://mf.nipponindiaim.com>.
pub(super) const FUND: &str = "NIFTYBEES.NS";
pub(super) const FUND_NAME: &str = "Nippon India ETF Nifty 50 BeES";

/// Metadata for a mutual fund NAV line included in a returns report.
#[cfg(feature = "personal")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct NavSeriesInfo {
    pub(super) symbol: String,
    pub(super) series_kind: &'static str,
    pub(super) source: &'static str,
    pub(super) last_date: NaiveDate,
    pub(super) missing_weekdays: usize,
    pub(super) missing_label: &'static str,
    pub(super) trailing_lag_weekdays: usize,
}

/// The result and what it was made from.
pub(super) struct Report {
    pub(super) returns: Returns,
    /// The value on each day, when it was asked for.
    pub(super) daily: Option<Daily>,
    /// Counted CSV trades whose missing charges were estimated from [`Self::settings_list`].
    pub(super) csv_estimated: usize,
    /// The price list named in settings, when it was used for CSV trades.
    pub(super) settings_list: Option<PriceList>,
    /// What to know about the prices.
    pub(super) price_notes: Vec<String>,
    /// Daily NAV series metadata for any AMFI mutual funds in this report.
    #[cfg(feature = "personal")]
    pub(super) nav_series: Vec<NavSeriesInfo>,
    /// Whether some prices are missing that may be there the next time.
    pub(super) outage: bool,
}

/// The price list named in settings, or `None` when none was chosen.
pub(super) const fn named_price_list(list: PriceList) -> Option<PriceList> {
    match list {
        PriceList::Usual => None,
        PriceList::Zerodha | PriceList::Groww => Some(list),
    }
}

/// The day in India.
pub(super) fn today(now_ns: i64) -> NaiveDate {
    /// India is five and a half hours ahead of UTC, all year.
    const INDIA_NS: i64 = (5 * 60 + 30) * 60 * 1_000_000_000;
    DateTime::from_timestamp_nanos(now_ns + INDIA_NS).date_naive()
}

/// What is known of every traded share.
#[derive(Default)]
pub(super) struct Prices {
    pub(super) histories: BTreeMap<InstrumentId, ShareHistory>,
    splits: Splits,
    /// What to know about the prices of a symbol.
    pub(super) notes: Vec<(String, String)>,
    /// Shares without prices.
    pub(super) left_out: Vec<LeftOut>,
    /// Shares for which the source has no prices (as opposed to a transient outage).
    missing: BTreeSet<String>,
    /// Daily NAV series metadata for AMFI mutual funds loaded in this report.
    #[cfg(feature = "personal")]
    pub(super) nav_series: Vec<NavSeriesInfo>,
    /// The first failure that can be over the next time. A share that is gone is none.
    pub(super) outage: Option<VenueError>,
}

impl Prices {
    fn failed(&mut self, error: VenueError) {
        if !matches!(error, VenueError::NotFound(_) | VenueError::Unsupported(_)) {
            self.outage.get_or_insert(error);
        }
    }
}

/// Load what `trades` need. Those of a share without prices are taken out.
pub(super) async fn load_all(
    feed: &dyn MarketFeed,
    trades: &mut Vec<DatedTrade>,
    now_ns: i64,
) -> Prices {
    let mut from: BTreeMap<InstrumentId, NaiveDate> = BTreeMap::new();
    for trade in trades.iter() {
        let day = from.entry(trade.instrument.clone()).or_insert(trade.day);
        *day = trade.day.min(*day);
    }
    let mut out = Prices::default();
    for (id, day) in from {
        let share = plain_name(&id);
        match prices::load(feed, &id, day, now_ns).await {
            Ok(loaded) => {
                let odd = odd_note(&share, &loaded.odd);
                out.notes.extend(odd.map(|note| (share.clone(), note)));
                #[cfg(feature = "personal")]
                if id.is_amfi_fund() {
                    let dates: Vec<NaiveDate> = loaded.history.prices.keys().copied().collect();
                    let expected = last_expected_publish_date(now_ns / 1_000_000_000);
                    if let Some(cov) = missing_weekdays(&dates, expected) {
                        out.notes.push((
                            share.clone(),
                            format!(
                                "{id} is a daily NAV line (source: {AMFI_ID}, last date: {}, {}). Equity brokerage/STT estimates are skipped for mutual funds.",
                                cov.last_date,
                                cov.format_note()
                            ),
                        ));
                        out.nav_series.push(NavSeriesInfo {
                            symbol: id.to_string(),
                            series_kind: "nav_line",
                            source: AMFI_ID,
                            last_date: cov.last_date,
                            missing_weekdays: cov.missing_weekdays,
                            missing_label: MISSING_WEEKDAYS_LABEL,
                            trailing_lag_weekdays: cov.trailing_lag_weekdays,
                        });
                    }
                }
                out.histories.insert(id, loaded.history);
                out.splits.insert(share, Ok(loaded.splits));
            }
            Err(error) => {
                if matches!(error, VenueError::NotFound(_) | VenueError::Unsupported(_)) {
                    out.missing.insert(share.clone());
                }
                out.splits.insert(share.clone(), Err(error.to_string()));
                trades.retain(|t| t.instrument != id);
                out.left_out.push(LeftOut {
                    share,
                    why: format!("its prices could not be loaded: {error}"),
                });
                out.failed(error);
            }
        }
    }
    out
}

/// The prices of an index or of the fund that stands for it. A failure becomes a note.
pub(super) async fn load_index(
    feed: &dyn MarketFeed,
    symbol: &str,
    from: NaiveDate,
    now_ns: i64,
    prices: &mut Prices,
) -> Option<ShareHistory> {
    let id = symbol.parse().ok()?;
    match prices::load(feed, &id, from, now_ns).await {
        Ok(loaded) => {
            let odd = odd_note(symbol, &loaded.odd);
            prices
                .notes
                .extend(odd.map(|note| (symbol.to_string(), note)));
            Some(loaded.history)
        }
        Err(error) => {
            let note = format!(
                "No comparison with the index: the prices of {symbol} could not be loaded: {error}"
            );
            prices.notes.push((symbol.to_string(), note));
            prices.failed(error);
            None
        }
    }
}

/// Measure the trades saved in `folder` up to the end of `to`, or of the last day with a price.
/// `settings_charges` is used only for broker-neutral CSV trades that have no charges in the file.
pub(super) async fn report(
    feed: &dyn MarketFeed,
    folder: &Path,
    to: Option<NaiveDate>,
    now_ns: i64,
    settings_charges: Option<PriceList>,
) -> Result<Report> {
    measured(feed, folder, (None, to), now_ns, settings_charges, false).await
}

/// Measure the trades saved in `folder` from `from` (when given) up to the end of `to`, or of the last day with a
/// price.
#[cfg(test)]
pub(super) async fn report_period(
    feed: &dyn MarketFeed,
    folder: &Path,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    now_ns: i64,
    settings_charges: Option<PriceList>,
) -> Result<Report> {
    measured(feed, folder, (from, to), now_ns, settings_charges, false).await
}

/// [`report`] with the value on each day.
pub(super) async fn report_daily(
    feed: &dyn MarketFeed,
    folder: &Path,
    now_ns: i64,
    settings_charges: Option<PriceList>,
) -> Result<Report> {
    measured(feed, folder, (None, None), now_ns, settings_charges, true).await
}

/// Measure the trades saved in `folder` in a period, and on each of its days when `daily` asks for it.
async fn measured(
    feed: &dyn MarketFeed,
    folder: &Path,
    (from, to): (Option<NaiveDate>, Option<NaiveDate>),
    now_ns: i64,
    settings_charges: Option<PriceList>,
    daily: bool,
) -> Result<Report> {
    let settings_charges = settings_charges.and_then(named_price_list);
    let imported = holdings::saved_trades(folder)?;
    if imported.is_empty() {
        bail_invalid!(
            "no trades are saved. Import your broker's file with dated trades first: `stockwise holdings trades FILE --broker groww` (or `zerodha`, `csv`)"
        );
    }
    let mut saved = Saved::default();
    let mut csv_est_trades = Vec::new();
    for (broker, trades) in &imported {
        saved.next_broker();
        let list = broker.price_list().or(settings_charges);
        for trade in trades {
            let estimated = saved.add(trade, list).with_context(|| {
                let (name, folder) = (broker.name(), folder.display());
                format!("the saved trades of {name} in {folder} are damaged")
            })?;
            if *broker == Broker::Csv
                && estimated
                && let Ok(id) = trade.symbol.parse::<InstrumentId>()
            {
                csv_est_trades.push((id, trade.date));
            }
        }
    }
    let today = today(now_ns);
    if let Some(to) = to.filter(|to| *to > today) {
        bail_invalid!("{to} is in the future");
    }
    if let Some(from) = from.filter(|from| *from > today) {
        bail_invalid!("{from} is in the future");
    }
    let until = to.unwrap_or(today);
    if let Some(from) = from.filter(|from| *from > until) {
        bail_invalid!("`--from` ({from}) is after `--to` ({until})");
    }
    let first = saved.trades.iter().map(|t| t.day).min();
    if let Some(first) = first.filter(|first| *first > until) {
        bail_invalid!("your first saved trade is of {first}, after {until}");
    }
    saved.trades.retain(|t| t.day <= until);
    let mut left_out: Vec<LeftOut> = saved
        .left_out
        .into_iter()
        .filter(|(first, _)| *first <= until)
        .map(|(_, left)| left)
        .collect();
    let skip_missing: BTreeSet<String> = left_out.iter().map(|l| l.share.clone()).collect();

    let wanted = !saved.trades.is_empty();
    let mut prices = load_all(feed, &mut saved.trades, now_ns).await;
    let skip_missing: BTreeSet<String> = skip_missing.union(&prices.missing).cloned().collect();
    left_out.append(&mut prices.left_out);
    if prices.histories.is_empty()
        && wanted
        && let Some(error) = prices.outage.take()
    {
        return Err(error).context("the prices of your shares could not be loaded");
    }
    let fund = match first {
        Some(first) => load_index(feed, FUND, first, now_ns, &mut prices).await,
        None => None,
    };
    let Prices {
        histories,
        splits,
        notes,
        #[cfg(feature = "personal")]
        nav_series,
        outage,
        ..
    } = prices;
    let mut price_notes: Vec<String> = notes.into_iter().map(|(_, note)| note).collect();
    let mut differing_shares = BTreeSet::new();
    for (broker, trades) in &imported {
        match differing(folder, *broker, trades, &splits, today)? {
            Some(differing) => {
                saved.trades.retain(|t| {
                    let name = plain_name(&t.instrument);
                    differing.iter().all(|left| left.share != name)
                });
                differing_shares.extend(differing.iter().map(|left| left.share.clone()));
                left_out.extend(differing);
            }
            None => price_notes.push(format!(
                "Nobody checked whether trades are missing, because your {} holdings are not imported. \
                 `stockwise holdings import` does that.",
                broker.name()
            )),
        }
    }

    // A trade of today would be worth yesterday's close.
    let known = histories.values().chain(&fund);
    let last = known.filter_map(|h| h.prices.keys().next_back()).max();
    let as_of = to.or(last.copied()).unwrap_or(today);
    if let Some(from) = from.filter(|from| *from > as_of) {
        bail_invalid!("`--from` ({from}) is after the last day with a price ({as_of})");
    }
    if let Some(from) = from {
        // Only silence pre-measure exclusions when nothing was traded in the period and earlier trades net to zero.
        // Mismatches from `differing` stay visible because holdings prove the balance is uncertain.
        left_out.retain(|left| {
            differing_shares.contains(&left.share)
                || !skip_missing.contains(&left.share)
                || !is_sold_out_before(&imported, &left.share, from, as_of)
        });
    }
    let later = saved.trades.iter().filter(|t| t.day > as_of).count();
    if later > 0 {
        price_notes.push(format!(
            "{later} trade{} after {} {} not counted yet, because there is no closing price.",
            if later == 1 { "" } else { "s" },
            show::long_day(as_of),
            if later == 1 { "is" } else { "are" },
        ));
    }
    let mut days = None;
    let returns = match from {
        _ if daily => {
            let (returns, each) = measure_daily(
                &saved.trades,
                &histories,
                fund.as_ref(),
                left_out,
                from,
                as_of,
            )?;
            days = Some(each);
            returns
        }
        Some(from) => measure_period(
            &saved.trades,
            &histories,
            fund.as_ref(),
            left_out,
            from,
            as_of,
        )?,
        None => measure(&saved.trades, &histories, fund.as_ref(), left_out, as_of)?,
    };
    let counted: BTreeSet<&InstrumentId> = returns.shares.iter().map(|s| &s.instrument).collect();
    let csv_estimated = csv_est_trades
        .iter()
        .filter(|(id, day)| counted.contains(id) && *day <= returns.as_of)
        .filter(|(_, day)| from.is_none_or(|from| *day >= from))
        .count();
    Ok(Report {
        returns,
        daily: days,
        csv_estimated,
        settings_list: settings_charges.filter(|_| csv_estimated > 0),
        price_notes,
        #[cfg(feature = "personal")]
        nav_series,
        outage: outage.is_some(),
    })
}

/// Shares of which the imported holdings have another number than the trades make: then trades are missing. `None`
/// without imported holdings.
fn differing(
    folder: &Path,
    broker: Broker,
    trades: &[Trade],
    splits: &Splits,
    today: NaiveDate,
) -> Result<Option<Vec<LeftOut>>> {
    let Some(differences) = holdings::differences(folder, broker, trades, splits, today)? else {
        return Ok(None);
    };
    let left = differences.into_iter().filter_map(|d| {
        // Without prices it is left out already, and one that was only traded after the day of the report is not in it.
        let from_trades = d.from_trades?;
        let traded = trades.iter().any(|t| t.symbol == d.symbol);
        (!traded || splits.contains_key(&d.symbol)).then(|| LeftOut {
            why: format!(
                "there are {} in your holdings and {} by your trades, so trades are missing",
                d.in_holdings.normalize(),
                from_trades.normalize()
            ),
            share: d.symbol.chars().filter(|c| !c.is_control()).collect(),
        })
    });
    Ok(Some(left.collect()))
}

fn clean_share_name(symbol: &str) -> String {
    let name = symbol
        .parse::<InstrumentId>()
        .map_or_else(|_| symbol.to_string(), |id| plain_name(&id));
    name.chars().filter(|c| !c.is_control()).collect()
}

fn is_sold_out_before(
    imported: &[(Broker, Vec<Trade>)],
    share: &str,
    from: NaiveDate,
    as_of: NaiveDate,
) -> bool {
    let trades = imported
        .iter()
        .flat_map(|(_, trades)| trades)
        .filter(|t| t.date <= as_of && clean_share_name(&t.symbol) == share)
        .map(|t| (t.date, t.side, t.quantity));
    sold_out_before(trades, from)
}

/// Names days whose price was left out.
fn odd_note(share: &str, days: &[NaiveDate]) -> Option<String> {
    let first = days.first()?;
    let more = match days.len() - 1 {
        0 => String::new(),
        1 => " and 1 more day".into(),
        n => format!(" and {n} more days"),
    };
    Some(format!(
        "The price source has a price of {share} on {first}{more} that cannot be right. It is not used."
    ))
}

/// `stockwise holdings returns`.
pub(super) async fn run(
    folder: &Path,
    from: Option<&str>,
    to: Option<&str>,
    daily: bool,
    settings_charges: Option<PriceList>,
    format: OutputFormat,
) -> Result<()> {
    match (format, daily) {
        (OutputFormat::Csv, false) => bail_invalid!(
            "`holdings returns` has CSV only for `--daily`, the value on each day; use `--json`"
        ),
        (OutputFormat::Human, true) => {
            bail_invalid!("`--daily` is a long list for programs: add `--json` or `--csv`")
        }
        _ => {}
    }
    let from = match from.map(str::parse::<NaiveDate>) {
        None => None,
        Some(Ok(day)) => Some(day),
        Some(Err(_)) => bail_invalid!("`--from` needs a date such as 2026-04-01"),
    };
    let to = match to.map(str::parse::<NaiveDate>) {
        None => None,
        Some(Ok(day)) => Some(day),
        Some(Err(_)) => bail_invalid!("`--to` needs a date such as 2026-12-31"),
    };
    #[cfg(feature = "personal")]
    let feed = KeylessRouter::new().context("failed to initialize the price feeds")?;
    #[cfg(not(feature = "personal"))]
    let feed = YahooFeed::new().context("failed to initialize the price feed")?;
    let now_ns = history::now_ns();
    let report = measured(&feed, folder, (from, to), now_ns, settings_charges, daily).await?;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&show::json(&report))?),
        OutputFormat::Csv => print!("{}", show::csv(&report)),
        OutputFormat::Human => print!("{}", show::text(&report)),
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
