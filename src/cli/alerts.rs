//! Alerts: price conditions and triggers of `watch --stream`, and the messages about paper orders,
//! risk limits and price feeds that any command sends.

pub(super) mod commands;
mod deliver;
mod notify;
mod once;
mod triggers;

#[cfg(test)]
pub(super) use self::deliver::address;
pub(super) use self::deliver::{MAX_NEWS_CHARS, Target};
use self::notify::{Notifier, Resolve};
pub(super) use self::once::notes_path;
use self::triggers::{Data, Indicator, Need};
use crate::cli::config::AlertSpec;
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, symbols};
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use stockwise_bus::{Kind, Notice, hours, notice};
use stockwise_types::{InstrumentId, Price, SessionState, Tick};
use stockwise_venues::{KeylessRouter, LiveFeed, OsKeyring, VenueError};
use tokio::sync::mpsc::{self, Receiver};

/// A price older than this never fires. Wide enough for feeds delayed by 15 minutes.
const MAX_AGE_NS: i64 = 20 * 60 * 1_000_000_000;

/// `prev`, a close and the time of the quote it came with, if it belongs to `tick`'s session.
pub(super) fn close_for(tick: &Tick, prev: Option<(Price, i64)>) -> Option<Price> {
    stockwise_venues::close_for(tick.ts_ns, prev)
}

/// A silence this long is a new session, which arms a percent alert again.
const NEW_SESSION_NS: i64 = 6 * 3600 * 1_000_000_000;
/// How far back past the level (0.1% of it) a price must go before the alert is armed again.
const REARM_GAP: Decimal = dec!(0.001);

/// How far back imbalance must go before its alert is armed again.
const IMBALANCE_GAP: Decimal = dec!(0.05);

const FORMS: &str = "use `SYMBOL > PRICE`, `SYMBOL < PRICE`, `SYMBOL crosses PRICE`, \
                     `SYMBOL +N%`, `SYMBOL -N%`, `SYMBOL spread > 0.5%`, \
                     `SYMBOL imbalance > 0.6` or an indicator such as `SYMBOL rsi(14) > 70`";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    Above(Decimal),
    Below(Decimal),
    Crosses(Decimal),
    /// Percent change since the previous close; never zero.
    Change(Decimal),
    /// Bid to ask in percent, above or below.
    Spread(bool, Decimal),
    /// Order book imbalance from -1 to 1, above or below.
    Imbalance(bool, Decimal),
    /// A condition of the rule language; see [`Indicator`].
    Indicator,
}

/// The symbol as typed and the rule.
fn parse(when: &str) -> Result<(String, Rule), String> {
    let spaced = when.replace('>', " > ").replace('<', " < ");
    let words: Vec<&str> = spaced.split_whitespace().collect();
    let price = |raw: &str| match Decimal::from_str(raw) {
        Ok(level) if level > Decimal::ZERO => Ok(level),
        _ => Err(format!(
            "`{raw}` is not a price above zero (no commas or currency signs)"
        )),
    };
    let above = |op: &str| match op {
        ">" => Ok(true),
        "<" => Ok(false),
        _ => Err(format!("`{op}` is not understood; use > or <")),
    };
    let (symbol, rule) = match words.as_slice() {
        [symbol, what, op, level] if what.eq_ignore_ascii_case("spread") => {
            let percent = level
                .strip_suffix('%')
                .and_then(|p| Decimal::from_str(p).ok())
                .filter(|p| *p > Decimal::ZERO)
                .ok_or_else(|| format!("`{level}` is not a spread such as 0.5%"))?;
            (symbol, Rule::Spread(above(op)?, percent))
        }
        [symbol, what, op, level] if what.eq_ignore_ascii_case("imbalance") => {
            let level = Decimal::from_str(level)
                .ok()
                .filter(|l| l.abs() < Decimal::ONE)
                .ok_or_else(|| format!("`{level}` is not an imbalance between -1 and 1"))?;
            (symbol, Rule::Imbalance(above(op)?, level))
        }
        [symbol, first, rest @ ..]
            if (rest.len() >= 2 || first.contains('('))
                && first.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '(') =>
        {
            (symbol, Rule::Indicator)
        }
        [symbol, op, level] => {
            let rule = match op.to_ascii_lowercase().as_str() {
                ">" => Rule::Above(price(level)?),
                "<" => Rule::Below(price(level)?),
                "crosses" => Rule::Crosses(price(level)?),
                _ => return Err(format!("`{op}` is not understood; {FORMS}")),
            };
            (symbol, rule)
        }
        [symbol, change] => {
            let percent = change
                .strip_suffix('%')
                .filter(|p| p.starts_with(['+', '-']))
                .and_then(|p| Decimal::from_str(p).ok())
                .filter(|p| !p.is_zero() && *p > dec!(-100) && *p <= dec!(10000))
                .ok_or_else(|| format!("`{change}` is not a change such as +5% or -5%; {FORMS}"))?;
            (symbol, Rule::Change(percent))
        }
        _ => return Err(FORMS.to_string()),
    };
    Ok(((*symbol).to_string(), rule))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fired {
    Now,
    AlreadyTrue,
}

