//! `run --status`: whether each paper strategy is still alive. It reads the paper account and the files that
//! `run` keeps beside it, asks for prices without saving them, and changes nothing.

use super::account::{self, Account};
use super::error::{CliError, bail_invalid};
use super::exchange_time::local_date;
use super::monthly::strategy_of;
use super::orders::price_terms;
use super::pause::Pauses;
use super::run_log::{self, Past};
use super::{OutputFormat, history, paper, run_days};
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, SecondsFormat};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_bus::holidays::{
    DayStatus, ExtraDays, closed_holiday, day_status, list_ended_notes, session_window_ns,
};
use stockwise_bus::hours;
use stockwise_engine::returns::plain_name;
use stockwise_engine::{DEFAULT_ORDER_QTY, OpenOrder, PaperBackplane, resolve_strategy_spec};
use stockwise_types::{Bar, InstrumentId, Qty, SessionState, Side};
use stockwise_vault::SegmentKind;
use stockwise_venues::history::leave_out_idle;
use stockwise_venues::{KeylessRouter, MarketFeed, VenueError};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 1_440 * MINUTE_NS;
/// `run` notes every ten minutes that it is on. After two missing notes it is not.
const SILENT_NS: i64 = 25 * MINUTE_NS;
/// Prices from so long before the first start: enough to know an Indian day without trading by the ones
/// before it, and the last day before a start after some holidays.
const LEAD_NS: i64 = 40 * DAY_NS;
/// How many missed days the text names.
const SHOWN: usize = 10;

/// The whole answer, as `--json` prints it.
#[derive(Debug, Serialize)]
struct Status {
    as_of: String,
    /// Whether one of the strategies is behind. `None` when there is none, or when it is not known.
    behind: Option<bool>,
    strategies: Vec<State>,
    notes: Vec<String>,
}

/// One strategy with the shares it was last started with.
#[derive(Debug, Serialize)]
struct State {
    /// The paper account, once there are several.
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    strategy: String,
    symbols: Vec<String>,
    resolution: String,
    /// `once`, or `stays_on`.
    mode: &'static str,
    last_started_at: String,
    last_seen_at: String,
    on_now: bool,
    /// A later start traded some of its shares, and not all.
    replaced: bool,
    behind: Option<bool>,
    why_not_known: Option<String>,
    /// Since when the user has paused it: it buys nothing and still sells.
    paused_since: Option<String>,
    last_decided_day: Option<NaiveDate>,
    missed_days: Vec<NaiveDate>,
    /// Until then `run --once` can still decide on the newest finished day.
    start_before: Option<String>,
    shares: Vec<Share>,
    waiting_orders: Vec<Waiting>,
    #[serde(skip)]
    paused_ns: Option<i64>,
    #[serde(skip)]
    started_ns: i64,
    #[serde(skip)]
    seen_ns: i64,
    #[serde(skip)]
    stopped: bool,
}

#[derive(Debug, Clone, Serialize)]
struct Share {
    symbol: String,
    last_decided_day: Option<NaiveDate>,
    newest_finished_day: Option<NaiveDate>,
    behind: Option<bool>,
    why_not_known: Option<String>,
    missed_days: Vec<NaiveDate>,
    #[serde(skip)]
    name: String,
    #[serde(skip)]
    start_before_ns: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct Waiting {
    id: String,
    symbol: String,
    side: &'static str,
    qty: Decimal,
    terms: String,
    placed_at: String,
}

/// The days of a share that its market has finished, as far as its prices say.
#[derive(Debug, Clone, Default)]
struct Finished {
    /// With the time from which `run` can decide on them.
    days: BTreeMap<NaiveDate, i64>,
    /// Why there may be a newer one.
    doubt: Option<String>,
    /// A listed holiday with a regular price after the newest of these days: its market opened.
    opened: Option<NaiveDate>,
}

/// What is on the disk.
struct Found {
    /// The oldest first, only those that used this account.
    starts: Vec<Past>,
    days: BTreeMap<String, run_days::Saved>,
    waiting: Vec<OpenOrder>,
    /// Since when each strategy is paused.
    paused: BTreeMap<String, i64>,
    notes: Vec<String>,
}

/// Starts of one strategy with the same shares.
struct Group<'a> {
    newest: &'a Past,
    shares: BTreeSet<InstrumentId>,
    replaced: bool,
}

