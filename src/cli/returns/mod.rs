//! `stockwise holdings returns`: what the imported trades earned after charges, next to the same money in a Nifty
//! 50 index fund. The arithmetic is in [`stockwise_engine::returns`]; this loads what it needs and words the result.

mod prices;
mod saved;
mod show;

use super::OutputFormat;
use super::error::bail_invalid;
use super::history;
use super::holdings::trades::{Splits, Trade};
use super::holdings::{self, Broker};
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate};
use saved::Saved;
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_engine::returns::{LeftOut, Returns, measure, plain_name};
use stockwise_types::InstrumentId;
use stockwise_venues::{MarketFeed, VenueError, YahooFeed};

/// The index fund that stands for the Nifty 50, because no free source of the index with dividends has terms that
/// clearly allow this use.
///
/// The fund keeps the dividends of its shares and invests them ("shall be accumulated and invested", scheme
/// information document of 30 November 2026), so they are in its price. Its costs were 0.04% a year on 24 December
/// 2026 and are in the price as well. Both from <https://mf.nipponindiaim.com>.
pub(super) const FUND: &str = "NIFTYBEES.NS";
pub(super) const FUND_NAME: &str = "Nippon India ETF Nifty 50 BeES";

/// The result and what it was made from.
pub(super) struct Report {
    pub(super) returns: Returns,
    /// What to know about the prices.
    pub(super) price_notes: Vec<String>,
}

/// Measure the trades saved in `folder` up to the end of `to`, or of the last day with a price.
pub(super) async fn report(
    feed: &dyn MarketFeed,
    folder: &Path,
    to: Option<NaiveDate>,
    now_ns: i64,
) -> Result<Report> {
    let imported = holdings::saved_trades(folder)?;
    if imported.is_empty() {
        bail_invalid!(
            "no trades are saved. Import your broker's file with dated trades first: `stockwise holdings trades FILE --broker groww`"
        );
    }
    let mut saved = Saved::default();
    for (broker, trades) in &imported {
        for trade in trades {
            saved.add(trade, broker.price_list()).with_context(|| {
                let (name, folder) = (broker.name(), folder.display());
                format!("the saved trades of {name} in {folder} are damaged")
            })?;
        }
    }
    /// India is five and a half hours ahead of UTC, all year.
    const INDIA_NS: i64 = (5 * 60 + 30) * 60 * 1_000_000_000;
    let today = DateTime::from_timestamp_nanos(now_ns + INDIA_NS).date_naive();
    if let Some(to) = to.filter(|to| *to > today) {
        bail_invalid!("{to} is in the future");
    }
    let until = to.unwrap_or(today);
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

    let mut from: BTreeMap<InstrumentId, NaiveDate> = BTreeMap::new();
    for trade in &saved.trades {
        let day = from.entry(trade.instrument.clone()).or_insert(trade.day);
        *day = trade.day.min(*day);
    }
    let mut histories = BTreeMap::new();
    let mut splits = Splits::new();
    let mut price_notes = Vec::new();
    let mut failed = None;
    let wanted = from.len();
    for (id, day) in from {
        let share = plain_name(&id);
        match prices::load(feed, &id, day, now_ns).await {
            Ok(loaded) => {
                price_notes.extend(odd_note(&share, &loaded.odd));
                histories.insert(id, loaded.history);
                splits.insert(share, Ok(loaded.splits));
            }
            Err(error) => {
                splits.insert(share.clone(), Err(error.to_string()));
                saved.trades.retain(|t| t.instrument != id);
                left_out.push(LeftOut {
                    share,
                    why: format!("its prices could not be loaded: {error}"),
                });
                failed.get_or_insert(error);
            }
        }
    }
    // A share that is gone is named below. Without a connection there is nothing to say.
    let gone = |e: &VenueError| matches!(e, VenueError::NotFound(_) | VenueError::Unsupported(_));
    if let Some(error) = failed.filter(|e| histories.is_empty() && wanted > 0 && !gone(e)) {
        return Err(error).context("no prices of your shares could be loaded");
    }

    let fund = match (first, FUND.parse::<InstrumentId>()) {
        (Some(first), Ok(id)) => match prices::load(feed, &id, first, now_ns).await {
            Ok(loaded) => {
                price_notes.extend(odd_note(FUND, &loaded.odd));
                Some(loaded.history)
            }
            Err(error) => {
                price_notes.push(format!(
                    "No comparison with the index: the prices of {FUND} could not be loaded: {error}"
                ));
                None
            }
        },
        _ => None,
    };
    for (broker, trades) in &imported {
        match differing(folder, *broker, trades, &splits, today)? {
            Some(differing) => {
                saved.trades.retain(|t| {
                    let name = plain_name(&t.instrument);
                    differing.iter().all(|left| left.share != name)
                });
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
    let later = saved.trades.iter().filter(|t| t.day > as_of).count();
    if later > 0 {
        price_notes.push(format!(
            "{later} trade{} after {} {} not counted yet, because there is no closing price.",
            if later == 1 { "" } else { "s" },
            show::long_day(as_of),
            if later == 1 { "is" } else { "are" },
        ));
    }
    let returns = measure(&saved.trades, &histories, fund.as_ref(), left_out, as_of)?;
    Ok(Report {
        returns,
        price_notes,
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
pub(super) async fn run(folder: &Path, to: Option<&str>, format: OutputFormat) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`holdings returns` has no CSV output; use `--json`");
    }
    let to = match to.map(str::parse::<NaiveDate>) {
        None => None,
        Some(Ok(day)) => Some(day),
        Some(Err(_)) => bail_invalid!("`--to` needs a date such as 2026-12-31"),
    };
    let feed = YahooFeed::new().context("failed to initialize the price feed")?;
    let report = report(&feed, folder, to, history::now_ns()).await?;
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&show::json(&report))?);
    } else {
        print!("{}", show::text(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