/// What an alert remembers between prices.
#[derive(Debug, Clone, Copy, Default)]
struct Track {
    seen: bool,
    armed: bool,
    /// For `crosses`: whether the price was last above the level.
    above: Option<bool>,
}

impl Track {
    /// A threshold: `met` is the condition, `reset` is far enough back to arm it again.
    fn threshold(&mut self, met: bool, reset: bool) -> Option<Fired> {
        if !self.seen {
            self.seen = true;
            self.armed = !met;
            return met.then_some(Fired::AlreadyTrue);
        }
        if self.armed && met {
            self.armed = false;
            return Some(Fired::Now);
        }
        self.armed |= reset;
        None
    }

    fn cross(&mut self, price: Decimal, level: Decimal) -> Option<Fired> {
        let side = (price != level).then_some(price > level);
        let beyond = (price - level).abs() >= level * REARM_GAP;
        let Some(last) = self.above else {
            self.above = side;
            self.armed = true;
            return None;
        };
        if !self.armed && !beyond {
            return None;
        }
        let crossed = side.is_some_and(|s| s != last);
        if crossed {
            self.above = side;
            self.armed = beyond;
        } else {
            self.armed = true;
        }
        crossed.then_some(Fired::Now)
    }
}

struct Alert {
    when: String,
    id: InstrumentId,
    rule: Rule,
    note: Option<String>,
    targets: Vec<Target>,
    indicator: Option<Indicator>,
    track: Track,
    /// The time of the last price, bar or book judged.
    last_ts: i64,
    waiting_said: bool,
    /// Said once why this alert cannot fire.
    cannot_said: bool,
    /// A quote with a bid and an ask has been seen.
    quoted_both: bool,
    /// The user knows that the level was typed in pence.
    small_said: bool,
    /// Checked by `alert check`, which sees one price now and then instead of all of them.
    once: bool,
    /// Why the last check could not judge it.
    problem: Option<String>,
}

/// What to print and send for one firing.
#[derive(Debug)]
struct Event {
    message: String,
    json: serde_json::Value,
    notice: Notice,
    targets: Vec<Target>,
}

fn utc(ts_ns: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_nanos(ts_ns)
}

impl Alert {
    /// Read one alert of the settings.
    fn read(spec: &AlertSpec) -> Result<Self> {
        let when = spec.when.trim();
        let (symbol, rule) = match parse(when) {
            Ok(parsed) => parsed,
            Err(why) => bail_invalid!("alert `{when}`: {why}"),
        };
        let indicator = if rule == Rule::Indicator {
            let rest = when.split_once(char::is_whitespace).map_or("", |(_, r)| r);
            match Indicator::parse(rest) {
                Ok(indicator) => Some(indicator),
                Err(why) => bail_invalid!("alert `{when}`: {why}; or {FORMS}"),
            }
        } else {
            None
        };
        let id = match symbols::resolve(&symbol).parse::<InstrumentId>() {
            Ok(id) => id,
            Err(err) => bail_invalid!("alert `{when}`: invalid symbol `{symbol}`: {err}"),
        };
        let mut targets = Vec::new();
        for name in &spec.notify {
            match Target::parse(name) {
                Ok(target) => targets.push(target),
                Err(why) => bail_invalid!("alert `{when}`: {why}"),
            }
        }
        Ok(Self {
            when: when.to_string(),
            id,
            rule,
            note: spec.note.clone(),
            targets,
            indicator,
            track: Track::default(),
            last_ts: i64::MIN,
            waiting_said: false,
            cannot_said: false,
            quoted_both: false,
            small_said: false,
            once: false,
            problem: None,
        })
    }