impl Group<'_> {
    /// `share` as it was typed. A calendar knows `NASDAQ:AAPL`, whose one name is `AUTO:AAPL`.
    fn typed(&self, share: &InstrumentId) -> InstrumentId {
        let symbols = self.newest.settings.symbols.iter();
        let mut ids = symbols.filter_map(|s| s.parse::<InstrumentId>().ok());
        ids.find(|id| id.canonical() == *share)
            .unwrap_or_else(|| share.clone())
    }
}

fn time(ns: i64) -> String {
    DateTime::from_timestamp_nanos(ns).to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn minute(ns: i64) -> String {
    let time = DateTime::from_timestamp_nanos(ns);
    time.format("%Y-%m-%d %H:%M UTC").to_string()
}

pub(super) fn is_on(past: &Past, now_ns: i64) -> bool {
    past.stopped_ns.is_none() && now_ns - past.last_ns <= SILENT_NS
}

/// Its shares, each under the one name of its listing.
fn shares_of(past: &Past) -> BTreeSet<InstrumentId> {
    let symbols = past.settings.symbols.iter();
    let ids = symbols.filter_map(|s| s.parse::<InstrumentId>().ok());
    ids.map(|id| id.canonical()).collect()
}

impl Found {
    fn read(account: &Path) -> Result<Self> {
        // The account last. `run` writes there first, so it has all that the files name.
        let mut starts = run_log::read_all(&run_log::dir_beside(account))?;
        let mut notes = Vec::new();
        let dir = run_days::dir_beside(account);
        let names: BTreeSet<String> = starts.iter().map(|p| p.settings.name.clone()).collect();
        let (mut days, mut paused) = (BTreeMap::new(), BTreeMap::new());
        let pauses = Pauses::beside(account);
        for name in names {
            match pauses.of(&name) {
                Ok(own) => {
                    let now = own.last().filter(|pause| pause.to_ns.is_none());
                    paused.extend(now.map(|pause| (name.clone(), pause.from_ns)));
                }
                Err(e) => {
                    let why = format!("{e:#}. Until it can, no strategy buys anything");
                    if !notes.contains(&why) {
                        notes.push(why);
                    }
                }
            }
            match run_days::look(&dir, &name) {
                Ok(saved) => {
                    days.insert(name, saved);
                }
                Err(e) => notes.push(format!("{e:#}")),
            }
        }
        let paper = PaperBackplane::look(account)
            .with_context(|| format!("failed to read paper ledger at {}", account.display()))?;
        let (mut booked, mut waiting) = (BTreeSet::new(), Vec::new());
        if let Some(paper) = &paper {
            let fills = paper.recent_fills(i64::MAX as usize)?;
            booked.extend(fills.into_iter().map(|f| f.client_order_id));
            waiting = paper.open_orders()?;
        }
        // Removing the account is how a user starts again. What came before that is of another one.
        let lost = |p: &Past| {
            let mut ids = p.filled.iter().chain(&p.settings.last_fill);
            paper.is_none() || ids.any(|id| !booked.contains(id))
        };
        if let Some(last) = starts.iter().rposition(lost) {
            starts.drain(..=last);
            notes.push(format!(
                "{} earlier start(s) of `run` are left out: their paper account was removed or replaced",
                last + 1
            ));
        }
        Ok(Self {
            starts,
            days,
            waiting,
            paused,
            notes,
        })
    }

    /// The strategies, the one started last first. A start with more shares takes the place of an earlier one.
    /// One that left out some of them does not: nobody may be deciding on those any more.
    fn groups(&self, now_ns: i64) -> Vec<Group<'_>> {
        let mut groups: Vec<Group<'_>> = Vec::new();
        for past in self.starts.iter().rev() {
            let shares = shares_of(past);
            let mut same = groups.iter().filter(|g| {
                let (a, b) = (&g.newest.settings, &past.settings);
                a.name == b.name && a.resolution == b.resolution
            });
            if same.clone().any(|g| shares.is_subset(&g.shares)) {
                continue;
            }
            let replaced =
                !is_on(past, now_ns) && same.any(|g| !g.replaced && !g.shares.is_disjoint(&shares));
            groups.push(Group {
                newest: past,
                shares,
                replaced,
            });
        }
        groups
    }

    /// The starts that traded `share` as `newest` does, the oldest first.
    fn with<'a>(
        &'a self,
        newest: &'a Past,
        share: &'a InstrumentId,
    ) -> impl Iterator<Item = &'a Past> {
        self.starts.iter().filter(move |p| {
            p.settings.name == newest.settings.name
                && p.settings.resolution == newest.settings.resolution
                && shares_of(p).contains(share)
        })
    }
}

