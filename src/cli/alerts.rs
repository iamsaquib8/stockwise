//! Price alerts for `watch --stream`: a condition is reported once when it becomes true.

mod deliver;

use crate::cli::config::AlertSpec;
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, symbols};
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::str::FromStr;
use stockwise_types::{InstrumentId, Price, SessionState, Tick};
use stockwise_venues::LiveFeed;
use tokio::sync::mpsc::Receiver;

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

const FORMS: &str = "use `SYMBOL > PRICE`, `SYMBOL < PRICE`, `SYMBOL crosses PRICE`, \
                     `SYMBOL +N%` or `SYMBOL -N%`";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    Above(Decimal),
    Below(Decimal),
    Crosses(Decimal),
    /// Percent change since the previous close; never zero.
    Change(Decimal),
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
    let (symbol, rule) = match words.as_slice() {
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
    desktop: bool,
    webhook: bool,
    track: Track,
    last_ts: i64,
    waiting_said: bool,
    /// The user knows that the level was typed in pence.
    small_said: bool,
}

/// What to print and send for one firing.
#[derive(Debug)]
struct Event {
    message: String,
    json: serde_json::Value,
    desktop: bool,
    webhook: bool,
}

fn utc(ts_ns: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_nanos(ts_ns)
}

impl Alert {
    fn check(&mut self, tick: &Tick, prev: Option<(Price, i64)>, now_ns: i64) -> Option<Event> {
        if tick.ts_ns < self.last_ts {
            return None;
        }
        let old =
            tick.session == SessionState::Closed || now_ns.saturating_sub(tick.ts_ns) > MAX_AGE_NS;
        // An old price only says how things stood when watching began.
        if old && self.track.seen {
            return None;
        }
        let price = tick.last.as_decimal();
        if let Rule::Above(level) | Rule::Below(level) | Rule::Crosses(level) = self.rule
            && let Some(unit) = tick.instrument.unit()
            && unit.looks_small(level, tick.last)
        {
            if !std::mem::replace(&mut self.small_said, true) {
                eprintln!(
                    "warning: alert `{}` never fires: prices of {} are in {} here, not in {}, and the last one is {price}",
                    self.when,
                    self.id.symbol(),
                    unit.currency(),
                    unit.small_name().unwrap_or(unit.code()),
                );
            }
            return None;
        }
        let mut change = None;
        let fired = match self.rule {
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
                let usable = !old && tick.session == SessionState::Regular;
                let Some(prev) = close_for(tick, prev).filter(|_| usable) else {
                    // Watching has begun: what comes true later is news, not "already true".
                    if !self.track.seen {
                        self.track.seen = true;
                        self.track.armed = true;
                    }
                    return None;
                };
                if self.track.seen && tick.ts_ns.saturating_sub(self.last_ts) > NEW_SESSION_NS {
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
        Some(self.event(fired?, tick, change, old))
    }

    fn event(&self, fired: Fired, tick: &Tick, change: Option<Decimal>, old: bool) -> Event {
        let name = self.id.symbol();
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
        };
        let change = change.map_or_else(String::new, |c| {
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
        let already = if fired == Fired::AlreadyTrue {
            ", already true when watching began"
        } else {
            ""
        };
        let mut message =
            format!("ALERT: {name} {what} ({change}{price} at {time}{hours}){already}");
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
            message,
            json,
            desktop: self.desktop,
            webhook: self.webhook,
        }
    }
}

/// The alerts of one `watch --stream` run.
pub(super) struct Alerts {
    list: Vec<Alert>,
    delivery: deliver::Delivery,
}

impl Alerts {
    /// Check every configured and typed alert before the feed starts.
    pub(super) fn new(specs: &[AlertSpec], webhook: Option<&str>) -> Result<Self> {
        let mut list = Vec::with_capacity(specs.len());
        for spec in specs {
            let when = spec.when.trim();
            let (symbol, rule) = match parse(when) {
                Ok(parsed) => parsed,
                Err(why) => bail_invalid!("alert `{when}`: {why}"),
            };
            let id = match symbols::resolve(&symbol).parse::<InstrumentId>() {
                Ok(id) => id,
                Err(err) => bail_invalid!("alert `{when}`: invalid symbol `{symbol}`: {err}"),
            };
            let (mut desktop, mut webhook) = (false, false);
            for kind in &spec.notify {
                match kind.as_str() {
                    "desktop" => desktop = true,
                    "webhook" => webhook = true,
                    other => bail_invalid!(
                        "alert `{when}`: cannot notify by `{other}`; use desktop or webhook"
                    ),
                }
            }
            list.push(Alert {
                when: when.to_string(),
                id,
                rule,
                note: spec.note.clone(),
                desktop,
                webhook,
                track: Track::default(),
                last_ts: i64::MIN,
                waiting_said: false,
                small_said: false,
            });
        }
        let wanted = list.iter().any(|a| a.webhook);
        let delivery = deliver::Delivery::new(wanted.then_some(webhook).flatten(), wanted)?;
        Ok(Self { list, delivery })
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
            if alert.desktop {
                how.push(
                    if deliver::desktop_command(std::env::consts::OS, "").is_some() {
                        "desktop"
                    } else {
                        "desktop (not supported on this system)"
                    },
                );
            }
            if alert.webhook {
                how.push("webhook");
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
                let waiting = !alert.track.seen || alert.track.armed;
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
            self.delivery.send(&event);
        }
        self.delivery.reap();
    }

    /// Give deliveries already started a moment to finish.
    pub(super) async fn finish(&mut self) {
        self.delivery.finish().await;
    }
}

#[cfg(test)]
mod tests;
