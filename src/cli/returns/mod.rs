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
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_engine::returns::{DatedTrade, LeftOut, Returns, ShareHistory, measure, plain_name};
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
    /// Whether some prices are missing that may be there the next time.
    pub(super) outage: bool,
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
                out.histories.insert(id, loaded.history);
                out.splits.insert(share, Ok(loaded.splits));
            }
            Err(error) => {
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
pub(super) async fn report(
    feed: &dyn MarketFeed,
    folder: &Path,
    to: Option<NaiveDate>,
    now_ns: i64,
) -> Result<Report> {
    let imported = holdings::saved_trades(folder)?;
    if imported.is_empty() {
        bail_invalid!(
            "no trades are saved. Import your broker's file with dated trades first: `stockwise holdings trades FILE --broker groww` (or `zerodha`)"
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
    let today = today(now_ns);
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

    let wanted = !saved.trades.is_empty();
    let mut prices = load_all(feed, &mut saved.trades, now_ns).await;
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
        outage,
        ..
    } = prices;
    let mut price_notes: Vec<String> = notes.into_iter().map(|(_, note)| note).collect();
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
pub(super) mod tests;