/// Day and end of the newest session that should be over, skipping known holidays.
fn newest_session(id: &InstrumentId, now_ns: i64, extra: &ExtraDays) -> Option<(NaiveDate, i64)> {
    let today = i64::from(local_date(id, now_ns).to_epoch_days());
    (0..14).find_map(|back| {
        let (day, _, end) = session(id, today - back, extra, false)?;
        (end <= now_ns).then_some((day, end))
    })
}

/// Day, open and end of a day counted from 1970-01-01. It ends when `run` can decide on it, in India some time
/// after normal trading. `None` on a known holiday (unless a regular price proved it open), on a weekend
/// without a listed special session, or when the hours are not known.
fn session(
    id: &InstrumentId,
    day: i64,
    extra: &ExtraDays,
    opened: bool,
) -> Option<(NaiveDate, i64, i64)> {
    let date = NaiveDate::from_epoch_days(i32::try_from(day).ok()?)?;
    if id.is_crypto_pair() {
        return Some((date, day * DAY_NS, (day + 1) * DAY_NS));
    }
    let (open, close) = match day_status(id, date, extra) {
        DayStatus::SpecialSession { .. } => match session_window_ns(id, date, extra) {
            Some(window) => (window.start, window.end),
            None => {
                let regular = hours::session_ns(id, day)?;
                (regular.start, regular.end)
            }
        },
        DayStatus::Holiday { .. } if !opened => return None,
        DayStatus::Weekend => return None,
        DayStatus::Regular | DayStatus::Holiday { .. } => {
            let regular = hours::session_ns(id, day)?;
            (regular.start, regular.end)
        }
    };
    let end_ns = hours::close_final_ns(id, open, close);
    Some((date, open, end_ns))
}

/// The open of the first expected session after `day`, skipping known holidays but `opened`.
fn open_after(
    id: &InstrumentId,
    day: NaiveDate,
    extra: &ExtraDays,
    opened: Option<NaiveDate>,
) -> Option<i64> {
    let day = i64::from(day.to_epoch_days());
    let opened = opened.map(|day| i64::from(day.to_epoch_days()));
    (day + 1..day + 14).find_map(|day| Some(session(id, day, extra, opened == Some(day))?.1))
}