    fn check(&mut self, tick: &Tick, prev: Option<(Price, i64)>, now_ns: i64) -> Option<Event> {
        if tick.ts_ns < self.last_ts {
            return None;
        }
        let old =
            tick.session == SessionState::Closed || now_ns.saturating_sub(tick.ts_ns) > MAX_AGE_NS;
        // An old price only says how things stood when watching began. Between two starts of
        // `alert check` it can be news, but each price only once.
        let is_new = self.once && tick.ts_ns > self.last_ts;
        if self.track.seen && !is_new && (old || self.once) {
            return None;
        }
        let price = tick.last.as_decimal();
        if let Rule::Above(level) | Rule::Below(level) | Rule::Crosses(level) = self.rule
            && self.typed_small(level, &tick.instrument, tick.last)
        {
            return None;
        }
        let mut change = None;
        let mut spread = None;
        let fired = match self.rule {
            // Judged on bars and books, which come from [`Alerts::take_data`].
            Rule::Indicator | Rule::Imbalance(..) => return None,
            Rule::Spread(above, level) => {
                let Some(percent) = triggers::spread_pct(tick) else {
                    if !self.quoted_both {
                        self.cannot(&format!(
                            "{} quotes have no bid and ask, so there is no spread to watch",
                            self.id.symbol()
                        ));
                    }
                    return None;
                };
                self.quoted_both = true;
                spread = Some(percent);
                let gap = level / dec!(10);
                let (met, reset) = if above {
                    (percent > level, percent <= level - gap)
                } else {
                    (percent < level, percent >= level + gap)
                };
                self.track.threshold(met, reset)
            }
            Rule::Above(level) => self
                .track
                .threshold(price > level, price <= level - level * REARM_GAP),
            Rule::Below(level) => self
                .track
                .threshold(price < level, price >= level + level * REARM_GAP),
            Rule::Crosses(level) => {
                let fired = self.track.cross(price, level);
                self.track.seen |= self.track.above.is_some();
                fired
            }
            Rule::Change(percent) => {
                let usable = (self.once || !old) && tick.session == SessionState::Regular;
                let Some(prev) = close_for(tick, prev).filter(|_| usable) else {
                    // Watching has begun: what comes true later is news, not "already true".
                    if !self.track.seen {
                        self.track.seen = true;
                        self.track.armed = true;
                    }
                    return None;
                };
                let new_session = if self.once {
                    // The time between two starts says nothing. Coins have no sessions.
                    let day = |ts_ns| hours::session_day(&tick.instrument, ts_ns);
                    !tick.instrument.is_crypto_pair() && day(tick.ts_ns) != day(self.last_ts)
                } else {
                    tick.ts_ns.saturating_sub(self.last_ts) > NEW_SESSION_NS
                };
                if self.track.seen && new_session {
                    self.track.armed = true;
                }
                let prev = prev.as_decimal();
                let level = prev * (Decimal::ONE + percent / Decimal::ONE_HUNDRED);
                let gap = level * REARM_GAP;
                change = crate::cli::statusbar::change_pct(price, prev);
                let (met, reset) = if percent > Decimal::ZERO {
                    (price >= level, price <= level - gap)
                } else {
                    (price <= level, price >= level + gap)
                };
                self.track.threshold(met, reset)
            }
        };
        self.last_ts = tick.ts_ns;
        Some(self.event(fired?, tick, change.or(spread), old))
    }

