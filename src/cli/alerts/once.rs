//! `alert check`: judge every `[[alerts]]` once and end, so that the computer can start it on a schedule.
//!
//! The conditions are those of `watch --stream`. How each alert stood is kept in a small file, and so is
//! a message until its target has taken it.

use super::triggers::{self, Data};
use super::{Alert, Courier, Event, Rule, Track, told, utc};
use crate::cli::config::AlertSpec;
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape, paper, symbols};
use anyhow::{Context, Result, anyhow, bail};
use chrono::SecondsFormat;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use stockwise_engine::{AlertNotes, AlertState};
use stockwise_types::{InstrumentId, Price, SessionState, Tick};
use stockwise_venues::{MarketFeed, VenueError};

/// A target that refused this many messages gets the others at the next start.
const MOST_REFUSED: usize = 3;

/// Where the notes are.
pub(in crate::cli) fn notes_path() -> PathBuf {
    paper::db_path().with_file_name("alerts.db")
}

/// What a check found out about one alert.
#[derive(Debug)]
enum Found {
    Fired(Box<Event>),
    /// Found before, and not clearly false since.
    StillTrue,
    NotReached,
    /// The first price of a `crosses`.
    Noted,
    /// A percent change counts in regular hours only.
    Waiting,
    /// It needs a stream.
    LeftOut(&'static str),
    /// Nothing is known, which is not the same as "not reached".
    NotChecked(String),
}

impl Found {
    const fn key(&self) -> &'static str {
        match self {
            Self::Fired(_) => "fired",
            Self::StillTrue => "still_true",
            Self::NotReached => "not_reached",
            Self::Noted => "noted",
            Self::Waiting => "waiting",
            Self::LeftOut(_) => "left_out",
            Self::NotChecked(_) => "not_checked",
        }
    }
}

struct Row {
    alert: Alert,
    /// Its name in the notes.
    key: String,
    /// The price it was judged on and its time.
    seen: Option<(Decimal, i64)>,
    found: Found,
}