/// Which days of `id` are over. Known holidays are skipped unless a regular price exists for them;
/// a price always wins over the list. Without a closing price of the day that should be the newest,
/// the last quote says whether its market opened.
async fn finished(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    from_ns: i64,
    now_ns: i64,
    extra: &ExtraDays,
) -> Result<Finished, VenueError> {
    let answer = feed.fetch_history(id, "1d", from_ns, now_ns).await?;
    let mut bars = answer.bars;
    bars.extend(answer.unofficial);
    let day = |b: &Bar| {
        let end_ns = hours::close_final_ns(id, b.open_ts_ns, b.close_ts_ns);
        (local_date(id, b.open_ts_ns), end_ns)
    };
    let listed: BTreeSet<NaiveDate> = bars.iter().map(|b| day(b).0).collect();
    leave_out_idle(id, SegmentKind::Bars1d, &[], &answer.odd, &mut bars);
    let mut days: BTreeMap<NaiveDate, i64> = bars.iter().map(day).collect();
    let mut doubt = None;
    let mut opened = None;
    if let Some((newest, _)) = newest_session(id, now_ns, extra) {
        let lacks =
            !listed.contains(&newest) && days.keys().next_back().is_none_or(|d| *d < newest);
        // A listed holiday since then whose market can have opened after all: a regular price wins over the list.
        let today = i64::from(local_date(id, now_ns).to_epoch_days());
        let held = |date: NaiveDate| {
            closed_holiday(id, date, extra)?;
            let day = i64::from(date.to_epoch_days());
            let (_, open, end) = session(id, day, extra, true)?;
            (date > newest && open <= now_ns && !listed.contains(&date)).then_some(end)
        };
        let after = i64::from(newest.to_epoch_days()) + 1;
        let holiday = (after..=today)
            .filter_map(|day| NaiveDate::from_epoch_days(i32::try_from(day).ok()?))
            .any(|date| held(date).is_some());
        if lacks || holiday {
            match feed.fetch_quote(id).await {
                Ok(tick) if tick.session == SessionState::Regular => {
                    let traded = local_date(id, tick.ts_ns);
                    if let Some(end) = held(traded) {
                        opened = Some(traded);
                        if end <= now_ns {
                            days.entry(traded).or_insert(end);
                        }
                    }
                    let session = session(id, i64::from(traded.to_epoch_days()), extra, true);
                    if let Some((_, _, end)) = session.filter(|_| lacks && traded <= newest) {
                        days.entry(traded).or_insert(end);
                    }
                }
                Ok(_) if lacks => doubt = Some(format!("there is no closing price for {newest}")),
                Err(e) if lacks => {
                    doubt = Some(format!("there is no closing price for {newest}: {e}"));
                }
                // The list counts.
                Ok(_) | Err(_) => {}
            }
        }
    } else {
        doubt = Some("the trading hours of its exchange are not known".to_string());
    }
    Ok(Finished {
        days,
        doubt,
        opened,
    })
}

/// [`finished`] for each share, from the time it is wanted from. Without a connection the first failure is the
/// answer for all.
async fn all_finished(
    feed: &dyn MarketFeed,
    wanted: BTreeMap<String, (InstrumentId, i64)>,
    now_ns: i64,
    extra: &ExtraDays,
) -> BTreeMap<String, Finished> {
    let mut loading = history::Loading::new("prices", wanted.len());
    let mut down: Option<String> = None;
    let mut all = BTreeMap::new();
    for (typed, (id, from_ns)) in wanted {
        let answer = if let Some(why) = &down {
            Err(why.clone())
        } else {
            let place = loading.next(&id);
            let answer = finished(feed, &id, from_ns, now_ns, extra).await;
            drop(place);
            answer.map_err(|e| {
                let why = format!("no prices: {e}");
                if matches!(
                    e,
                    VenueError::Http(_) | VenueError::Disconnected(_) | VenueError::Timeout(_)
                ) {
                    down = Some(why.clone());
                }
                why
            })
        };
        let known = answer.unwrap_or_else(|why| Finished {
            doubt: Some(why),
            ..Finished::default()
        });
        all.insert(typed, known);
    }
    all
}