    /// Whether `level` was typed in pence, while prices are in pounds here. The user is told once.
    fn typed_small(&mut self, level: Decimal, priced: &InstrumentId, last: Price) -> bool {
        let Some(unit) = priced.unit().filter(|unit| unit.looks_small(level, last)) else {
            return false;
        };
        let why = format!(
            "prices of {} are in {} here, not in {}, and the last one is {}",
            self.id.symbol(),
            unit.currency(),
            unit.small_name().unwrap_or(unit.code()),
            last.as_decimal(),
        );
        if !std::mem::replace(&mut self.small_said, true) && !self.once {
            eprintln!("warning: alert `{}` never fires: {why}", self.when);
        }
        self.problem = Some(why);
        true
    }

    /// Say once why this alert will not fire.
    fn cannot(&mut self, why: &str) {
        self.problem = Some(why.to_string());
        if !std::mem::replace(&mut self.cannot_said, true) && !self.once {
            notice::warn(format!("warning: alert `{}` cannot fire: {why}", self.when));
        }
    }

    /// Judge an indicator on the finished bars or an imbalance on the book.
    fn check_data(&mut self, data: &Data) -> Option<Event> {
        match data {
            Data::Failed(e @ (VenueError::Unsupported(_) | VenueError::NotFound(_))) => {
                let why = match self.rule {
                    Rule::Imbalance(..) => format!(
                        "there is no order book for {}; only Binance and Coinbase symbols such as \
                         COINBASE:BTC-USD have one",
                        self.id.symbol()
                    ),
                    _ => e.to_string(),
                };
                self.cannot(&why);
                None
            }
            // The feed says when a connection is lost; the next fetch may work.
            Data::Failed(_) => None,
            Data::Bars(bars) => {
                let indicator = self.indicator.as_ref()?;
                let last = bars.last()?;
                if last.open_ts_ns <= self.last_ts {
                    return None;
                }
                let level = indicator.watched.price_level();
                if level.is_some_and(|level| self.typed_small(level, &last.instrument, last.close))
                {
                    return None;
                }
                let indicator = self.indicator.as_ref()?;
                let judged = indicator.watched.at_each(bars);
                if !matches!(judged[..], [.., Some(_)]) {
                    let why = format!(
                        "it needs {} bars and {} has {}",
                        indicator.watched.warmup(),
                        self.id.symbol(),
                        bars.len()
                    );
                    self.cannot(&why);
                    return None;
                }
                // Several bars can finish between two fetches. At the start only the last counts.
                let first = self.last_ts == i64::MIN;
                let unseen = bars.partition_point(|bar| bar.open_ts_ns <= self.last_ts);
                self.last_ts = last.open_ts_ns;
                let since = if first { bars.len() - 1 } else { unseen };
                let mut fired = None;
                for (bar, holds) in bars.iter().zip(judged).skip(since) {
                    let Some(holds) = holds else { continue };
                    if let Some(now) = self.track.threshold(holds, !holds) {
                        fired = Some((now, bar));
                    }
                }
                let (fired, last) = fired?;
                let indicator = self.indicator.as_ref()?;
                let day = utc(last.open_ts_ns).format(if indicator.minute {
                    "%Y-%m-%d %H:%M UTC"
                } else {
                    "%Y-%m-%d"
                });
                let kind = if indicator.minute { "minute" } else { "daily" };
                let what = format!(
                    "{} on the {kind} bar of {day} (close {})",
                    indicator.text,
                    last.close.as_decimal()
                );
                let price = last.close.as_decimal();
                let ts_ns = last.close_ts_ns;
                Some(self.finish(fired, &what, price, ts_ns))
            }
            Data::Book(book) => {
                let Rule::Imbalance(above, level) = self.rule else {
                    return None;
                };
                let (ratio, bids, asks) = triggers::imbalance(book)?;
                // A book of offers only has no bid.
                let best = book.bids.first().or(book.asks.first())?;
                let best = best.price.as_decimal();
                // Near -1 and 1 the whole gap would be out of reach.
                let (met, reset) = if above {
                    let gap = IMBALANCE_GAP.min((level + Decimal::ONE) / dec!(2));
                    (ratio > level, ratio <= level - gap)
                } else {
                    let gap = IMBALANCE_GAP.min((Decimal::ONE - level) / dec!(2));
                    (ratio < level, ratio >= level + gap)
                };
                let fired = self.track.threshold(met, reset)?;
                let side = if above { "above" } else { "below" };
                let what = format!(
                    "order book imbalance is {side} {level} ({}: {} bid, {} offered, at {})",
                    ratio.round_dp(4).normalize(),
                    bids.normalize(),
                    asks.normalize(),
                    utc(book.ts_ns).format("%H:%M UTC")
                );
                Some(self.finish(fired, &what, best, book.ts_ns))
            }
        }
    }