/// What became of the messages.
#[derive(Debug, Default)]
struct Sent {
    /// The target and the message.
    sent: Vec<(&'static str, String)>,
    /// The target and why it did not take a message.
    failed: Vec<(&'static str, String)>,
}

/// What an alert is judged on, loaded before the notes are locked.
enum Input {
    Quote(Box<Tick>, Option<Price>),
    Bars(Data),
    LeftOut(&'static str),
    Failed(String),
}

/// Execute `stockwise alert check`.
pub(super) async fn run(
    feed: &dyn MarketFeed,
    specs: &[AlertSpec],
    webhook: Option<String>,
    dry_run: bool,
    format: OutputFormat,
) -> Result<()> {
    let clock = || chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let (rows, failure) = check(feed, specs, &notes_path(), dry_run, &clock).await?;
    let sent = if dry_run {
        Ok(Sent::default())
    } else {
        send(&notes_path(), &rows, &Courier::new(webhook), &clock).await
    };
    let nothing = Sent::default();
    let text = shown(&rows, sent.as_ref().unwrap_or(&nothing), dry_run, format)?;
    print!("{text}");
    finish(&rows, &sent?, failure)
}

/// Name each condition for the notes. The same condition twice is two alerts.
fn keys(alerts: &[Alert]) -> Vec<String> {
    let mut times = BTreeMap::new();
    let key = |alert: &Alert| {
        let spaced = alert.when.replace('>', " > ").replace('<', " < ");
        let words: Vec<&str> = spaced.split_whitespace().skip(1).collect();
        let condition = words.join(" ").to_lowercase();
        let key = format!("{} {condition}", alert.id.canonical());
        let n = times.entry(key.clone()).or_insert(0);
        *n += 1;
        if *n == 1 { key } else { format!("{key} #{n}") }
    };
    alerts.iter().map(key).collect()
}

/// Judge every alert of `specs`, and keep how it stands and what is to be told. Also returns why the first
/// price is missing that a source did not give.
async fn check(
    feed: &dyn MarketFeed,
    specs: &[AlertSpec],
    path: &Path,
    dry_run: bool,
    clock: &(dyn Fn() -> i64 + Sync),
) -> Result<(Vec<Row>, Option<VenueError>)> {
    if specs.is_empty() {
        bail_invalid!(
            "your settings have no `[[alerts]]`. Write one into stockwise.toml, such as `when = \"AAPL > 350\"`"
        );
    }
    let alerts: Vec<Alert> = specs.iter().map(Alert::read).collect::<Result<_>>()?;
    let failed = || format!("the notes about your alerts at {}", path.display());
    // Before anything is downloaded.
    let notes = if dry_run {
        AlertNotes::open_existing(path)
    } else {
        AlertNotes::open(path).map(Some)
    }
    .with_context(|| format!("failed to open {}", failed()))?;

    let mut failure = None;
    let inputs = load(feed, &alerts, &mut failure).await;
    let now_ns = clock();
    // From here on another check waits, so that both do not find the same.
    let open = notes.as_ref().map(AlertNotes::check).transpose();
    let open = open.with_context(|| format!("failed to read {}", failed()))?;
    let written = || format!("failed to write {}, so nothing was sent", failed());
    let mut rows = Vec::with_capacity(alerts.len());
    let keys = keys(&alerts);
    for ((mut alert, key), input) in alerts.into_iter().zip(keys).zip(inputs) {
        alert.once = true;
        let state = match &open {
            Some(open) => open.state(&key).with_context(written)?,
            None => None,
        };
        if let Some(state) = state {
            alert.track = Track {
                seen: true,
                armed: state.armed,
                above: state.above,
            };
            // A time from the future would hold back every later price.
            alert.last_ts = state.price_ns.min(now_ns);
        }
        let (seen, found) = judge(&mut alert, input, now_ns);
        if let Some(open) = open.as_ref().filter(|_| !dry_run) {
            if alert.track.seen {
                let state = AlertState {
                    armed: alert.track.armed,
                    above: alert.track.above,
                    price_ns: alert.last_ts,
                };
                open.note(&key, state).with_context(written)?;
            }
            if let Found::Fired(event) = &found {
                let targets: BTreeSet<&str> = event.targets.iter().map(|t| t.name()).collect();
                for target in targets {
                    open.queue(&key, target, &event.json.to_string(), now_ns)
                        .with_context(written)?;
                }
            }
        }
        rows.push(Row {
            alert,
            key,
            seen,
            found,
        });
    }
    if let Some(open) = open.filter(|_| !dry_run) {
        open.save().with_context(written)?;
    }
    Ok((rows, failure))
}

/// What each alert needs. Every share is asked for once.
async fn load(
    feed: &dyn MarketFeed,
    alerts: &[Alert],
    failure: &mut Option<VenueError>,
) -> Vec<Input> {
    let mut quotes: BTreeMap<InstrumentId, Result<(Tick, Option<Price>), String>> = BTreeMap::new();
    let mut told = BTreeSet::new();
    let mut inputs = Vec::with_capacity(alerts.len());
    for alert in alerts {
        let mut explain = |err: VenueError| {
            let why = symbols::plain_error(&alert.id, &err);
            failure.get_or_insert(err);
            why
        };
        inputs.push(match (&alert.indicator, alert.rule) {
            (Some(indicator), _) => {
                match triggers::bars(feed, &alert.id, indicator, &mut told).await {
                    Ok(bars) if bars.is_empty() => Input::Failed(format!(
                        "there are no finished bars of {}",
                        alert.id.symbol()
                    )),
                    Ok(bars) => Input::Bars(Data::Bars(bars)),
                    Err(err) => Input::Failed(explain(err)),
                }
            }
            (None, Rule::Spread(..)) => Input::LeftOut("the spread"),
            (None, Rule::Imbalance(..)) => Input::LeftOut("the order book"),
            (None, _) => {
                if !quotes.contains_key(&alert.id) {
                    let quote = feed.fetch_quote_with_prev_close(&alert.id).await;
                    quotes.insert(alert.id.clone(), quote.map_err(explain));
                }
                match &quotes[&alert.id] {
                    Ok((tick, prev)) => Input::Quote(Box::new(tick.clone()), *prev),
                    Err(why) => Input::Failed(why.clone()),
                }
            }
        });
    }
    inputs
}

/// The price that `alert` was judged on with its time, and what was found.
fn judge(alert: &mut Alert, input: Input, now_ns: i64) -> (Option<(Decimal, i64)>, Found) {
    let was_seen = alert.track.seen;
    let (seen, event) = match input {
        Input::LeftOut(what) => return (None, Found::LeftOut(what)),
        Input::Failed(why) => return (None, Found::NotChecked(why)),
        Input::Quote(tick, prev) => {
            let seen = Some((tick.last.as_decimal(), tick.ts_ns));
            if let Rule::Change(_) = alert.rule {
                let found = if tick.session != SessionState::Regular {
                    Some(Found::Waiting)
                } else if prev.is_none() {
                    let why = format!("there is no previous close of {}", alert.id.symbol());
                    Some(Found::NotChecked(why))
                } else {
                    None
                };
                if let Some(found) = found {
                    return (seen, found);
                }
            }
            let event = alert.check(&tick, prev.map(|prev| (prev, tick.ts_ns)), now_ns);
            (seen, event)
        }
        Input::Bars(data) => {
            let last = match &data {
                Data::Bars(bars) => bars.last(),
                _ => None,
            };
            let seen = last.map(|bar| (bar.close.as_decimal(), bar.close_ts_ns));
            (seen, alert.check_data(&data))
        }
    };
    let found = match event {
        Some(event) => Found::Fired(Box::new(event)),
        None if alert.problem.is_some() => {
            Found::NotChecked(alert.problem.take().unwrap_or_default())
        }
        None if matches!(alert.rule, Rule::Crosses(_)) => {
            if was_seen {
                Found::NotReached
            } else {
                Found::Noted
            }
        }
        None if alert.track.armed => Found::NotReached,
        None => Found::StillTrue,
    };
    (seen, found)
}

/// Send what `rows` queued, and what did not go out before.
async fn send(
    path: &Path,
    rows: &[Row],
    courier: &Courier,
    clock: &(dyn Fn() -> i64 + Sync),
) -> Result<Sent> {
    let failed = || format!("failed to note at {} who was told", path.display());
    let notes = AlertNotes::open(path).with_context(failed)?;
    let mut out = Sent::default();
    let mut wanted: BTreeMap<&str, (super::Target, Vec<String>)> = BTreeMap::new();
    for row in rows {
        for target in &row.alert.targets {
            let (_, keys) = wanted.entry(target.name()).or_insert((*target, Vec::new()));
            keys.push(row.key.clone());
        }
    }
    for (name, (target, keys)) in &wanted {
        let (mut after, mut refused) = (0, 0);
        while refused < MOST_REFUSED
            && let Some(queued) = notes
                .claim(name, keys, after, clock())
                .with_context(failed)?
        {
            after = queued.id;
            let event: Value = serde_json::from_str(&queued.event).with_context(failed)?;
            let mut notice = told(&event);
            // An older message says when it happened.
            let at = Duration::from_nanos(u64::try_from(queued.queued_ns).unwrap_or(0));
            notice.at = UNIX_EPOCH + at;
            let message = notice.message.clone();
            // The same for a second try, so that a webhook can leave out a repeat.
            let id = format!("alert-{}-{}", queued.queued_ns, queued.id);
            let taken = courier.send(*target, notice, &id).await;
            notes
                .settle(queued.id, taken.is_ok().then(clock))
                .with_context(failed)?;
            match taken {
                Ok(()) => out.sent.push((target.name(), message)),
                Err(why) => {
                    refused += 1;
                    out.failed.push((target.name(), why));
                }
            }
        }
    }
    out.failed.dedup();
    Ok(out)
}

/// The words for a person about `row`.
fn words(row: &Row) -> String {
    let seen = row.seen.map_or_else(String::new, |(price, ts_ns)| {
        // Yahoo gives the prices of bars with digits that nobody traded at.
        let price = if price >= Decimal::ONE {
            price.round_dp(4)
        } else {
            price
        }
        .normalize();
        format!("{price} at {} UTC", utc(ts_ns).format("%Y-%m-%d %H:%M"))
    });
    match &row.found {
        Found::Fired(event) => event.message.clone(),
        Found::StillTrue => format!("found before, and not clearly false since ({seen})"),
        Found::NotReached if matches!(row.alert.rule, Rule::Crosses(_)) => {
            format!("not crossed since the last check ({seen})")
        }
        Found::NotReached => format!("not reached ({seen})"),
        Found::Noted => {
            format!("first check, which only takes note of the price ({seen})")
        }
        Found::Waiting => format!("waits for regular trading hours ({seen})"),
        Found::LeftOut(what) => {
            format!("left out: {what} needs a stream, see `watch --stream`")
        }
        Found::NotChecked(why) => format!("NOT CHECKED: {why}"),
    }
}

fn shown(rows: &[Row], sent: &Sent, dry_run: bool, format: OutputFormat) -> Result<String> {
    let time = |ts_ns| utc(ts_ns).to_rfc3339_opts(SecondsFormat::Secs, true);
    let targets = |row: &Row| -> Vec<&str> { row.alert.targets.iter().map(|t| t.name()).collect() };
    Ok(match format {
        OutputFormat::Json => {
            let alert = |row: &Row| {
                json!({
                    "condition": row.alert.when,
                    "symbol": row.alert.id.to_string(),
                    "result": row.found.key(),
                    "price": row.seen.map(|(price, _)| price.to_string()),
                    "time": row.seen.map(|(_, ts_ns)| time(ts_ns)),
                    "text": words(row),
                    "notify": targets(row),
                })
            };
            let list = |all: &[(&str, String)], name: &str| -> Vec<Value> {
                let one = |(target, text): &(&str, String)| json!({ "target": target, name: text });
                all.iter().map(one).collect()
            };
            let out = json!({
                "dry_run": dry_run,
                "alerts": rows.iter().map(alert).collect::<Vec<_>>(),
                "sent": list(&sent.sent, "message"),
                "not_sent": list(&sent.failed, "reason"),
            });
            serde_json::to_string_pretty(&out)? + "\n"
        }
        OutputFormat::Csv => {
            let mut out = String::from("condition,symbol,result,price,time,text\n");
            for row in rows {
                let (price, at) = row.seen.map_or_else(Default::default, |(price, ts_ns)| {
                    (price.to_string(), time(ts_ns))
                });
                let fields = [
                    csv_escape(&row.alert.when),
                    csv_escape(&row.alert.id.to_string()),
                    row.found.key().to_string(),
                    price,
                    at,
                    csv_escape(&words(row)),
                ];
                out.push_str(&(fields.join(",") + "\n"));
            }
            out
        }
        OutputFormat::Human => {
            let width = rows.iter().map(|row| row.alert.when.chars().count()).max();
            let width = width.unwrap_or(0);
            let mut out = String::new();
            for row in rows {
                out.push_str(&format!("{:<width$}  {}\n", row.alert.when, words(row)));
                if let Found::Fired(_) = &row.found {
                    let targets = targets(row);
                    if targets.is_empty() {
                        out.push_str("  no message: this alert has no `notify`\n");
                    } else if dry_run {
                        out.push_str(&format!("  would be sent to {}\n", targets.join(", ")));
                    }
                }
            }
            for (target, message) in &sent.sent {
                out.push_str(&format!("sent to {target}: {message}\n"));
            }
            if dry_run {
                out.push_str("Dry run: nothing was sent, and nothing was saved.\n");
            }
            out
        }
    })
}

/// Fail when something is not known or not told, so that a scheduler sees it.
fn finish(rows: &[Row], sent: &Sent, failure: Option<VenueError>) -> Result<()> {
    let unknown: Vec<String> = rows
        .iter()
        .filter_map(|row| match &row.found {
            Found::NotChecked(why) => Some(format!("`{}`: {why}", row.alert.when)),
            _ => None,
        })
        .collect();
    let mut problems = Vec::new();
    if !unknown.is_empty() {
        problems.push(format!(
            "{} of {} alerts could not be checked ({})",
            unknown.len(),
            rows.len(),
            unknown.join("; ")
        ));
    }
    if !sent.failed.is_empty() {
        let why = sent
            .failed
            .iter()
            .map(|(target, why)| format!("{target}: {why}"));
        problems.push(format!(
            "a message did not go out ({}), and the next check sends it",
            why.collect::<Vec<_>>().join("; ")
        ));
    }
    if problems.is_empty() {
        return Ok(());
    }
    let problems = problems.join(". Also, ");
    match failure {
        Some(err) => Err(anyhow!(err).context(problems)),
        None => bail!(problems),
    }
}

#[cfg(test)]
mod tests;