/// Compare the days that `starts` decided on with those that are over.
fn share(
    id: &InstrumentId,
    starts: &[&Past],
    saved: Option<&run_days::Share>,
    market: &Finished,
    now_ns: i64,
    extra: &ExtraDays,
) -> Share {
    let daily = |p: &Past| p.settings.resolution == "1d";
    let mut decided = BTreeSet::new();
    let mut late = BTreeMap::new();
    for past in starts {
        for bar in &past.bars {
            let Ok(of) = bar.symbol.parse::<InstrumentId>() else {
                continue;
            };
            if of.canonical() != id.canonical() {
                continue;
            }
            let day = local_date(id, bar.open_ns);
            if bar.traded {
                decided.insert(day);
            } else {
                // Only the close of a day can still change.
                let end_ns = if daily(past) {
                    hours::close_final_ns(id, bar.open_ns, bar.close_ns)
                } else {
                    bar.close_ns
                };
                late.insert(day, (end_ns, past.settings.once));
            }
        }
    }
    let first = starts.first().map(|p| &p.settings);
    let started_ns = first.map_or(now_ns, |s| s.started_ns);
    let first_once = first.is_some_and(|s| s.once);
    // `run --once` decides on the day that ended before it, and a `run` on the next one that ends.
    let before = market.days.iter().filter(|(_, end)| **end <= started_ns);
    let newest_before = before.map(|(day, _)| *day).next_back();
    let counts = |day: NaiveDate, end_ns: i64| {
        end_ns > started_ns || (first_once && newest_before == Some(day))
    };

    let begun = local_date(id, started_ns);
    let earliest = decided.iter().chain(late.keys()).min();
    let earliest = earliest.map_or(begun, |day| begun.min(*day));
    let mut missed: BTreeSet<NaiveDate> = late
        .iter()
        .filter(|(_, (end_ns, once))| *once || *end_ns > started_ns)
        .map(|(day, _)| *day)
        .collect();
    if let Some(saved) = saved.filter(|_| starts.iter().any(|p| daily(p))) {
        let noted = saved.missed.iter().filter_map(|day| day.parse().ok());
        // Older ones are of a paper account that was removed.
        missed.extend(noted.filter(|day: &NaiveDate| *day >= earliest));
        // The account knew more than the files, after a start that was interrupted.
        let day = local_date(id, saved.decided_ns);
        if day >= earliest && !late.contains_key(&day) && !missed.contains(&day) {
            decided.insert(day);
        }
    }
    missed.retain(|day| !decided.contains(day));
    let last = decided.last().copied();

    let days = market.days.iter().filter(|(day, end)| counts(**day, **end));
    let days: Vec<NaiveDate> = days.map(|(day, _)| *day).collect();
    // `run --once` notes itself what it missed. Of a `run` that was off, only the calendar knows.
    if starts.iter().any(|p| !p.settings.once) {
        let gone = days.iter().filter(|day| last.is_some_and(|l| **day < l));
        missed.extend(gone.filter(|day| !decided.contains(day)));
    }
    let open: Vec<NaiveDate> = days
        .into_iter()
        .filter(|day| last.is_none_or(|last| *day > last))
        .collect();
    let mut start_before_ns = None;
    if let Some((newest, over)) = open.split_last() {
        // A later day is over, so these are gone.
        missed.extend(over);
        let past = starts.last();
        if past.is_some_and(|p| p.settings.once) {
            let until =
                open_after(id, *newest, extra, market.opened).filter(|open_ns| now_ns < *open_ns);
            start_before_ns = until.filter(|_| !missed.contains(newest));
        } else if !past.is_some_and(|p| is_on(p, now_ns)) {
            // A `run` that is started now waits for the next day.
            missed.insert(*newest);
        }
    }
    let behind = if open.is_empty() {
        market.doubt.is_none().then_some(false)
    } else {
        Some(true)
    };
    Share {
        symbol: id.canonical().to_string(),
        name: plain_name(id),
        last_decided_day: last,
        newest_finished_day: market.days.keys().next_back().copied(),
        behind,
        why_not_known: market.doubt.clone().filter(|_| behind.is_none()),
        missed_days: missed.into_iter().collect(),
        start_before_ns,
    }
}

/// `true` when one is, `None` when one is not known.
fn any(behind: impl Iterator<Item = Option<bool>> + Clone) -> Option<bool> {
    if behind.clone().any(|b| b == Some(true)) {
        return Some(true);
    }
    (behind.clone().next().is_some() && behind.clone().all(|b| b.is_some())).then_some(false)
}

