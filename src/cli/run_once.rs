//! `run --once`: one start of `run` between a market's close and its next open. It fills what waited,
//! decides on the finished day, places the orders for the next open and ends.
//!
//! The strategy is built anew each time. Past bars and the account's fills bring back most of what it
//! knew, as after a restart of `run`; [`Strategy::save`] has the rest.

use super::*;
use crate::cli::error::CliError;
use crate::cli::run_days::{self, Days, Kept, Saved, dir_beside, key, keys};
use stockwise_bus::notice::{self, Kind, Notice};

/// How long a start waits for a closing price or a connection, unless `--wait` says otherwise.
const PATIENCE_NS: i64 = HOUR_NS;
/// The longest `--wait`. The next open is never further away on a trading day.
const LONGEST_WAIT_S: u64 = 24 * 3600;
const PAUSE: Duration = Duration::from_secs(30);
/// So long before an open the wait for the close of another share ends.
const HURRY_NS: i64 = 3 * MINUTE_NS;

/// What the user has to do when a start fails for want of a price.
const AGAIN: &str = "start `run --once` again before the market opens, or the day is missed";

/// How long a start waits for a closing price or a connection before it ends.
#[derive(Debug, Clone, Copy)]
pub(in crate::cli) struct Wait {
    pub(super) ns: i64,
    /// Whether `--wait` was given. Only then a start that decided on some shares has its own exit code.
    given: bool,
}

impl Wait {
    /// `None` without `--once`.
    pub(in crate::cli) fn of(once: bool, given: Option<Duration>) -> Option<Self> {
        once.then(|| given.map_or_else(Self::usual, Self::given))
    }

    const fn usual() -> Self {
        Self {
            ns: PATIENCE_NS,
            given: false,
        }
    }

    pub(super) fn given(wait: Duration) -> Self {
        Self {
            ns: i64::try_from(wait.as_nanos()).unwrap_or(i64::MAX),
            given: true,
        }
    }
}

/// `--wait`: a whole number with `s`, `m` or `h`.
pub(in crate::cli) fn parse_wait(text: &str) -> Result<Duration, String> {
    let units = [('s', 1), ('m', 60), ('h', 3600)];
    let parts = units.iter().find_map(|(unit, seconds)| {
        let number: u64 = text.strip_suffix(*unit)?.parse().ok()?;
        number.checked_mul(*seconds)
    });
    match parts {
        None => {
            Err("write a whole number with `s`, `m` or `h`, such as `0s`, `10m` or `1h`".into())
        }
        Some(seconds) if seconds > LONGEST_WAIT_S => Err("the longest wait is `24h`".into()),
        Some(seconds) => Ok(Duration::from_secs(seconds)),
    }
}