    fn event(&self, fired: Fired, tick: &Tick, change: Option<Decimal>, old: bool) -> Event {
        let price = tick.last.as_decimal();
        let what = match self.rule {
            Rule::Above(level) => format!("is above {level}"),
            Rule::Below(level) => format!("is below {level}"),
            Rule::Crosses(level) if self.track.above == Some(true) => {
                format!("crossed above {level}")
            }
            Rule::Crosses(level) => format!("crossed below {level}"),
            Rule::Change(p) if p > Decimal::ZERO => {
                format!("is up {p}% or more since the previous close")
            }
            Rule::Change(p) => format!("is down {}% or more since the previous close", p.abs()),
            Rule::Spread(above, level) => {
                format!(
                    "spread is {} {level}%",
                    if above { "above" } else { "below" }
                )
            }
            // These are worded in [`Self::check_data`].
            Rule::Imbalance(..) | Rule::Indicator => String::new(),
        };
        let change = change.map_or_else(String::new, |c| {
            if matches!(self.rule, Rule::Spread(..)) {
                return format!("spread {}%, ", c.round_dp(6).normalize());
            }
            let sign = if c > Decimal::ZERO { "+" } else { "" };
            format!("{sign}{c}%, ")
        });
        let at = utc(tick.ts_ns);
        let hours = match tick.session {
            SessionState::PreMarket => ", pre-market",
            SessionState::PostMarket => ", after hours",
            _ => "",
        };
        let time = if old {
            format!(
                "{} UTC, the last price there is",
                at.format("%Y-%m-%d %H:%M")
            )
        } else {
            at.format("%H:%M UTC").to_string()
        };
        let what = format!("{what} ({change}{price} at {time}{hours})");
        self.finish(fired, &what, price, tick.ts_ns)
    }

    fn finish(&self, fired: Fired, what: &str, price: Decimal, ts_ns: i64) -> Event {
        let at = utc(ts_ns);
        let already = if fired == Fired::AlreadyTrue {
            if self.once {
                ", already true at the first check"
            } else {
                ", already true when watching began"
            }
        } else {
            ""
        };
        let mut message = format!("ALERT: {} {what}{already}", self.id.symbol());
        if let Some(note) = &self.note {
            message.push_str(&format!(" - {note}"));
        }
        let json = serde_json::json!({
            "event": "alert",
            "condition": self.when,
            "symbol": self.id.to_string(),
            "price": price.to_string(),
            "time": at.to_rfc3339_opts(SecondsFormat::Secs, true),
            "already_true": fired == Fired::AlreadyTrue,
            "note": self.note,
            "message": message,
        });
        Event {
            notice: told(&json),
            message,
            json,
            targets: self.targets.clone(),
        }
    }
}

/// The message about an event, from its JSON.
fn told(event: &serde_json::Value) -> Notice {
    let text = |name: &str| event[name].as_str().unwrap_or_default();
    let mut notice = Notice::new(Kind::Alert, text("symbol"), text("message"));
    for name in [
        "condition",
        "symbol",
        "price",
        "time",
        "already_true",
        "note",
    ] {
        notice = notice.with(name, event[name].clone());
    }
    notice
}

/// The alerts of one `watch --stream` run.
pub(super) struct Alerts {
    list: Vec<Alert>,
    notifier: Option<Notifier>,
    data: Option<Receiver<(usize, Data)>>,
}