fn state(
    found: &Found,
    group: &Group<'_>,
    market: &BTreeMap<String, Finished>,
    waiting: Vec<Waiting>,
    now_ns: i64,
    extra: &ExtraDays,
) -> State {
    let newest = group.newest;
    let settings = &newest.settings;
    let saved = found.days.get(&settings.name);
    let weekly = settings.resolution.ends_with('w');
    let nothing = Finished {
        doubt: Some(if weekly {
            "it decides once a week, and this command only knows days".into()
        } else {
            "a later start trades some of these symbols without the others".into()
        }),
        ..Finished::default()
    };
    let shares = group.shares.iter().map(|id| {
        let starts: Vec<&Past> = found.with(newest, id).collect();
        let saved = saved.and_then(|s| s.shares.get(&run_days::key(id)));
        let typed = group.typed(id);
        let known = market
            .get(&typed.to_string())
            .filter(|_| !weekly && !group.replaced);
        let market = known.unwrap_or(&nothing);
        share(&typed, &starts, saved, market, now_ns, extra)
    });
    let shares: Vec<Share> = shares.collect();
    let missed: BTreeSet<NaiveDate> = shares.iter().flat_map(|s| s.missed_days.clone()).collect();
    let behind = any(shares.iter().map(|s| s.behind));
    let seen_ns = newest.last_ns.min(now_ns);
    let paused_ns = found.paused.get(&settings.name).copied();
    State {
        account: None,
        strategy: settings.name.clone(),
        symbols: shares.iter().map(|s| s.symbol.clone()).collect(),
        resolution: settings.resolution.clone(),
        mode: if settings.once { "once" } else { "stays_on" },
        last_started_at: time(settings.started_ns),
        last_seen_at: time(seen_ns),
        on_now: is_on(newest, now_ns),
        replaced: group.replaced,
        behind,
        why_not_known: (behind.is_none())
            .then(|| shares.iter().find_map(|s| s.why_not_known.clone()))
            .flatten(),
        last_decided_day: shares.iter().filter_map(|s| s.last_decided_day).max(),
        missed_days: missed.into_iter().collect(),
        start_before: (shares.iter().filter_map(|s| s.start_before_ns).min()).map(time),
        shares,
        waiting_orders: waiting,
        paused_since: paused_ns.map(time),
        paused_ns,
        started_ns: settings.started_ns,
        seen_ns,
        stopped: newest.stopped_ns.is_some(),
    }
}