/// A wait in words, such as "an hour" or "10 minutes".
pub(super) fn in_words(ns: i64) -> String {
    let (n, unit) = match ns / SECOND_NS {
        3600 => return "an hour".into(),
        s if s > 0 && s % 3600 == 0 => (s / 3600, "hour"),
        s if s > 0 && s % 60 == 0 => (s / 60, "minute"),
        s => (s, "second"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// The right to decide on the days of the shares, when that is needed.
pub(super) enum Claim {
    Days(Option<Arc<Days>>),
    /// Another program decides on them, and this one has nothing to do.
    Taken,
}

/// The settings of a strategy as one text: all of them, also those that no short text names, such as
/// weights. How the symbols are typed makes no difference.
pub(super) fn label(spec: &stockwise_engine::TomlStrategySpec, ids: &[InstrumentId]) -> String {
    let mut ids: Vec<_> = ids.iter().map(InstrumentId::canonical).collect();
    ids.sort();
    // The loss limit is no part of what the strategy remembers.
    let spec = stockwise_engine::TomlStrategySpec {
        max_drawdown_pct: None,
        // What is known of the companies changes each day, and what left the list is no setting.
        figures: None,
        earnings: None,
        leaving: Vec::new(),
        ..spec.clone()
    };
    let text = format!("{:?}", spec.with_symbols(&ids));
    // Version 0.9.0 wrote the settings without these. While a file does not use them it has to be the same text, or every
    // basket would start anew after an update and trade on a day that is none of its own.
    let unset = SINCE_0_9_0.iter().map(|name| format!(" {name}: None,"));
    let unset = unset.chain([" leaving: [],".to_string()]);
    without(&text, &unset.collect::<Vec<_>>())
}

/// Under what a start keeps its state and finds that of the last one, and the text of the settings. `listed` are the symbols
/// of the user. For every other basket they are part of both. The list of a screen can change while it goes on.
pub(super) fn known_by(
    spec: &stockwise_engine::TomlStrategySpec,
    listed: &[InstrumentId],
) -> (String, String) {
    if spec.is_screen() {
        (SCREEN.into(), label(spec, &[]))
    } else {
        (keys(listed), label(spec, listed))
    }
}

/// `text`, a struct as `Debug` writes it, without those of its own fields that are written like one of `fields`. The same
/// words inside a value, such as a name, stay.
fn without(text: &str, fields: &[String]) -> String {
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    let (mut depth, mut quoted) = (0_usize, false);
    while let Some(c) = rest.chars().next() {
        if depth == 1
            && !quoted
            && let Some(field) = fields.iter().find(|field| rest.starts_with(*field))
        {
            rest = &rest[field.len()..];
            continue;
        }
        let mut len = c.len_utf8();
        match c {
            // What follows is part of the text, also when it is a quote.
            '\\' if quoted => len += rest[len..].chars().next().map_or(0, char::len_utf8),
            '"' => quoted = !quoted,
            '{' | '[' | '(' if !quoted => depth += 1,
            '}' | ']' | ')' if !quoted => depth = depth.saturating_sub(1),
            _ => {}
        }
        out.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    out
}

/// No key of other baskets reads so: those have the names of their shares.
const SCREEN: &str = "a list that can change";

/// Settings of a strategy file that came after version 0.9.0.
const SINCE_0_9_0: &[&str] = &[
    "max_extension_atr",
    "keep",
    "min_turnover",
    "figures",
    "score",
    "screen",
    "avoid_earnings_days",
    "exit_before_earnings_days",
    "earnings",
    "grid",
];

/// The date of a daily bar at its exchange. Sydney opens on the evening before in UTC.
fn day_of(id: &InstrumentId, open_ns: i64) -> String {
    local_date(id, open_ns).to_string()
}

/// Tell the targets of `notify` that a start of `command` failed: nobody may be looking.
pub(in crate::cli) fn tell_failure(command: &str, strategy: &str, error: &anyhow::Error) {
    // Not the folders of the user, which messages to others need not show.
    let name = std::path::Path::new(strategy).file_stem();
    let name = name.map_or(strategy.into(), |name| name.to_string_lossy());
    let text = without_home(&format!("`{command}` of {name} failed: {error:#}"));
    notice::send(Notice::new(Kind::RunFailed, name, text));
}

/// `text` without the folder of the user, whose name a message to others need not show.
pub(in crate::cli) fn without_home(text: &str) -> String {
    let home = stockwise_types::folders::user_home().filter(|home| home.parent().is_some());
    home.map_or_else(
        || text.to_string(),
        |home| text.replace(&*home.to_string_lossy(), "~"),
    )
}

/// Refuse what one start a day cannot trade.
pub(super) fn ensure_possible(ids: &[InstrumentId], frame: TimeFrame) -> Result<()> {
    if frame != TimeFrame::D1 {
        bail_invalid!("`--once` decides on finished days, so it needs `--resolution 1d`");
    }
    if let Some(coin) = ids.iter().find(|id| id.is_crypto_pair()) {
        bail_invalid!(
            "{coin} trades around the clock, so there is no time between a close and the next open for `--once`. Leave `run` on for it"
        );
    }
    Ok(())
}

/// Take the shares for `run --once`, or keep it away from them while `run` is on.
pub(super) async fn claim(
    once: bool,
    strategy: &str,
    ids: &[InstrumentId],
    frame: TimeFrame,
) -> Result<Claim> {
    if frame != TimeFrame::D1 {
        return Ok(Claim::Days(None));
    }
    let dir = dir_beside(&paper::db_path());
    if once {
        let days = Days::claim(&dir, strategy, ids)?;
        return Ok(days.map_or(Claim::Taken, |days| Claim::Days(Some(Arc::new(days)))));
    }
    let mut told = false;
    loop {
        match Days::watch(&dir, strategy, ids) {
            Ok(Some(days)) => return Ok(Claim::Days(Some(Arc::new(days)))),
            Ok(None) if !std::mem::replace(&mut told, true) => {
                eprintln!(
                    "`run --once` is at work on `{strategy}`; `run` starts when it has ended"
                );
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!(
                    "warning: do not use `run --once` for `{strategy}` now, it could trade the same days again: {e:#}"
                );
                return Ok(Claim::Days(None));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Keep a rename away from the shares of a `run` on other than daily bars, for which [`claim`] takes nothing.
pub(super) fn hold_shares(
    dir: &std::path::Path,
    strategy: &str,
    ids: &[InstrumentId],
    frame: TimeFrame,
) -> Vec<std::fs::File> {
    if frame == TimeFrame::D1 {
        return Vec::new();
    }
    run_days::be_on(dir, strategy, ids).unwrap_or_else(|e| {
        eprintln!(
            "warning: do not use `order rename` while this `run` is on, it would not notice: {e:#}"
        );
        Vec::new()
    })
}

/// Wait until the price source answers: a computer that has just woken up has no network yet.
pub(super) async fn connected(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    clock: &dyn Clock,
    wait: Wait,
) -> Result<()> {
    let asking = patiently(clock, wait, async || {
        match feed.fetch_quote(id).await {
            Err(e) if passes(&e) => Err(e.into()),
            // Whatever is wrong with the share itself is said by those who need its price.
            _ => Ok(()),
        }
    });
    asking.await
}

/// Do `ask` until it works, for as long as `wait`, when the reason is the connection.
pub(super) async fn patiently<T>(
    clock: &dyn Clock,
    wait: Wait,
    ask: impl AsyncFn() -> Result<T>,
) -> Result<T> {
    let began_ns = clock.now_ns();
    let mut told = false;
    loop {
        let e = match ask().await {
            Err(e) if e.chain().any(|e| e.downcast_ref().is_some_and(passes)) => e,
            done => return done,
        };
        if clock.now_ns() - began_ns >= wait.ns {
            let long = match wait.ns {
                0 => String::new(),
                ns => format!(" for {}", in_words(ns)),
            };
            return Err(e).with_context(|| {
                format!("the price source did not answer{long}. Nothing was decided; {AGAIN}")
            });
        }
        if !std::mem::replace(&mut told, true) {
            eprintln!(
                "warning: the price source does not answer, trying again for {}: {e:#}",
                in_words(wait.ns)
            );
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// Whether trying again can help.
fn passes(error: &VenueError) -> bool {
    matches!(
        error,
        VenueError::Http(_)
            | VenueError::Disconnected(_)
            | VenueError::Timeout(_)
            | VenueError::RateLimited { .. }
    )
}

/// One start of `run --once`.
pub(super) struct Once {
    days: Arc<Days>,
    saved: Saved,
    /// Under what its state is kept, from [`known_by`].
    shares: String,
    /// The settings of the strategy.
    label: String,
    wait: Wait,
    /// Shares whose newest bar is still in time.
    pub(super) in_time: BTreeSet<InstrumentId>,
    /// What the user has to know before anything else.
    notes: Vec<String>,
    /// Why a basket cannot go on from its last start.
    anew: Option<&'static str>,
}

impl Once {
    pub(super) fn waiting(mut self, wait: Option<Wait>) -> Self {
        self.wait = wait.unwrap_or(self.wait);
        self
    }

    /// `decided` is empty at the start, and is set to the bars that only warm the strategy up. After a
    /// split it has them already, and the strategy starts anew as that of `run` does.
    pub(super) fn begin(
        days: &Arc<Days>,
        ids: &[InstrumentId],
        (strategy, basket, (shares, label)): (&str, bool, (String, String)),
        account: &PaperBackplane,
        history: &[Bar],
        decided: &mut BTreeMap<InstrumentId, i64>,
    ) -> Result<Self> {
        let mut once = Self {
            days: Arc::clone(days),
            wait: Wait::usual(),
            notes: Vec::new(),
            anew: None,
            saved: days.read()?,
            shares,
            label,
            in_time: BTreeSet::new(),
        };
        if !decided.is_empty() {
            if once.last_start().is_some() {
                once.anew = Some("a share that it trades or looks at was split");
            }
            once.saved.strategies.remove(&once.shares);
            return Ok(once);
        }
        once.leave_other_account(account)?;
        once.take_in(ids, history);
        once.see_orders(ids, (strategy, basket), account, history)?;
        for id in ids {
            let mut opens = history.iter().filter(|b| b.instrument == *id);
            let newest = opens.clone().map(|b| b.open_ts_ns).max();
            let open_ns = match (once.saved.shares.get(&key(id)), newest) {
                (Some(share), _) => share.decided_ns,
                // The first start decides on the newest day only.
                (None, Some(newest)) => {
                    let before = opens.by_ref().map(|b| b.open_ts_ns);
                    before.filter(|ns| *ns < newest).max().unwrap_or(newest - 1)
                }
                (None, None) => continue,
            };
            if newest.is_some_and(|newest| newest < open_ns) {
                bail!(
                    "the saved prices of {id} end before {}, which was decided on already, and newer ones could not be loaded. Nothing was decided; {AGAIN}",
                    day_of(id, open_ns)
                );
            }
            decided.insert(id.clone(), open_ns);
        }
        Ok(once)
    }

    /// The days that the basket of a screen decided on without a symbol, because it was not in the list yet or had no price.
    /// They are over for it too, so that it is neither late nor decided on again.
    fn take_in(&mut self, ids: &[InstrumentId], history: &[Bar]) {
        let screen = |kept: &&Kept| kept.label == self.label && self.shares == SCREEN;
        let Some(kept) = self.last_start().filter(screen) else {
            return;
        };
        let decided = |id: &InstrumentId| {
            let share = self.saved.shares.get(&key(id))?;
            let day = local_date(id, share.decided_ns);
            (kept.opens.contains_key(&key(id))).then(|| (day, share.clone()))
        };
        let Some((day, last)) = ids.iter().filter_map(decided).max_by_key(|(day, _)| *day) else {
            return;
        };
        let mut over = Vec::new();
        for id in ids {
            let own = history.iter().filter(|bar| bar.instrument == *id);
            let own = own.map(|bar| bar.open_ts_ns);
            let newest = own.filter(|ns| local_date(id, *ns) <= day).max();
            let known = self
                .saved
                .shares
                .get(&key(id))
                .map(|share| share.decided_ns);
            if let Some(newest) = newest.filter(|ns| known.is_none_or(|known| known < *ns)) {
                over.push((key(id), newest, known));
            }
        }
        for (share, newest, known) in over {
            let own = self.saved.shares.entry(share.clone()).or_default();
            own.decided(newest, last.last_order.clone());
            if let Some(kept) = self.saved.strategies.get_mut(&self.shares)
                && let Some(open) = kept.opens.get_mut(&share)
                && Some(*open) == known
            {
                *open = newest;
            }
        }
    }

    /// Forget what was decided when the paper account was removed to start again.
    fn leave_other_account(&mut self, account: &PaperBackplane) -> Result<()> {
        let Some(kept) = self.last_start() else {
            return Ok(());
        };
        let mut known = true;
        // An account keeps every order, also after it has ended.
        for id in kept.orders.keys() {
            known &= account.knows_order(id)?;
        }
        if let Some(id) = &kept.last_fill {
            known &= !account.fills_for_order(id)?.is_empty();
        }
        if known {
            return Ok(());
        }
        let (all, shares) = (self.shares.clone(), kept.opens.clone());
        self.days.change(|saved| {
            for share in shares.keys() {
                saved.shares.remove(share);
            }
            saved.strategies.remove(&all);
        })?;
        self.saved = self.days.read()?;
        self.notes.push(
            "this is another paper account than at the last start, so the strategy begins anew"
                .into(),
        );
        Ok(())
    }

    /// The account knows best whether the newest day was traded: a start can be interrupted after an
    /// order, and a `run` can fail to note its day. Such a day is over, for a basket with all its shares.
    /// Without an order it can still be decided on.
    fn see_orders(
        &mut self,
        ids: &[InstrumentId],
        (strategy, basket): (&str, bool),
        account: &PaperBackplane,
        history: &[Bar],
    ) -> Result<()> {
        // The days of each share that are not decided on, as far as is known. Of one that is new here only
        // the newest: orders from long ago are not this start's business.
        let mut days: BTreeMap<&InstrumentId, Vec<i64>> = BTreeMap::new();
        for id in ids {
            let opens = history.iter().filter(|b| b.instrument == *id);
            let opens = opens.map(|b| b.open_ts_ns);
            let opens: Vec<_> = match self.saved.shares.get(&key(id)) {
                Some(share) => opens.filter(|ns| *ns > share.decided_ns).collect(),
                None => opens.max().into_iter().collect(),
            };
            days.insert(id, opens);
        }
        let Some(first_ns) = days.values().flatten().min() else {
            return Ok(());
        };
        // An order waits for a price from after the day it was decided on, and before the next one opens.
        let mut placed = account.orders_after(*first_ns)?;
        placed.retain(|(order, ..)| self.days.is_order_of(strategy, order));
        // Those that were there when the last decision was noted can have a later time: a close that came late
        // was decided on in the next session.
        let noted = |id: &InstrumentId| {
            let last = self.saved.shares.get(&key(id))?.last_order.as_ref()?;
            placed.iter().position(|(order, ..)| order == last)
        };
        let mut until: BTreeMap<&InstrumentId, i64> = BTreeMap::new();
        for id in ids {
            let later = placed.iter().skip(noted(id).map_or(0, |n| n + 1));
            let own = later.filter(|(_, share, _)| share == id || (basket && ids.contains(share)));
            if let Some(from_ns) = own.map(|(.., from_ns)| *from_ns).max() {
                until.insert(id, from_ns);
            }
        }
        let mut over = BTreeMap::new();
        for (id, from_ns) in until {
            let opens = days[id].iter().filter(|ns| **ns < from_ns);
            if let Some(open_ns) = opens.max() {
                over.insert(key(id), (day_of(id, *open_ns), *open_ns));
            }
        }
        if over.is_empty() {
            return Ok(());
        }
        let texts = over
            .iter()
            .map(|(share, (day, _))| format!("{share} on {day}"));
        self.notes.push(format!(
            "warning: there are orders already for {}: the last start was interrupted, or a `run` could not note \
             that day. They count, and it is not decided on again",
            texts.collect::<Vec<_>>().join(", ")
        ));
        self.anew = Some("the last start was interrupted");
        let shares = self.shares.clone();
        let last = placed.last().map(|(order, ..)| order.clone());
        // Only what this is about: others can write to the file at the same time.
        self.days.change(|saved| {
            for (share, (_, open_ns)) in over {
                let share = saved.shares.entry(share).or_default();
                share.decided(open_ns, last.clone());
            }
            // What the strategy saved is from before that day.
            saved.strategies.remove(&shares);
        })?;
        self.saved = self.days.read()?;
        Ok(())
    }

    /// What the last whole start left.
    fn last_start(&self) -> Option<&Kept> {
        self.saved.strategies.get(&self.shares)
    }
}

/// The last order that the strategy placed in the two weeks before the bar that opened at `open_ns`, or
/// after it. An older one is of no day that is still to be decided on.
fn last_order(
    (account, days): (&PaperBackplane, &Days),
    strategy: &str,
    open_ns: i64,
) -> Result<Option<String>> {
    let placed = account.orders_after(open_ns - 14 * DAY_NS)?;
    let mut own = placed.into_iter().map(|(id, ..)| id);
    Ok(own.rfind(|id| days.is_order_of(strategy, id)))
}

/// Whether the day of a finished bar can still be traded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Day {
    InTime,
    /// The next session has begun.
    Over,
    /// The next session should have begun, and there is no price of it.
    Unclear,
}

impl Session {
    /// The open of the first expected session on a later day than that of `ts_ns`, skipping known
    /// holidays but those in `opened`.
    fn open_after_for(
        &self,
        id: &InstrumentId,
        ts_ns: i64,
        extra: &ExtraDays,
        opened: &BTreeSet<(InstrumentId, NaiveDate)>,
    ) -> Option<i64> {
        let day = self.local(ts_ns).div_euclid(DAY_NS);
        let later = (day + 1..day + 14).filter_map(|d| self.on_day_for(id, d, extra, opened));
        later.map(|(open, _)| open).next()
    }
}

/// When a price of the regular session was made. `None` without an answer.
async fn last_price_ns(feed: &dyn MarketFeed, id: &InstrumentId) -> Option<i64> {
    let tick = feed.fetch_quote(id).await.ok()?;
    Some(if in_session(&tick) { tick.ts_ns } else { 0 })
}

/// Bars asked for in one round, judged.
#[derive(Default)]
struct Round {
    /// Traded shares whose newest close should be there and is not, and what is missing.
    missing: BTreeMap<InstrumentId, String>,
    /// The same for shares that the rules only look at.
    looked_at: BTreeMap<InstrumentId, String>,
    days: BTreeMap<InstrumentId, Day>,
    /// A day that is in time will not be for long.
    hurry: bool,
}

impl Runner<'_> {
    /// Let `run --once` leave a day to the `run` that decides on it.
    pub(super) fn note_day(&mut self, id: &InstrumentId, open_ns: i64) {
        let Some(days) = self
            .settings
            .days
            .as_ref()
            .filter(|_| self.settings.once.is_none())
        else {
            return;
        };
        let last = last_order((&self.broker.paper, days), self.strategy.name(), open_ns);
        if let Err(e) = last.and_then(|last| days.note(id, open_ns, last)) {
            let text =
                format!("warning: `run --once` will not know which days `run` decided on: {e:#}");
            if self.warned.insert(text.clone()) {
                self.note(text);
            }
        }
    }

    /// Give the strategy what the last start saved, and tell it what became of its orders.
    fn resume(&mut self) -> Result<()> {
        let Some(once) = &mut self.settings.once else {
            return Ok(());
        };
        let mut notes = std::mem::take(&mut once.notes);
        let shares = &once.saved.shares;
        let mut anew = once.anew.take();
        let mut added = Vec::new();
        if let Some(kept) = once.last_start() {
            // A split since then changes the prices the strategy knows.
            self.settings.loaded_ns = self.settings.loaded_ns.min(kept.loaded_ns);
            let since = |(share, open): (&String, &i64)| {
                shares.get(share).is_none_or(|s| s.decided_ns != *open)
            };
            if kept.label != once.label {
                anew = Some("its settings changed");
            } else if kept.opens.iter().any(since) {
                anew = Some("`run` was on since");
            } else {
                if let Some(state) = &kept.state {
                    self.strategy.restore(state)?;
                    self.broker.resumed = true;
                }
                if self.settings.screen.is_some() {
                    let new = self.tracks.iter().filter(|t| !t.reference);
                    let new = new.filter(|t| !kept.opens.contains_key(&key(&t.id)));
                    added.extend(new.map(|t| crate::cli::report::short(&t.id.to_string())));
                }
                for (id, instrument) in &kept.orders {
                    let Some(own) = waiting::strategy_order_id(id) else {
                        continue;
                    };
                    // An order that takes several days gets a fill on each. The saved state has the earlier ones.
                    let heard = kept.told_fills.get(id).copied().unwrap_or(0);
                    self.broker.told_fills.insert(id.clone(), heard);
                    for event in self.broker.paper.outcome(id)?.into_iter().skip(heard) {
                        let filled = matches!(event, ExecutionEvent::Filled(_));
                        // A pause says itself what it ended.
                        if !filled && self.broker.paused.is_none() {
                            notes.push(format!(
                                "warning: an order for {instrument} ended without filling whole. It gets a tenth of what is traded \
                                 in a day at most. A late start also judges the risk limits with the prices of now, and a `run` that \
                                 stayed on would have used those of the open"
                            ));
                        }
                        // Those of other strategies are known from the bars and the account.
                        if !filled || self.settings.basket {
                            let untold = &mut self.broker.untold;
                            let of_share = untold.entry(instrument.clone()).or_default();
                            of_share.push(Untold::new(&event, own));
                        }
                    }
                }
            }
        }
        if anew.is_none()
            && self.settings.screen.is_some()
            && once.last_start().is_none()
            && !once.saved.strategies.is_empty()
        {
            anew = Some("its settings changed");
        }
        if !added.is_empty() {
            let more = match added.len() {
                0..=5 => String::new(),
                n => format!(" and {} more", n - 5),
            };
            let take = if added.len() == 1 {
                "It takes"
            } else {
                "They take"
            };
            added.truncate(5);
            notes.push(format!(
                "new in the list: {}{more}. {take} part in the next choice",
                added.join(", ")
            ));
        }
        if let Some(why) = anew.filter(|_| self.settings.basket) {
            notes.push(format!(
                "the basket is brought to its target weights again, because {why}"
            ));
        }
        for note in notes {
            self.note(note);
        }
        if anew.is_some() && self.settings.basket {
            let decided = self.tracks.iter().filter(|t| !t.reference);
            let at_ns = decided.map(|t| t.last_open_ns).max().unwrap_or(0);
            (self.report)(Report::Anew { at_ns });
        }
        Ok(())
    }

    /// Decide on the finished day, once every closing price is there or the wait for them is over.
    pub(super) async fn decide_once(&mut self) -> Result<Ended> {
        let once = self.settings.once.as_ref();
        let wait = once.map_or_else(Wait::usual, |once| once.wait);
        let loaded_ns = self.settings.loaded_ns;
        self.resume()?;
        let began_ns = self.clock.now_ns();
        let mut told = false;
        loop {
            for track in &mut self.tracks {
                // The pauses of a `run` that stays on are too long here.
                track.next_try_ns = track.next_try_ns.min(track.first_try_ns);
                if !self.broker.sessions.contains_key(&track.id) {
                    self.session_due_ns.remove(&track.id);
                }
            }
            for (day, after_close) in &self.holiday_unanswered {
                if *after_close {
                    self.holiday_look_ns.remove(day);
                }
            }
            let mut fetched = self.fetch_due().await;
            self.after_sleep().await?;
            self.look_for_splits(&mut fetched).await?;
            self.credit_due_dividends().await?;
            if self.split {
                let traded = self.tracks.iter().filter(|t| !t.reference);
                let decided = traded.map(|t| (t.id.clone(), t.last_open_ns)).collect();
                return Ok(Ended::Split { decided });
            }
            let mut round = self.judge(&fetched).await;
            self.doubt(&mut round)?;
            let waited_ns = self.clock.now_ns() - began_ns;
            let patient = waited_ns < wait.ns;
            let mut waits = !round.missing.is_empty() || !round.looked_at.is_empty();
            if !waits || !patient || round.hurry {
                // A rule can wait for a price of a share that it only looks at.
                let kept = self.too_early_for(&round, waited_ns);
                let held_back = self.trade(fetched, &round, &kept, loaded_ns)?;
                waits = !held_back.is_empty() || !round.missing.is_empty();
                if !waits || !patient {
                    self.sum_up(&round, &held_back, wait)?;
                    return Ok(Ended::Stopped);
                }
            }
            if !std::mem::replace(&mut told, true) {
                let texts = round.missing.values().chain(round.looked_at.values());
                let texts: Vec<_> = texts.cloned().collect();
                let long = in_words(wait.ns);
                self.note(format!("waiting up to {long}: {}", texts.join(", ")));
            }
            tokio::time::sleep(PAUSE).await;
            if !self.broker.paper.unknown_holdings().is_empty() {
                self.catch_up().await?;
                self.price_corrected().await?;
            }
        }
    }

    /// Ask for the price of the holdings that lost theirs, because it was one from before a split.
    async fn price_corrected(&mut self) -> Result<()> {
        let now_ns = self.clock.now_ns();
        for id in paper::priced_instruments(&self.broker.paper)? {
            if self.broker.prices.contains_key(&id) {
                continue;
            }
            if let Ok((tick, date)) = waiting::fetch_dated_quote(&*self.feed, &id, now_ns).await {
                self.broker.paper.set_quote_date(id, date);
                self.broker.take_price(tick.instrument, tick.last)?;
            }
        }
        Ok(())
    }

    /// Wait for the answer whether a holding was split, when a buy of today would be refused without it.
    fn doubt(&self, round: &mut Round) -> Result<()> {
        let in_time = |(_, day): &(&InstrumentId, &Day)| **day == Day::InTime;
        for (id, _) in round.days.iter().filter(in_time) {
            for holding in self.in_doubt(id)? {
                let why = format!("it is not known whether {holding} was split");
                round.looked_at.insert(holding, why);
            }
        }
        Ok(())
    }

    /// See which closing prices are still to come, and which days can be traded.
    async fn judge(&mut self, fetched: &[Fetched]) -> Round {
        let now_ns = self.clock.now_ns();
        let mut round = Round::default();
        let mut finished = Vec::new();
        for (i, track) in self.tracks.iter().enumerate() {
            let mut lacks = |what: String| {
                let list = if track.reference {
                    &mut round.looked_at
                } else {
                    &mut round.missing
                };
                list.insert(track.id.clone(), what);
            };
            let Some(session) = self.broker.sessions.get(&track.id) else {
                lacks(format!("the trading hours of {} are not known", track.id));
                continue;
            };
            let slack = 2 * HOUR_NS;
            let expected = |opened: &BTreeSet<_>| {
                let holidays = &self.settings.holidays;
                let kind = SegmentKind::Bars1d;
                let newest = session.newest_bar_for(&track.id, kind, now_ns, holidays, opened);
                newest.filter(|(open, _)| *open > track.last_open_ns + slack)
            };
            let unanswered = |all: &BTreeMap<(InstrumentId, NaiveDate), bool>| {
                let own = |((id, _), over): &(&(InstrumentId, NaiveDate), &bool)| {
                    **over && *id == track.id.canonical()
                };
                all.iter().find(own).map(|((_, day), _)| *day)
            };
            let answer = fetched
                .iter()
                .find(|(n, ..)| *n == i)
                .map(|(.., bars)| bars);
            let newest = answer.and_then(|bars| bars.as_ref().ok()?.last());
            let newest = newest.map(|bar| bar.open_ts_ns);
            if expected(&self.broker.holiday_open).is_none()
                && newest.is_none()
                && unanswered(&self.holiday_unanswered).is_none()
            {
                continue;
            }
            let priced_ns = last_price_ns(&*self.feed, &track.id).await;
            // A regular price on a listed holiday always wins over the holiday list.
            if let Some(ts_ns) = priced_ns.filter(|ns| *ns > 0) {
                let day = local_date(&track.id, ts_ns);
                if closed_holiday(&track.id, day, &self.settings.holidays).is_some() {
                    let key = (track.id.canonical(), day);
                    self.holiday_unanswered.remove(&key);
                    self.broker.holiday_open.insert(key);
                }
            }
            if let Some(day) = unanswered(&self.holiday_unanswered) {
                lacks(format!(
                    "it is not known whether the market of {} opened on {day}, a listed holiday",
                    track.id
                ));
            }
            if let Some((open_ns, _)) = expected(&self.broker.holiday_open)
                && newest.is_none_or(|newest| newest < open_ns - slack)
            {
                let failed = answer.and_then(|bars| bars.as_ref().err());
                // Without any price of that day its market did not open.
                if failed.is_some() || priced_ns.is_none_or(|ns| ns >= open_ns - slack) {
                    let why = match failed {
                        Some(why) => format!(" ({why})"),
                        None if now_ns < track.first_try_ns => format!(
                            ", because it can change until the closing auction is over and free prices show it, \
                             {} UTC",
                            DateTime::from_timestamp_nanos(track.first_try_ns).format("%H:%M")
                        ),
                        None => String::new(),
                    };
                    let day = day_of(&track.id, open_ns);
                    lacks(format!("no closing price of {} for {day}{why}", track.id));
                }
            }
            if let Some(newest) = newest.filter(|_| !track.reference) {
                finished.push((&track.id, *session, newest, priced_ns));
            }
        }
        // The answers can take a while, and a market can open meanwhile.
        let now_ns = self.clock.now_ns();
        let holidays = &self.settings.holidays;
        for (id, session, newest, priced_ns) in finished {
            // A listed holiday can be open as long as no answer says otherwise, and free prices are late.
            let mut opened = self.broker.holiday_open.clone();
            let today = session.local(now_ns).div_euclid(DAY_NS);
            for day in session.local(newest).div_euclid(DAY_NS) + 1..=today {
                let date = i32::try_from(day).ok().and_then(NaiveDate::from_epoch_days);
                let Some(date) = date.filter(|date| closed_holiday(id, *date, holidays).is_some())
                else {
                    continue;
                };
                let key = (id.canonical(), date);
                let (open, _) = session.regular_on_day(date, day);
                let early = (open..open + HOLIDAY_SURE_NS).contains(&now_ns);
                if early || (priced_ns.is_none() && !self.holiday_closed.contains(&key)) {
                    opened.insert(key);
                }
            }
            let open_override = &opened;
            let traded = priced_ns.is_some_and(|ns| ns >= next_local_day(id, newest));
            let own = |((of, _), after_close): (&(InstrumentId, NaiveDate), &bool)| {
                *after_close && *of == id.canonical()
            };
            let day = if traded {
                Day::Over
            } else if self.holiday_unanswered.iter().any(own) {
                // Its market can have opened since then.
                Day::Unclear
            } else if session
                .open_after_for(id, newest, holidays, open_override)
                .is_none_or(|open| now_ns < open)
            {
                Day::InTime
            } else if priced_ns.is_none()
                || session.contains_for(id, now_ns, holidays, open_override)
            {
                Day::Unclear
            } else {
                // The session that should have been is over, without a price: it was a holiday.
                Day::InTime
            };
            let opens = session
                .next_for(id, now_ns, holidays, open_override)
                .map(|(open, _)| open);
            let soon = opens.is_some_and(|open| open > now_ns && open - now_ns <= HURRY_NS);
            // A basket needs all of its shares.
            round.hurry |= soon && day == Day::InTime && !self.settings.basket;
            round.days.insert(id.clone(), day);
        }
        if round.missing.is_empty() && round.days.is_empty() {
            // There is nothing to decide with them.
            round.looked_at.clear();
        }
        round
    }

    /// The shares whose day stays open, because a price that their decision depends on is missing and was waited
    /// for less than the usual time. After that time a start decides as a `run` that stayed on: with the bar
    /// before of a share that is only looked at, and by choosing between the shares that have a price.
    fn too_early_for(&self, round: &Round, waited_ns: i64) -> BTreeSet<InstrumentId> {
        if waited_ns >= PATIENCE_NS || round.hurry {
            return BTreeSet::new();
        }
        let positions = self.broker.paper.ledger();
        let held = |id: &InstrumentId| {
            let own = positions.position(id);
            own.is_some_and(|p| !p.net_qty().is_zero())
        };
        // One that is held takes its place under `max_positions` with or without a price.
        let chooses = self.settings.picks && !round.missing.keys().all(held);
        let in_time = round.days.iter().filter(|(_, day)| **day == Day::InTime);
        let in_time = in_time.map(|(id, _)| id);
        let kept = in_time.filter(|id| !round.looked_at.is_empty() || (chooses && !held(id)));
        kept.cloned().collect()
    }

    /// The shares without a closing price that the basket of a screen can be decided without: those that it neither holds
    /// nor has ordered.
    fn skippable(&self, round: &Round) -> Result<Vec<InstrumentId>> {
        if self.settings.screen.is_none() || round.missing.is_empty() {
            return Ok(Vec::new());
        }
        let ordered: BTreeSet<InstrumentId> = self
            .broker
            .paper
            .open_orders()?
            .into_iter()
            .map(|order| order.instrument)
            .collect();
        let held = |id: &InstrumentId| {
            let position = self.broker.paper.ledger().position(id);
            position.is_some_and(|p| !p.net_qty().is_zero())
        };
        let free = round
            .missing
            .keys()
            .filter(|id| !held(id) && !ordered.contains(*id));
        Ok(free.cloned().collect())
    }

    /// Show the bars to the strategy and place the orders of those in time, without the shares in `kept`.
    /// Returns the shares that could not be shown yet.
    fn trade(
        &mut self,
        mut fetched: Vec<Fetched>,
        round: &Round,
        kept: &BTreeSet<InstrumentId>,
        loaded_ns: i64,
    ) -> Result<BTreeSet<InstrumentId>> {
        let unclear = |id: &InstrumentId| round.days.get(id) == Some(&Day::Unclear);
        // A basket weighs its shares against each other, so it needs all of them.
        let skipped = self.skippable(round)?;
        let missing = round.missing.keys().any(|id| !skipped.contains(id));
        let held_up = missing || round.days.keys().any(unclear);
        if self.settings.basket && (held_up || !kept.is_empty()) {
            return Ok(kept.clone());
        }
        fetched.retain(|(i, _, bars)| {
            let id = &self.tracks[*i].id;
            let there = bars.as_ref().is_ok_and(|bars| !bars.is_empty());
            there && !unclear(id) && !kept.contains(id)
        });
        let Some(once) = &mut self.settings.once else {
            return Ok(BTreeSet::new());
        };
        let days = Arc::clone(&once.days);
        let shares = once.shares.clone();
        once.in_time.clear();
        let (mut opens, mut late) = (BTreeMap::new(), Vec::new());
        for (i, _, bars) in &fetched {
            let track = &self.tracks[*i];
            let (Ok(bars), false) = (bars, track.reference) else {
                continue;
            };
            let known = once.saved.shares.contains_key(&key(&track.id));
            let in_time = round.days.get(&track.id) == Some(&Day::InTime);
            for (n, bar) in bars.iter().enumerate() {
                let newest = n + 1 == bars.len();
                if newest && in_time {
                    once.in_time.insert(track.id.clone());
                    opens.insert(key(&track.id), bar.open_ts_ns);
                } else if known || (newest && !round.missing.contains_key(&track.id)) {
                    late.push((*i, bar.open_ts_ns));
                }
            }
        }
        // One of a basket that is over makes the day over for all.
        let over = |(id, day): (&InstrumentId, &Day)| *day == Day::Over && !skipped.contains(id);
        if self.settings.basket && round.days.iter().any(over) {
            once.in_time.clear();
            let newest = opens.iter().filter_map(|(share, open)| {
                let i = self.tracks.iter().position(|t| key(&t.id) == *share)?;
                Some((i, *open))
            });
            late.extend(newest);
            opens.clear();
        }
        let opens_of = |tracks: &[Track]| -> Vec<i64> {
            let traded = tracks.iter().filter(|t| !t.reference);
            traded.map(|t| t.last_open_ns).collect()
        };
        let before = opens_of(&self.tracks);
        let newest =
            |bars: &Result<Vec<Bar>, VenueError>| Some(bars.as_ref().ok()?.last()?.open_ts_ns);
        let wanted: Vec<_> = fetched
            .iter()
            .map(|(i, _, bars)| (*i, newest(bars)))
            .collect();
        let of_days = |(i, _, bars): &Fetched| {
            let bar = bars.as_ref().ok()?.last()?.clone();
            (!self.tracks[*i].reference).then(|| (self.tracks[*i].id.clone(), bar))
        };
        let newest_bars: BTreeMap<InstrumentId, Bar> = fetched.iter().filter_map(of_days).collect();
        if let Some(bar) = newest_bars.values().max_by_key(|bar| bar.open_ts_ns)
            && self.settings.screen.is_some()
        {
            self.strategy.leave_out(&skipped, bar);
        }
        let in_time = self
            .settings
            .once
            .as_ref()
            .is_some_and(|once| !once.in_time.is_empty());
        let orders_before: BTreeSet<String> = if self.settings.screen.is_some() {
            let open = self.broker.paper.open_orders()?.into_iter();
            open.map(|order| order.client_order_id).collect()
        } else {
            BTreeSet::new()
        };
        self.on_bars(fetched);
        // One of a day that is over was not traded, so it is no choice.
        let choice = self.strategy.take_choice();
        if let (Some(screen), true) = (&self.settings.screen, in_time) {
            let lines = match choice {
                Some(choice) => screen.tell(&choice, &newest_bars, self.clock.now_ns()),
                None => {
                    // The day still has to be noted, so a failure here only costs this line.
                    let mut placed = self.broker.paper.open_orders().unwrap_or_default();
                    placed.retain(|order| !orders_before.contains(&order.client_order_id));
                    screen.sold(&placed)
                }
            };
            for line in lines {
                self.note(line);
            }
        }
        // Otherwise the strategy has not heard yet what became of its orders.
        if opens_of(&self.tracks) != before {
            late.retain(|(i, open_ns)| self.tracks[*i].last_open_ns >= *open_ns);
            self.save_day(&days, &shares, &late, loaded_ns)?;
            self.name_missed(&late);
        }
        let waits =
            |(i, newest): &&(usize, Option<i64>)| Some(self.tracks[*i].last_open_ns) < *newest;
        let waiting = wanted.iter().filter(waits);
        let waiting = waiting.map(|(i, _)| self.tracks[*i].id.clone());
        Ok(waiting.chain(kept.iter().cloned()).collect())
    }

    /// Note what was decided on, for the next start.
    fn save_day(
        &mut self,
        days: &Days,
        shares: &str,
        late: &[(usize, i64)],
        loaded_ns: i64,
    ) -> Result<()> {
        let traded = || self.tracks.iter().filter(|t| !t.reference);
        let opens: BTreeMap<_, _> = traded().map(|t| (key(&t.id), t.last_open_ns)).collect();
        let mut orders = BTreeMap::new();
        let Some(once) = &mut self.settings.once else {
            return Ok(());
        };
        let before = once.last_start().map(|kept| &kept.orders);
        let own = format!("{}-", self.broker.prefix);
        for order in self.broker.paper.open_orders()? {
            let id = order.client_order_id;
            if id.starts_with(&own) || before.is_some_and(|before| before.contains_key(&id)) {
                orders.insert(id, order.instrument);
            }
        }
        // One that ended after the strategy placed it, and that it has not heard of: the next start tells it.
        for (instrument, untold) in &self.broker.untold {
            for one in untold {
                if matches!(one.event, ExecutionEvent::Cancelled { .. }) {
                    orders.insert(one.stored_id.clone(), instrument.clone());
                }
            }
        }
        let told_fills = self.broker.told_fills.iter();
        let told_fills = told_fills.filter(|(id, _)| orders.contains_key(*id));
        let told_fills = told_fills.map(|(id, n)| (id.clone(), *n)).collect();
        let newest_ns = opens.values().max().copied().unwrap_or(0);
        let last = last_order(
            (&self.broker.paper, &once.days),
            self.strategy.name(),
            newest_ns,
        )?;
        let last_fill = self.broker.paper.ledger().fills.last();
        let kept = Kept {
            last_fill: last_fill.map(|fill| fill.client_order_id.clone()),
            loaded_ns,
            label: once.label.clone(),
            opens: opens.clone(),
            state: self.strategy.save(),
            orders,
            told_fills,
        };
        let missed = late.iter().map(|(i, open_ns)| {
            let id = &self.tracks[*i].id;
            (key(id), day_of(id, *open_ns))
        });
        let missed: Vec<_> = missed.collect();
        days.change(|saved| {
            for (share, open_ns) in opens {
                let share = saved.shares.entry(share).or_default();
                share.decided(open_ns, last.clone());
            }
            for (share, day) in missed {
                saved.shares.entry(share).or_default().missed.push(day);
            }
            saved.strategies.insert(shares.to_string(), kept);
        })
        .context("the orders are placed, but the day could not be noted")?;
        once.saved = days.read()?;
        Ok(())
    }

    /// Say which days this start came too late for.
    fn name_missed(&mut self, late: &[(usize, i64)]) {
        let name = self.strategy.name().to_string();
        let mut texts = Vec::new();
        for (i, open_ns) in late {
            let id = &self.tracks[*i].id;
            let day = day_of(id, *open_ns);
            texts.push(format!(
                "missed {day} for {id}: this start came after the next open. That day is not traded"
            ));
        }
        if let Some(missed) = self.strategy.missed_rebalance() {
            let day = bar_time(SegmentKind::Bars1d, missed.day * DAY_NS);
            let next = if missed.made_up {
                "It is made up for now, on the closing prices of the newest day"
            } else {
                "`run --once` makes up for it on the next day that it decides on in time"
            };
            texts.push(format!(
                "the basket was to be rebalanced on {day}, which was missed. {next}"
            ));
        }
        for text in texts {
            notice::send(Notice::new(
                Kind::RunMissed,
                name.clone(),
                format!("`run --once` of {name}: {text}"),
            ));
            self.note(format!("warning: {text}"));
        }
    }

    /// Say what is left to say at the end. An error when a closing price did not come, or when the shares in
    /// `held_back` could not be decided on.
    fn sum_up(
        &mut self,
        round: &Round,
        held_back: &BTreeSet<InstrumentId>,
        wait: Wait,
    ) -> Result<()> {
        // Nothing more comes, so a share without its close does not hold this up.
        self.look_at_losses();
        let now_ns = self.clock.now_ns();
        let closed_today: Vec<_> = self
            .tracks
            .iter()
            .filter_map(|t| {
                let today = local_date(&t.id, now_ns);
                let key = (t.id.canonical(), today);
                if self.broker.holiday_open.contains(&key)
                    || self.holiday_unanswered.contains_key(&key)
                    || round.days.get(&t.id) == Some(&Day::Unclear)
                {
                    return None;
                }
                let name = closed_holiday(&t.id, today, &self.settings.holidays)?;
                Some((t.id.clone(), today, name))
            })
            .collect();
        for (id, today, name) in closed_today {
            self.note_holiday_closed(&id, today, &name);
        }
        self.note_list_ended(now_ns);
        for (id, day) in &round.days {
            if *day == Day::Unclear {
                self.note(format!(
                    "warning: it is not clear whether the market of {id} opens today: there is no price yet. Nothing \
                     was decided on it. If today is a holiday, start again after the usual close"
                ));
            }
        }
        if round.days.is_empty() && round.missing.is_empty() {
            let newest = self.tracks.iter().filter(|t| !t.reference);
            let newest = newest.map(|t| day_of(&t.id, t.last_open_ns)).max();
            self.note(format!(
                "nothing to decide: {} was decided on before, and no later day has finished. The next one ends {}",
                newest.unwrap_or_default(),
                self.next_bar_end(now_ns)
            ));
        }
        let name = self.strategy.name();
        let open = self.broker.paper.open_orders()?;
        let once = self.settings.once.as_ref();
        let own = open.iter().filter(|o| {
            once.is_some_and(|once| once.days.is_order_of(name, &o.client_order_id))
                && self.settings.symbols.contains(&o.instrument)
        });
        let own = own.count();
        if own > 0 {
            self.note(format!(
                "waiting for the next open: {own}. The next start fills them at the prices from that open"
            ));
        }
        self.list_missed();
        // The last look, for a pause that came while the orders were placed.
        self.broker.read_pause()?;
        self.report_executions();
        let skipped = if round.days.is_empty() {
            Vec::new()
        } else {
            self.skippable(round)?
        };
        let mut lacking = round.missing.clone();
        lacking.retain(|id, _| !skipped.contains(id));
        if !skipped.is_empty() && lacking.is_empty() {
            let names: Vec<String> = skipped.iter().map(ToString::to_string).collect();
            self.note(format!(
                "note: decided without {}: no closing price yet",
                names.join(", ")
            ));
        }
        if lacking.is_empty() && held_back.is_empty() {
            return Ok(());
        }
        if !held_back.is_empty() {
            lacking.extend(round.looked_at.clone());
        }
        if lacking.is_empty() {
            lacking = self.late_references(held_back);
        }
        if lacking.is_empty() {
            bail!("the finished day could not be decided on; {AGAIN}");
        }
        Err(self.not_all(round, held_back, &lacking, wait).into())
    }

    /// Shares that the rules look at without a bar of the day that `held_back` waits for. Their market can have been
    /// closed, which is only sure an hour after the close.
    fn late_references(
        &self,
        held_back: &BTreeSet<InstrumentId>,
    ) -> BTreeMap<InstrumentId, String> {
        let waiting = self.tracks.iter().filter(|t| held_back.contains(&t.id));
        let day = waiting.map(|t| local_date(&t.id, t.wanted_ns - 1)).max();
        let late = self.tracks.iter().filter(|t| {
            t.reference && day.is_some_and(|day| local_date(&t.id, t.last_open_ns) < day)
        });
        late.map(|t| {
            let why = format!(
                "the rules look at {}, which has no price for that day yet",
                t.id
            );
            (t.id.clone(), why)
        })
        .collect()
    }

    /// The error of a start that did not decide on every share.
    fn not_all(
        &self,
        round: &Round,
        held_back: &BTreeSet<InstrumentId>,
        lacking: &BTreeMap<InstrumentId, String>,
        wait: Wait,
    ) -> CliError {
        let (mut open, mut decided) = (Vec::new(), Vec::new());
        for track in self.tracks.iter().filter(|t| !t.reference) {
            let id = &track.id;
            let day = round.days.get(id);
            if self.settings.basket
                || round.missing.contains_key(id)
                || held_back.contains(id)
                || day == Some(&Day::Unclear)
            {
                open.push(id.to_string());
            } else if day != Some(&Day::Over) {
                decided.push(id.to_string());
            }
        }
        let why: Vec<_> = lacking.values().map(String::as_str).collect();
        let long = match wait.ns {
            0 => "`--wait 0s` does not wait for that".into(),
            ns => format!("That did not change within {}", in_words(ns)),
        };
        // Those that have a price and wait for the choice between all.
        let choice = if self.settings.picks && held_back.iter().any(|id| !lacking.contains_key(id))
        {
            " (`max_positions` chooses between all shares that are not held, so it needs the prices of all)"
        } else {
            ""
        };
        let others = match decided.len() {
            0 => String::new(),
            1 => ". The other share is done".into(),
            n => format!(". The other {n} shares are done"),
        };
        CliError::PricesMissing {
            message: format!(
                "{}. {long}, so nothing was decided on {}{choice}{others}; {AGAIN}",
                why.join(", "),
                open.join(", ")
            ),
            missing: lacking.keys().map(ToString::to_string).collect(),
            not_decided: open,
            // Without `--wait` the exit code is the one that scripts know.
            partly: wait.given && !decided.is_empty(),
            decided,
        }
    }

    /// Every day missed so far.
    fn list_missed(&mut self) {
        const SHOWN: usize = 10;
        let Some(once) = &self.settings.once else {
            return;
        };
        let mut lines = Vec::new();
        for id in &self.settings.symbols {
            let Some(share) = once.saved.shares.get(&key(id)) else {
                continue;
            };
            let missed = &share.missed;
            if let Some(earlier) = missed.len().checked_sub(1) {
                let from = earlier.saturating_sub(SHOWN - 1);
                let more = if from > 0 {
                    format!(" and {from} before them")
                } else {
                    String::new()
                };
                lines.push(format!(
                    "days not traded so far for {id}: {}{more}",
                    missed[from..].join(", ")
                ));
            }
        }
        for line in lines {
            self.note(line);
        }
    }
}