impl Alerts {
    /// Check every configured and typed alert before the feed starts.
    pub(super) fn new(specs: &[AlertSpec], webhook: Option<&str>) -> Result<Self> {
        let mut list = Vec::with_capacity(specs.len());
        let mut addresses = HashMap::new();
        for spec in specs {
            let alert = Alert::read(spec)?;
            for &target in &alert.targets {
                // A missing or wrong address is said now, not when the alert fires.
                if let Entry::Vacant(slot) = addresses.entry(target) {
                    match resolve(target, webhook) {
                        Ok(address) => slot.insert(address),
                        Err(why) => bail_invalid!("alert `{}`: {why}", alert.when),
                    };
                }
            }
            list.push(alert);
        }
        let notifier = (!addresses.is_empty()).then(|| {
            let resolve: Resolve = Arc::new(move |target| {
                let found = addresses.get(&target).cloned();
                found.ok_or_else(|| format!("no address for {}", target.name()))
            });
            Notifier::start(resolve)
        });
        Ok(Self {
            list,
            notifier,
            data: None,
        })
    }

    /// Start fetching the bars and order books the triggers need.
    pub(super) fn follow(&mut self, router: &Arc<KeylessRouter>, every: Duration) {
        let (send, data) = mpsc::channel(32);
        for (index, alert) in self.list.iter().enumerate() {
            let need = match (&alert.indicator, alert.rule) {
                (Some(indicator), _) => Need::Bars(Box::new(indicator.clone())),
                (None, Rule::Imbalance(..)) => Need::Book,
                _ => continue,
            };
            let id = alert.id.clone();
            let router = Arc::clone(router);
            tokio::spawn(triggers::follow(
                router,
                index,
                id,
                need,
                every,
                send.clone(),
            ));
        }
        self.data = Some(data);
    }

    fn take_data(&mut self) -> Vec<Event> {
        let mut fired = Vec::new();
        let Some(data) = &mut self.data else {
            return fired;
        };
        while let Ok((index, data)) = data.try_recv() {
            if let Some(alert) = self.list.get_mut(index) {
                fired.extend(alert.check_data(&data));
            }
        }
        fired
    }

    pub(super) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// `ids` followed by the symbols only the alerts name.
    pub(super) fn with_symbols(&self, ids: &[InstrumentId]) -> Vec<InstrumentId> {
        let mut all = ids.to_vec();
        for alert in &self.list {
            if !all.contains(&alert.id) {
                all.push(alert.id.clone());
            }
        }
        all
    }

    /// Say on stderr which alerts are running.
    pub(super) fn announce(&self) {
        if self.list.is_empty() {
            return;
        }
        eprintln!(
            "alerts active (checked while this command runs; a restart may report one again):"
        );
        for alert in &self.list {
            let mut how = vec!["screen"];
            for target in &alert.targets {
                let desktop = deliver::desktop_command(std::env::consts::OS, "").is_some();
                how.push(match target {
                    Target::Desktop if !desktop => "desktop (not supported on this system)",
                    other => other.name(),
                });
            }
            eprintln!("  {} -> {}", alert.when, how.join(", "));
        }
    }

    fn evaluate(
        &mut self,
        tick: &Tick,
        closes: &BTreeMap<InstrumentId, (Price, i64)>,
        now_ns: i64,
    ) -> Vec<Event> {
        let prev = closes.get(&tick.instrument).copied();
        self.list
            .iter_mut()
            .filter(|a| a.id == tick.instrument)
            .filter_map(|a| a.check(tick, prev, now_ns))
            .collect()
    }