/// The waiting orders of each group. One for a share that no group has goes to the newest of the strategy.
fn waiting(found: &Found, groups: &[Group<'_>]) -> Vec<Vec<Waiting>> {
    let mut all = vec![Vec::new(); groups.len()];
    let names: BTreeSet<String> = (found.starts.iter())
        .map(|p| p.settings.name.clone())
        .collect();
    for order in &found.waiting {
        let id = &order.client_order_id;
        let Some(name) = strategy_of(id, &names) else {
            continue;
        };
        let of = |g: &Group<'_>| g.newest.settings.name == name;
        let share = order.instrument.canonical();
        let with = groups
            .iter()
            .position(|g| of(g) && g.shares.contains(&share));
        if let Some(n) = with.or_else(|| groups.iter().position(of)) {
            all[n].push(Waiting {
                id: id.clone(),
                symbol: order.instrument.to_string(),
                side: if order.side == Side::Buy {
                    "buy"
                } else {
                    "sell"
                },
                qty: order.qty.as_decimal().normalize(),
                terms: price_terms(order.order_type),
                placed_at: time(order.placed_ns),
            });
        }
    }
    all
}

/// The state of the strategies in the account at `account`: of all, or of those that `typed` names.
async fn status(
    feed: &dyn MarketFeed,
    account: &Path,
    typed: Option<&str>,
    now_ns: i64,
    extra: &ExtraDays,
) -> Result<Status> {
    let mut found = Found::read(account)?;
    if let Some(typed) = typed.map(str::trim) {
        let loaded = resolve_strategy_spec(typed, Qty::new(DEFAULT_ORDER_QTY)).ok();
        let name = loaded.as_ref().map_or(typed, |spec| spec.name.trim());
        let known: BTreeSet<String> = (found.starts.iter())
            .map(|p| format!("`{}`", p.settings.name))
            .collect();
        let named = |p: &Past| p.settings.name == name || p.settings.strategy == typed;
        found.starts.retain(named);
        if found.starts.is_empty() {
            let known: Vec<String> = known.into_iter().collect();
            let others = if known.is_empty() {
                String::new()
            } else {
                format!(". It has traded {}", known.join(", "))
            };
            bail_invalid!("`run` has not traded `{name}` on this paper account yet{others}");
        }
    }
    let groups = found.groups(now_ns);
    // By the text: `NASDAQ:AAPL` and `AAPL` are equal and have two calendars.
    let mut wanted: BTreeMap<String, (InstrumentId, i64)> = BTreeMap::new();
    for group in groups.iter().filter(|g| !g.replaced) {
        if group.newest.settings.resolution.ends_with('w') {
            continue;
        }
        for id in &group.shares {
            let first = found.with(group.newest, id).next();
            let from_ns = first.map_or(now_ns, |p| p.settings.started_ns) - LEAD_NS;
            let typed = group.typed(id);
            let wanted = wanted.entry(typed.to_string()).or_insert((typed, from_ns));
            wanted.1 = from_ns.min(wanted.1);
        }
    }
    let market = all_finished(feed, wanted, now_ns, extra).await;
    let waiting = waiting(&found, &groups);
    let states = groups.iter().zip(waiting);
    let strategies: Vec<State> = states
        .map(|(group, waiting)| state(&found, group, &market, waiting, now_ns, extra))
        .collect();
    let active_ids: Vec<InstrumentId> = groups
        .iter()
        .filter(|g| !g.replaced)
        .flat_map(|g| g.shares.iter().map(|id| g.typed(id)))
        .collect();
    let about_coins = groups.iter().filter(|g| !g.replaced).filter_map(|group| {
        let settings = &group.newest.settings;
        let warning = settings.spec().ok()?.warning_for_run()?;
        Some(format!("`{}`: {warning}", settings.name))
    });
    let about_coins: Vec<String> = about_coins.collect();
    found.notes.extend(list_ended_notes(&active_ids, now_ns));
    found.notes.extend(about_coins);
    let current = strategies.iter().filter(|s| !s.replaced);
    Ok(Status {
        as_of: time(now_ns),
        behind: any(current.map(|s| s.behind)),
        strategies,
        notes: found.notes,
    })
}

/// The state of the strategies in each of `accounts`, one after the other. With `typed`, only accounts that ran that
/// one are in it.
async fn status_of_all(
    feed: &dyn MarketFeed,
    accounts: &[Account],
    typed: Option<&str>,
    now_ns: i64,
    extra: &ExtraDays,
) -> Result<Status> {
    let mut all = Status {
        as_of: time(now_ns),
        behind: None,
        strategies: Vec::new(),
        notes: Vec::new(),
    };
    let (mut refused, mut found) = (None, false);
    for account in accounts {
        let one = match status(feed, &account.path, typed, now_ns, extra).await {
            Ok(one) => one,
            // Another account can have it.
            Err(why) if typed.is_some() && why.is::<CliError>() => {
                refused.get_or_insert(why);
                continue;
            }
            Err(why) => return Err(why.context(format!("cannot look at {}", account.text()))),
        };
        found = true;
        let named = |mut state: State| {
            state.account = Some(account.id().to_string());
            state
        };
        all.strategies.extend(one.strategies.into_iter().map(named));
        let notes = one.notes.into_iter();
        all.notes
            .extend(notes.map(|note| format!("{}: {note}", account.text())));
    }
    if let Some(refused) = refused.filter(|_| !found) {
        let ids: Vec<&str> = accounts.iter().map(Account::id).collect();
        return Err(match accounts {
            [_] => refused,
            _ => refused.context(format!("looked in the paper accounts {}", ids.join(", "))),
        });
    }
    let current = all.strategies.iter().filter(|s| !s.replaced);
    all.behind = any(current.map(|s| s.behind));
    Ok(all)
}

/// The last of `days`, and how many came before them.
fn last_days(days: &[NaiveDate]) -> String {
    let from = days.len().saturating_sub(SHOWN);
    let list: Vec<String> = days[from..].iter().map(ToString::to_string).collect();
    let more = if from > 0 {
        format!(" and {from} before them")
    } else {
        String::new()
    };
    format!("{}{more}", list.join(", "))
}

/// One line for all shares when they agree, else one for each.
fn per_share(
    out: &mut String,
    title: &str,
    shares: &[Share],
    text: impl Fn(&Share) -> Option<String>,
) {
    let texts: Vec<Option<String>> = shares.iter().map(text).collect();
    if texts.windows(2).all(|pair| pair[0] == pair[1]) {
        if let Some(Some(text)) = texts.first() {
            out.push_str(&format!("  {title:<12} {text}\n"));
        }
        return;
    }
    for (share, text) in shares.iter().zip(texts) {
        if let Some(text) = text {
            out.push_str(&format!("  {title:<12} {}: {text}\n", share.name));
        }
    }
}

fn human(status: &Status, now_ns: i64) -> String {
    let mut out = String::new();
    if status.strategies.is_empty() {
        out.push_str(
            "No strategy has run on this paper account yet. `stockwise run` starts one.\n",
        );
    }
    for s in &status.strategies {
        let names: Vec<&str> = s.shares.iter().map(|s| s.name.as_str()).collect();
        let head = match (s.replaced, s.behind) {
            (true, _) => "replaced by a later start with other symbols".to_string(),
            (_, Some(true)) => "BEHIND".into(),
            (_, Some(false)) => "up to date".into(),
            (_, None) => "not known whether it is behind".into(),
        };
        let account = match s.account.as_deref() {
            None => String::new(),
            Some(account::USUAL) => " in the usual account".into(),
            Some(name) => format!(" in the account {name}"),
        };
        out.push_str(&format!(
            "{} ({}){account}: {head}\n",
            s.strategy, s.resolution
        ));
        out.push_str(&format!("  {:<12} {}\n", "symbols", names.join(", ")));
        let (started, seen) = (minute(s.started_ns), minute(s.seen_ns));
        let ran = match (s.mode, s.on_now) {
            ("once", _) => format!("with --once, last on {started}"),
            (_, true) => format!("to stay on, on {started}, and it is on"),
            (_, false) if s.stopped => {
                format!("to stay on, on {started}, and stopped on {seen}")
            }
            (_, false) => {
                format!("to stay on, on {started}. It ended without a word after {seen}")
            }
        };
        out.push_str(&format!("  {:<12} {ran}\n", "started"));
        if let Some(since) = s.paused_ns {
            out.push_str(&format!(
                "  {:<12} since {}: it buys nothing. `stockwise resume` lets it go on\n",
                "paused",
                minute(since)
            ));
        }
        per_share(&mut out, "decided on", &s.shares, |s| {
            Some(
                s.last_decided_day
                    .map_or("nothing yet".into(), |d| d.to_string()),
            )
        });
        if !s.replaced {
            per_share(&mut out, "behind", &s.shares, |s| {
                let newest = s.newest_finished_day.filter(|_| s.behind == Some(true))?;
                Some(match s.start_before_ns {
                    Some(until) => format!(
                        "{newest} is over and not decided on. `run --once` still can until {}",
                        minute(until)
                    ),
                    None => format!("{newest} is over and was not decided on"),
                })
            });
            per_share(&mut out, "not known", &s.shares, |s| {
                s.why_not_known.clone()
            });
        }
        per_share(&mut out, "missed", &s.shares, |s| {
            (!s.missed_days.is_empty()).then(|| last_days(&s.missed_days))
        });
        for order in &s.waiting_orders {
            let symbol = order.symbol.trim_start_matches("AUTO:");
            out.push_str(&format!(
                "  {:<12} {} {} {symbol} {}\n",
                "waiting", order.side, order.qty, order.terms
            ));
        }
        out.push('\n');
    }
    for note in &status.notes {
        out.push_str(&format!("note: {note}\n"));
    }
    out.push_str(&format!("As of {}.\n", minute(now_ns)));
    out
}

/// `stockwise run --status`.
pub(super) async fn show(
    typed: Option<&str>,
    format: OutputFormat,
    extra: &ExtraDays,
) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`run --status` has no CSV output; use `--json`");
    }
    let now_ns = history::now_ns();
    let feed = KeylessRouter::new().context("failed to initialize the price feed")?;
    let status = if account::all()?.len() == 1 {
        status(&feed, &paper::db_path(), typed, now_ns, extra).await?
    } else {
        status_of_all(&feed, &account::shown()?, typed, now_ns, extra).await?
    };
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&status)?),
        _ => print!("{}", human(&status, now_ns)),
    }
    Ok(())
}

#[cfg(test)]
#[path = "run_status_tests.rs"]
mod tests;