    /// Check every tick since the last call, then the newest of each symbol.
    pub(super) fn run(
        &mut self,
        feed: &LiveFeed,
        events: &mut Receiver<stockwise_types::MarketEvent>,
        closes: &BTreeMap<InstrumentId, (Price, i64)>,
        format: OutputFormat,
    ) {
        if self.list.is_empty() {
            return;
        }
        let now = Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let mut fired = Vec::new();
        for _ in 0..events.len() {
            let Ok(event) = events.try_recv() else { break };
            if let stockwise_types::MarketEvent::Tick(tick) = event {
                fired.extend(self.evaluate(&tick, closes, now));
            }
        }
        fired.extend(self.take_data());
        let ids = self.with_symbols(&[]);
        for id in ids {
            let Some(state) = feed.state(&id) else {
                continue;
            };
            if state.stale || state.error.is_some() {
                continue;
            }
            let Some(tick) = state.latest else { continue };
            fired.extend(self.evaluate(&tick, closes, now));
            for alert in self.list.iter_mut().filter(|a| a.id == id) {
                let waiting = !matches!(alert.rule, Rule::Indicator | Rule::Imbalance(..))
                    && (!alert.track.seen || alert.track.armed);
                if waiting && !alert.waiting_said && now - tick.ts_ns > MAX_AGE_NS {
                    alert.waiting_said = true;
                    eprintln!(
                        "note: alert `{}` waits for a current price; the last one is from {} UTC",
                        alert.when,
                        utc(tick.ts_ns).format("%Y-%m-%d %H:%M")
                    );
                }
            }
        }
        for event in fired {
            // `--json` and `--csv` keep stdout to the quote rows.
            match format {
                OutputFormat::Human => println!("{}", event.message),
                OutputFormat::Json => eprintln!("{}", event.json),
                OutputFormat::Csv => eprintln!("{}", event.message),
            }
            if let Some(notifier) = &self.notifier {
                notifier.sender().send(event.notice, event.targets);
            }
        }
    }

    /// Give deliveries already started a moment to finish.
    pub(super) async fn finish(&mut self) {
        if let Some(notifier) = self.notifier.take() {
            let _ = tokio::task::spawn_blocking(move || drop(notifier)).await;
        }
    }
}

/// The saved address of `target`: the environment, the settings (webhook) or the keyring.
fn resolve(target: Target, webhook: Option<&str>) -> Result<deliver::Address, String> {
    let env = std::env::var(notify::variable(target))
        .ok()
        .filter(|v| !v.trim().is_empty());
    let config = webhook.filter(|_| target == Target::Webhook);
    notify::lookup(target, env, config.map(str::to_string), &OsKeyring)
}

/// How long to wait for a keyring that may be asking a user who is not there.
const KEYRING: Duration = Duration::from_secs(20);

/// Sends one message at a time and says whether it arrived, for a command that has to know.
pub(super) struct Courier(Resolve);

impl Courier {
    /// `webhook` is the one of the user's own settings.
    pub(super) fn new(webhook: Option<String>) -> Self {
        Self::with(Arc::new(move |target| resolve(target, webhook.as_deref())))
    }

    pub(super) fn with(resolve: Resolve) -> Self {
        Self(resolve)
    }

    /// `id` is the same when a message is sent again. The error never quotes the address.
    pub(super) async fn send(
        &self,
        target: Target,
        notice: Notice,
        id: &str,
    ) -> Result<(), String> {
        let (found, address) = tokio::sync::oneshot::channel();
        let resolve = Arc::clone(&self.0);
        // On a thread of its own: the program can end while the keyring still waits.
        std::thread::spawn(move || found.send(resolve(target)));
        let address = match tokio::time::timeout(KEYRING, address).await {
            Ok(Ok(address)) => address?,
            Ok(Err(_)) => return Err("its address could not be read".into()),
            Err(_) => return Err("the keyring did not answer".into()),
        };
        let sent = deliver::deliver(&address, &notice, id).await;
        sent.map_err(|failure| failure.why)
    }
}

/// Send what happens (paper orders, risk limits, price feeds) to the targets of `notify` until the
/// returned value is dropped. A wrong setting only warns: it must not stop a command that trades.
pub(super) fn listen(names: &[String], webhook: Option<String>) -> Option<Notifier> {
    let mut targets = Vec::new();
    for name in names {
        match Target::parse(name) {
            Ok(target) => targets.push(target),
            Err(why) => notice::warn(format!("warning: `notify` in stockwise.toml: {why}")),
        }
    }
    if targets.is_empty() {
        return None;
    }
    let notifier = Notifier::start(Arc::new(move |target| resolve(target, webhook.as_deref())));
    let sender = notifier.sender();
    notice::watch_account(&crate::cli::paper::db_path());
    let account = crate::cli::account::current().name;
    notice::listen(Box::new(move |told| {
        let told = match &account {
            Some(name) if told.kind.is_about_an_account() => told.of_account(name),
            _ => told,
        };
        sender.send(told, targets.clone());
    }));
    Some(notifier)
}

#[cfg(test)]
pub(in crate::cli) mod tests;
