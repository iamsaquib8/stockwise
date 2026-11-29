//! `alert watch` — a loop that checks price alerts while their market is
//! open and notifies once per trigger — and `notify`, which shows and tests
//! the notification channels.

use super::worker::Feed;
use super::*;
use crate::alerts::alert_market;
use crate::clock;
use crate::daemon::Shutdown;
use crate::notify::{Channel, Message, Notifier};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// Remembers which alerts already fired, across restarts.
const WATCH_STATE: &str = "alert_watch.json";

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Fired {
    /// Exchange-local date of the last notification.
    last: NaiveDate,
    /// The condition has been false since the last notification.
    armed: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct WatchState {
    fired: HashMap<String, Fired>,
    /// Last observation per alert id (crossing-mode alerts fire only on a
    /// change from false to true).
    #[serde(default)]
    seen: HashMap<String, bool>,
    /// Last completed session checked per alert id, for catching up on
    /// crosses missed while nothing ran.
    #[serde(default)]
    checked_through: HashMap<String, NaiveDate>,
}

impl WatchState {
    /// Whether an alert whose condition is `hit` should notify now. An alert
    /// notifies when its condition becomes true, re-arms once the condition
    /// has been false, and notifies at most once a day. A `per_session`
    /// condition (today's change or volume) also re-arms with each new
    /// session, since nothing checks it between the close and the next open.
    fn should_notify(&mut self, key: &str, hit: bool, today: NaiveDate) -> bool {
        self.should_notify_with(key, hit, today, false)
    }

    fn should_notify_with(
        &mut self,
        key: &str,
        hit: bool,
        today: NaiveDate,
        per_session: bool,
    ) -> bool {
        self.should_notify_caught_up(key, hit, today, per_session, false)
    }

    fn should_notify_caught_up(
        &mut self,
        key: &str,
        hit: bool,
        today: NaiveDate,
        per_session: bool,
        caught_up: bool,
    ) -> bool {
        if (per_session || caught_up)
            && let Some(f) = self.fired.get_mut(key)
            && f.last != today
        {
            f.armed = true;
        }
        match (hit, self.fired.get_mut(key)) {
            (true, None) => {
                self.fired.insert(
                    key.to_string(),
                    Fired {
                        last: today,
                        armed: false,
                    },
                );
                true
            }
            (true, Some(f)) if f.armed && f.last != today => {
                *f = Fired {
                    last: today,
                    armed: false,
                };
                true
            }
            (true, Some(_)) => false,
            (false, Some(f)) => {
                f.armed = true;
                false
            }
            (false, None) => false,
        }
    }

    /// Restore an alert's entry from before a trigger that couldn't be sent.
    fn undo(&mut self, key: &str, previous: Option<Fired>) {
        match previous {
            Some(f) => {
                self.fired.insert(key.to_string(), f);
            }
            None => {
                self.fired.remove(key);
            }
        }
    }

    /// Restore `fired`, `seen`, and `checked_through` when a trigger couldn't
    /// be delivered.
    fn undo_trigger(&mut self, t: &Trigger) {
        self.undo(&t.key, t.previous);
        if let Some(prev) = t.prev_seen {
            match prev {
                Some(v) => {
                    self.seen.insert(t.key.clone(), v);
                }
                None => {
                    self.seen.remove(&t.key);
                }
            }
        }
        if let Some(prev) = t.prev_checked_through {
            match prev {
                Some(d) => {
                    self.checked_through.insert(t.key.clone(), d);
                }
                None => {
                    self.checked_through.remove(&t.key);
                }
            }
        }
    }

    /// Forget alerts that were removed.
    fn retain(&mut self, keys: &[String]) {
        self.fired.retain(|k, _| keys.contains(k));
        self.seen.retain(|k, _| keys.contains(k));
        self.checked_through.retain(|k, _| keys.contains(k));
    }

    /// Move entries kept under the pre-id key (symbol, condition, number,
    /// date) to every matching alert's id, so upgrading re-sends nothing.
    fn migrate(&mut self, alerts: &[crate::alerts::Alert]) {
        for a in alerts {
            if let Some(f) = self.fired.get(&a.legacy_key()).cloned() {
                self.fired.entry(a.id.clone()).or_insert(f);
            }
        }
        for a in alerts {
            self.fired.remove(&a.legacy_key());
        }
    }

    /// A crossing-mode alert fires only when the previous observation was
    /// false; the first observation only records.
    fn crossed(&mut self, key: &str, hit: bool) -> bool {
        let before = self.seen.insert(key.to_string(), hit);
        hit && before == Some(false)
    }
}

fn alert_key(a: &crate::alerts::Alert) -> String {
    if a.id.is_empty() {
        a.legacy_key()
    } else {
        a.id.clone()
    }
}

/// Most sessions caught up after a gap in checking.
const MAX_CATCH_UP: usize = 10;

/// The date a notification counts against. A per-session alert (today's
/// change or volume) re-arms with the quote's own session, not the wall
/// clock: on a weekend the quote still describes Friday, and a crypto
/// quote's day turns over at Yahoo's midnight, not at midnight in `-m`'s
/// time zone.
fn rearm_date(
    condition: crate::alerts::AlertCondition,
    data: &crate::alerts::MarketData,
    today: NaiveDate,
) -> NaiveDate {
    if condition.per_session() {
        data.traded.unwrap_or(today)
    } else {
        today
    }
}

fn is_due(symbol: &str, now: DateTime<Utc>) -> bool {
    alert_market(symbol).is_none_or(|m| clock::is_open(m, now))
}

/// Longest sleep while every watched market is closed.
const MAX_IDLE_WAIT: Duration = Duration::from_secs(1800);

/// How long to sleep when nothing is due: until the earliest next open of
/// the markets the alerts trade on, in chunks of at most 30 minutes.
fn wait_for_open(markets: &[Market], now: DateTime<Utc>, interval: Duration) -> Duration {
    markets
        .iter()
        .filter_map(|m| clock::next_open(*m, now))
        .min()
        .and_then(|t| (t - now).to_std().ok())
        .unwrap_or(interval)
        .clamp(interval.min(MAX_IDLE_WAIT), MAX_IDLE_WAIT)
}

struct Trigger {
    /// Watch-state key and its entry before this trigger, to undo the
    /// "already notified" mark if the notification can't be delivered.
    key: String,
    previous: Option<Fired>,
    prev_seen: Option<Option<bool>>,
    prev_checked_through: Option<Option<NaiveDate>>,
    symbol: String,
    /// The condition in words (English: notifications aren't localized).
    condition: String,
    price: Option<f64>,
    currency: Option<String>,
    /// The indicator reading for technical alerts, e.g. "RSI 28.4".
    reading: Option<String>,
}

impl Trigger {
    fn text(&self) -> String {
        let mut text = format!("{} {}", self.symbol, self.condition);
        if let Some(price) = self.price {
            text.push_str(&format!(
                " — now {}",
                plain_price(price, self.currency.as_deref())
            ));
        }
        if let Some(reading) = &self.reading {
            text.push_str(&format!(" ({reading})"));
        }
        text
    }
}

fn plain_price(price: f64, currency: Option<&str>) -> String {
    format!("{}{:.2}", market::currency_symbol(currency), price)
}

/// The notification for a pass's triggers. High priority for routing, but
/// held in quiet hours: a crypto or FX alert at 03:00 arrives in the morning.
fn trigger_message(triggers: &[Trigger]) -> Option<Message> {
    let msg = match triggers {
        [] => return None,
        [t] => Message::new(format!("StockWise alert: {}", t.text()), ""),
        many => Message::new(
            format!("StockWise: {} alerts triggered", many.len()),
            many.iter()
                .map(Trigger::text)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    };
    Some(
        msg.with_priority(crate::notify::Priority::High)
            .held_in_quiet_hours(),
    )
}

/// The result of one pass over the alerts.
struct Pass {
    /// Alerts configured.
    total: usize,
    /// Alerts whose market was open (all of them with `--once`).
    due: usize,
    /// Markets the alerts trade on (round-the-clock symbols excluded).
    markets: Vec<Market>,
    triggers: Vec<Trigger>,
}

/// One pass over the alerts that are due (all of them if `all`).
async fn check_alerts(
    feed: &mut Feed,
    state: &mut WatchState,
    market: Market,
    now: DateTime<Utc>,
    all: bool,
    verbose: bool,
) -> Result<Pass> {
    let store = AlertStore::load()?;
    state.migrate(&store.alerts);
    let keys: Vec<String> = store.alerts.iter().map(alert_key).collect();
    state.retain(&keys);
    let mut markets = Vec::new();
    for m in store.alerts.iter().filter_map(|a| alert_market(&a.symbol)) {
        if !markets.contains(&m) {
            markets.push(m);
        }
    }
    let due: Vec<&crate::alerts::Alert> = store
        .alerts
        .iter()
        .filter(|a| all || is_due(&a.symbol, now))
        .collect();
    let mut pass = Pass {
        total: store.alerts.len(),
        due: due.len(),
        markets,
        triggers: Vec::new(),
    };
    if due.is_empty() {
        return Ok(pass);
    }
    let mut symbols: Vec<&str> = due.iter().map(|a| a.symbol.as_str()).collect();
    symbols.sort();
    symbols.dedup();
    let client = feed.client().await?;
    let quotes = views::quotes_with_off_market(client, &symbols).await?.0;
    // Daily bars once per symbol per check, for the technical conditions.
    let due_alerts: Vec<crate::alerts::Alert> = due.iter().map(|a| (*a).clone()).collect();
    let data = views::alert_data(client, &due_alerts, &quotes, now).await;

    for alert in due {
        let d = data.get(&alert.symbol).cloned().unwrap_or_default();
        let condition = alert.describe(crate::i18n::Lang::En);
        let today = clock::session_date(alert_market(&alert.symbol).unwrap_or(market), now);
        let key = alert_key(alert);
        // A price level needs a live price: not while its market is closed
        // (yesterday's close would re-announce an old level) and not from a
        // quote that stopped updating.
        if alert.condition.is_level()
            && let Err(why) = d.price_is_usable(now.timestamp())
        {
            if verbose {
                println!(
                    "  {} {} {} — {}, skipped",
                    "·".dimmed(),
                    alert.symbol.cyan(),
                    condition,
                    why
                );
            }
            continue;
        }
        let reading = alert.evaluate_now(&d);
        // Crosses on sessions completed since the last check (the worker
        // was off, the laptop asleep) still notify, once.
        let mut caught_up: Option<(NaiveDate, crate::alerts::Reading)> = None;
        let mut prev_checked_through = None;
        if alert.condition.is_cross() {
            prev_checked_through = Some(state.checked_through.get(&key).copied());
            let last = crate::alerts::Alert::last_completed_session(&d);
            if let Some(since) = state.checked_through.get(&key).copied()
                && let Some((day, missed)) = alert.missed_cross(&d, since, MAX_CATCH_UP)
                && Some(day) != d.today
                // Already announced live on that session's bar.
                && state.fired.get(&key).is_none_or(|f| f.last < day)
            {
                caught_up = Some((day, missed));
            }
            if let Some(last) = last {
                state.checked_through.insert(key.clone(), last);
            }
        }
        let caught_up_day = caught_up.map(|(day, _)| day);
        let reading = match (reading, caught_up) {
            (_, Some((_, missed))) => Some(crate::alerts::Reading {
                hit: true,
                ..missed
            }),
            (r, None) => r,
        };
        let caught_up = caught_up_day;
        let Some(reading) = reading else {
            // Past results with the next date not known yet: re-arm, so the
            // next quarter's date notifies again.
            if alert.needs_results() {
                state.should_notify(&key, false, today);
            }
            if verbose {
                let why = if alert.condition.is_price() {
                    "no live price"
                } else if alert.needs_results() {
                    "no upcoming results date"
                } else {
                    "not enough data"
                };
                println!(
                    "  {} {} {} — {}, skipped",
                    "?".yellow(),
                    alert.symbol.cyan(),
                    condition,
                    why
                );
            }
            continue;
        };
        let mut hit = reading.hit;
        let mut prev_seen = None;
        if alert.mode == crate::alerts::AlertMode::Cross && alert.condition.is_level() {
            prev_seen = Some(state.seen.get(&key).copied());
            hit = state.crossed(&key, hit);
        }
        let price = d
            .price
            .filter(|p| p.is_finite() && *p > 0.0)
            .or_else(|| d.bars.as_ref().and_then(|b| b.close.last().copied()));
        let currency = d.currency.clone();
        let mut reading_text = alert.reading_text(&reading);
        if let Some(day) = caught_up {
            let note = format!("crossed on the {} close", day.format("%d %b"));
            reading_text = Some(match reading_text {
                Some(r) => format!("{r}; {note}"),
                None => note,
            });
        }
        let previous = state.fired.get(&key).copied();
        let fire = state.should_notify_caught_up(
            &key,
            hit,
            rearm_date(alert.condition, &d, today),
            alert.condition.per_session(),
            caught_up.is_some(),
        );
        if verbose {
            let status = if fire {
                "TRIGGERED".red().bold().to_string()
            } else if hit {
                "triggered (already notified)".yellow().to_string()
            } else {
                "waiting".dimmed().to_string()
            };
            println!(
                "  {} {} | Now: {}{} | {}",
                alert.symbol.cyan(),
                alert.describe(crate::i18n::lang()),
                price.map_or_else(
                    || "N/A".to_string(),
                    |p| format_price(p, currency.as_deref())
                ),
                reading_text
                    .as_deref()
                    .map(|r| format!(" | {r}"))
                    .unwrap_or_default(),
                status
            );
        }
        if fire {
            pass.triggers.push(Trigger {
                key,
                previous,
                prev_seen,
                prev_checked_through,
                symbol: alert.symbol.clone(),
                condition,
                price,
                currency,
                reading: reading_text,
            });
        }
    }
    Ok(pass)
}

/// `alert watch`: check alerts every `interval` seconds while their market
/// is open; notify each trigger once. `once` runs a single pass over every
/// alert regardless of market hours (for cron).
/// Alert checking for the background worker: the same pass `alert watch`
/// runs, with the notified-state kept between passes.
pub(crate) struct AlertWatcher {
    feed: Feed,
    state: WatchState,
    notifier: Notifier,
}

impl AlertWatcher {
    pub(crate) fn load() -> Result<Self> {
        Ok(Self {
            feed: Feed::default(),
            state: crate::store::load(WATCH_STATE)?,
            notifier: Notifier::from_env(),
        })
    }

    /// One pass over alerts whose market is open; returns the number of new
    /// triggers (each already notified).
    pub(crate) async fn pass(&mut self, market: Market) -> Result<usize> {
        let pass = check_alerts(
            &mut self.feed,
            &mut self.state,
            market,
            Utc::now(),
            false,
            false,
        )
        .await?;
        self.feed.succeeded();
        report_triggers(&pass.triggers, &mut self.state, market, &self.notifier).await;
        crate::store::save(WATCH_STATE, &self.state)?;
        Ok(pass.triggers.len())
    }
}

pub async fn cmd_alert_watch(interval: u64, once: bool, market: Market) -> Result<()> {
    let interval = Duration::from_secs(interval);
    let notifier = Notifier::from_env();
    let mut state: WatchState = crate::store::load(WATCH_STATE)?;
    let mut feed = Feed::default();

    if once {
        print_header("Alert Watch — single pass");
        // A cron run after the quiet hours sends what they held.
        notifier.flush_held().await;
        let now = Utc::now();
        let pass = check_alerts(&mut feed, &mut state, market, now, true, true).await?;
        if pass.total == 0 {
            println!("  {}", NO_ALERTS.dimmed());
        } else {
            if pass.triggers.is_empty() {
                println!("\n  {}", "No new triggers.".dimmed());
            }
            report_triggers(&pass.triggers, &mut state, market, &notifier).await;
        }
        crate::store::save(WATCH_STATE, &state)?;
        println!();
        return Ok(());
    }

    let mut shutdown = Shutdown::install("Alert state is saved after every check.");
    print_header("Alert Watch");
    println!(
        "  Checking every {}s while each alert's market is open (NSE 09:15–15:30 IST, NYSE 09:30–16:00 ET).",
        interval.as_secs()
    );
    let channels = notifier.config().channels();
    if channels.is_empty() {
        println!(
            "  {} No notification channels configured — triggers print here only. See {}.",
            "→".dimmed(),
            "stockwise notify".cyan()
        );
    } else {
        let names: Vec<String> = channels.iter().map(Channel::to_string).collect();
        println!("  Notifications: {}", names.join(", "));
    }
    println!("  {} Press Ctrl+C to stop.\n", "→".dimmed());

    let mut passes = 0u32;
    let mut idle_note: Option<String> = None;
    loop {
        if shutdown.requested() {
            println!("\n  {} Alert watch stopped.", "✓".green());
            return Ok(());
        }
        // Notices held for quiet hours go out once they end.
        notifier.flush_held().await;
        let now = Utc::now();
        let pass = tokio::select! {
            r = check_alerts(&mut feed, &mut state, market, now, false, false) => Some(r),
            _ = shutdown.wait() => None,
        };
        let Some(pass) = pass else { continue };
        let wait = match pass {
            Ok(pass) => {
                feed.succeeded();
                report_triggers(&pass.triggers, &mut state, market, &notifier).await;
                if let Err(e) = crate::store::save(WATCH_STATE, &state) {
                    eprintln!("  {} Could not save {}: {:#}", "!".yellow(), WATCH_STATE, e);
                }
                if pass.total == 0 {
                    note_once(
                        &mut idle_note,
                        "No alerts yet — add one with `stockwise alert add`; watching for new ones.",
                    );
                    interval
                } else if pass.due == 0 {
                    let next = pass
                        .markets
                        .iter()
                        .filter_map(|m| {
                            clock::next_open(*m, now).map(|t| clock::format_local(*m, t))
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    note_once(
                        &mut idle_note,
                        &format!("Markets closed — next open: {}.", next),
                    );
                    wait_for_open(&pass.markets, now, interval)
                } else {
                    idle_note = None;
                    passes += 1;
                    if passes.is_multiple_of(15) {
                        println!(
                            "  {} [{}] {} alert(s) checked, all quiet",
                            "●".dimmed(),
                            clock::local(market, now).format("%H:%M:%S"),
                            pass.due
                        );
                    }
                    interval
                }
            }
            Err(e) => {
                let wait = feed.failed();
                eprintln!(
                    "  {} [{}] Check failed: {:#} — retrying in {}s",
                    "!".yellow(),
                    clock::local(market, Utc::now()).format("%H:%M:%S"),
                    e,
                    wait.as_secs()
                );
                wait
            }
        };
        // The check may have run past the end of the quiet hours: send what
        // they held now, and otherwise wake when they end, so it goes out
        // then rather than at the next market open.
        notifier.flush_held().await;
        let wait = notifier
            .config()
            .quiet
            .and_then(|q| q.until_end(chrono::Local::now().time()))
            .map_or(wait, |left| wait.min(left + Duration::from_secs(1)));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.wait() => {}
        }
    }
}

fn note_once(last: &mut Option<String>, note: &str) {
    if last.as_deref() != Some(note) {
        println!("  {} {}", "→".dimmed(), note);
        *last = Some(note.to_string());
    }
}

/// Print and send the triggers. If every configured channel failed, the
/// triggers are un-marked so the next check tries again.
async fn report_triggers(
    triggers: &[Trigger],
    state: &mut WatchState,
    market: Market,
    notifier: &Notifier,
) {
    if triggers.is_empty() {
        return;
    }
    let now = clock::local(market, Utc::now()).format("%H:%M:%S");
    for t in triggers {
        let price = t
            .price
            .map(|p| format!(" — now {}", format_price(p, t.currency.as_deref()).bold()))
            .unwrap_or_default();
        let reading = t
            .reading
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        println!(
            "  {} [{}] {} {}{}{}",
            "⚠".yellow().bold(),
            now,
            t.symbol.cyan().bold(),
            t.condition,
            price,
            reading
        );
    }
    if let Some(msg) = trigger_message(triggers) {
        if notifier.is_enabled()
            && let Some(q) = notifier.config().quiet
            && notifier.config().holds(&msg, chrono::Local::now().time())
        {
            println!(
                "  {} Quiet hours ({}): notification held until they end.",
                "☾".dimmed(),
                q
            );
        }
        if notifier.send_logged(&msg).await {
            crate::digest::log_alerts(&triggers.iter().map(Trigger::text).collect::<Vec<_>>());
        } else {
            for t in triggers {
                state.undo_trigger(t);
            }
            eprintln!("  ! Not delivered — will try again at the next check.");
        }
    }
}

/// `notify` (status) and `notify test`.
pub async fn cmd_notify(action: &str) -> Result<()> {
    let notifier = Notifier::from_env();
    let cfg = notifier.config();
    print_header("Notifications");
    for channel in Channel::ALL {
        match cfg.destination(channel) {
            Some(dest) if cfg.channels().contains(&channel) => {
                let route = cfg
                    .routes
                    .get(&channel)
                    .map(|p| format!(" ({} priority and up)", p.label()))
                    .unwrap_or_default();
                println!(
                    "  {} {:<9} {}{}",
                    "✓".green(),
                    channel,
                    dest,
                    route.dimmed()
                )
            }
            _ => println!(
                "  {} {:<9} {}",
                "·".dimmed(),
                channel,
                "not configured".dimmed()
            ),
        }
    }
    if let Some(q) = cfg.quiet {
        println!(
            "  {} Quiet hours {} — alerts and notices below high priority wait until they end",
            "☾".dimmed(),
            q
        );
    }
    for p in &cfg.problems {
        println!("  {} {}", "!".yellow(), p);
    }

    if cfg.channels().is_empty() {
        if action == "test" && !cfg.problems.is_empty() {
            bail!("No channel is fully configured — fix the problems above.");
        }
        println!("\n  Set any of these environment variables to turn a channel on:\n");
        for (var, what) in crate::notify::ENV_VARS {
            println!("    {:<28} {}", var.bold(), what.dimmed());
        }
        println!(
            "\n  Then run {} to send a test message. Alerts ({}) and the intraday daemon use every configured channel.\n",
            "stockwise notify test".cyan(),
            "stockwise alert watch".cyan()
        );
        return Ok(());
    }
    if action != "test" {
        println!(
            "\n  {} Run {} to send a test message.\n",
            "→".dimmed(),
            "stockwise notify test".cyan()
        );
        return Ok(());
    }

    println!();
    let results = notifier
        .send(
            &Message::new(
                "StockWise test notification",
                "If you can read this, StockWise can reach you here.",
            )
            .with_priority(crate::notify::Priority::High),
        )
        .await;
    let mut failed = 0;
    for (channel, result) in &results {
        match result {
            Ok(()) => println!("  {} {:<9} sent", "✓".green(), channel),
            Err(e) => {
                failed += 1;
                println!("  {} {:<9} {:#}", "✗".red(), channel, e);
            }
        }
    }
    println!();
    if failed > 0 {
        bail!("{} of {} channel(s) failed.", failed, results.len());
    }
    if !cfg.problems.is_empty() {
        bail!("Sent, but some channels are misconfigured — see the problems above.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, d).unwrap()
    }

    #[test]
    fn an_alert_notifies_once_until_it_rearms() {
        let mut s = WatchState::default();
        assert!(!s.should_notify("a", false, day(21)));
        assert!(s.should_notify("a", true, day(21)));
        // Still above the level: no repeat.
        assert!(!s.should_notify("a", true, day(21)));
        assert!(!s.should_notify("a", true, day(22)));
        // Dips back, crosses again the same day: still quiet (once a day).
        assert!(!s.should_notify("a", false, day(22)));
        assert!(s.should_notify("a", true, day(23)));
        assert!(!s.should_notify("a", false, day(23)));
        assert!(!s.should_notify("a", true, day(23)));
    }

    #[test]
    fn per_session_alerts_rearm_each_session() {
        let mut s = WatchState::default();
        // +3% all of day 21: one notification.
        assert!(s.should_notify_with("c", true, day(21), true));
        assert!(!s.should_notify_with("c", true, day(21), true));
        // Up 3% again on the 22nd, never seen false in between: notifies.
        assert!(s.should_notify_with("c", true, day(22), true));
        assert!(!s.should_notify_with("c", true, day(22), true));
        // A level alert in the same spot stays quiet until it re-arms.
        assert!(s.should_notify("l", true, day(21)));
        assert!(!s.should_notify("l", true, day(22)));
    }

    #[test]
    fn an_undelivered_trigger_fires_again() {
        let mut s = WatchState::default();
        let previous = s.fired.get("a").copied();
        assert!(s.should_notify("a", true, day(21)));
        s.undo("a", previous);
        assert!(s.should_notify("a", true, day(21)));
        // Undo restores a re-armed entry too.
        s.should_notify("a", false, day(22));
        let previous = s.fired.get("a").copied();
        assert!(s.should_notify("a", true, day(23)));
        s.undo("a", previous);
        assert!(s.should_notify("a", true, day(23)));
    }

    #[test]
    fn long_intervals_do_not_break_the_idle_wait() {
        let sat = clock::at(
            Market::In,
            day(24),
            chrono::NaiveTime::from_hms_opt(9, 10, 0).unwrap(),
        );
        assert_eq!(
            wait_for_open(&[Market::In], sat, Duration::from_secs(3600)),
            MAX_IDLE_WAIT
        );
    }

    #[test]
    fn watch_keys_of_old_alerts_do_not_change() {
        let mut store = AlertStore::default();
        store.add("TCS.NS", AlertCondition::Above, 4200.0);
        store.add("TCS.NS", AlertCondition::RsiBelow, 30.0);
        let created = store.alerts[0].created_at.clone();
        // The pre-id key (still used to migrate old state) is unchanged.
        assert_eq!(
            store.alerts[0].legacy_key(),
            format!("TCS.NS|above|4200|{created}")
        );
        assert_eq!(
            store.alerts[1].legacy_key(),
            format!("TCS.NS|rsi-below|30|{created}|14")
        );
        // State is keyed by the id now.
        assert_eq!(alert_key(&store.alerts[0]), store.alerts[0].id);
        assert_ne!(alert_key(&store.alerts[0]), alert_key(&store.alerts[1]));
    }

    #[test]
    fn removed_alerts_are_forgotten() {
        let mut s = WatchState::default();
        s.should_notify("a", true, day(21));
        s.should_notify("b", true, day(21));
        s.retain(&["b".to_string()]);
        assert!(s.fired.contains_key("b") && !s.fired.contains_key("a"));
        // A re-added alert with the same key fires again.
        assert!(s.should_notify("a", true, day(21)));
    }

    #[test]
    fn alerts_are_due_only_while_their_market_is_open() {
        // 10:00 IST on Wed 21 Oct 2026 = 00:30 ET: NSE open, NYSE closed.
        let t = clock::at(
            Market::In,
            day(21),
            chrono::NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        );
        assert!(is_due("TCS.NS", t));
        assert!(!is_due("AAPL", t));
        assert!(is_due("BTC-USD", t));
        // Dussehra: NSE closed all day.
        let holiday = clock::at(
            Market::In,
            day(20),
            chrono::NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        );
        assert!(!is_due("TCS.NS", holiday));
    }

    #[test]
    fn closed_markets_sleep_until_the_open_within_bounds() {
        let interval = Duration::from_secs(60);
        // 09:10 IST → 5 minutes to the NSE open.
        let t = clock::at(
            Market::In,
            day(21),
            chrono::NaiveTime::from_hms_opt(9, 10, 0).unwrap(),
        );
        assert_eq!(
            wait_for_open(&[Market::In], t, interval),
            Duration::from_secs(300)
        );
        // Saturday: capped at 30 minutes.
        let sat = clock::at(
            Market::In,
            day(24),
            chrono::NaiveTime::from_hms_opt(9, 10, 0).unwrap(),
        );
        assert_eq!(
            wait_for_open(&[Market::In, Market::Us], sat, interval),
            Duration::from_secs(1800)
        );
    }

    #[test]
    fn several_triggers_become_one_message() {
        let t = |s: &str| Trigger {
            key: s.into(),
            previous: None,
            prev_seen: None,
            prev_checked_through: None,
            symbol: s.into(),
            condition: "above 100.00".into(),
            price: Some(101.5),
            currency: Some("INR".into()),
            reading: None,
        };
        let one = trigger_message(&[t("TCS.NS")]).unwrap();
        assert_eq!(
            one.title,
            "StockWise alert: TCS.NS above 100.00 — now ₹101.50"
        );
        let rsi = Trigger {
            condition: "RSI(14) below 30".into(),
            reading: Some("RSI 28.4".into()),
            ..t("INFY.NS")
        };
        assert_eq!(
            trigger_message(&[rsi]).unwrap().title,
            "StockWise alert: INFY.NS RSI(14) below 30 — now ₹101.50 (RSI 28.4)"
        );
        let two = trigger_message(&[t("TCS.NS"), t("INFY.NS")]).unwrap();
        assert_eq!(two.title, "StockWise: 2 alerts triggered");
        assert_eq!(two.body.lines().count(), 2);
        assert!(trigger_message(&[]).is_none());
        // Routed as high priority, but held in quiet hours (#121).
        for m in [&one, &two] {
            assert_eq!(m.priority, crate::notify::Priority::High);
            assert!(m.quiet_hold);
        }
    }

    #[test]
    fn friday_s_move_is_not_announced_again_over_the_weekend() {
        use crate::alerts::{Alert, AlertCondition, MarketData};
        let mut store = AlertStore::default();
        store.add("HDFCBANK.NS", AlertCondition::ChangeBelow, -3.0);
        let alert: &Alert = &store.alerts[0];
        let friday = day(21);
        let quote = |today| MarketData {
            change_percent: Some(-3.5),
            today: Some(today),
            traded: Some(friday),
            ..Default::default()
        };
        // Friday: the move is live.
        assert!(alert.evaluate(&quote(friday)).unwrap().hit);
        // Saturday, Sunday and Monday before the open: the quote is still
        // Friday's, so there is no reading and nothing to notify.
        for d in [day(22), day(23), day(24)] {
            assert!(alert.evaluate(&quote(d)).is_none(), "{d}");
        }
        // Level alerts read the live price whatever the day.
        store.add("HDFCBANK.NS", AlertCondition::Below, 1500.0);
        let level = MarketData {
            price: Some(1400.0),
            today: Some(day(22)),
            traded: Some(friday),
            ..Default::default()
        };
        assert!(store.alerts[1].evaluate(&level).unwrap().hit);
    }

    #[test]
    fn crypto_alert_does_not_rearm_at_midnight_in_the_market_zone() {
        use crate::alerts::{AlertCondition, MarketData};
        // The quote's day is the same before and after midnight IST (which
        // falls at 18:30 UTC): one notification, not two.
        let data = MarketData {
            change_percent: Some(6.0),
            traded: Some(day(21)),
            ..Default::default()
        };
        let mut s = WatchState::default();
        let rearm = |today| rearm_date(AlertCondition::ChangeAbove, &data, today);
        assert!(s.should_notify_with("btc", true, rearm(day(21)), true));
        // 00:30 IST: the wall-clock date is now the 22nd.
        assert!(!s.should_notify_with("btc", true, rearm(day(22)), true));
        // Yahoo's day turns over: a new quote date re-arms it.
        let next = MarketData {
            traded: Some(day(22)),
            ..data
        };
        assert!(s.should_notify_with(
            "btc",
            true,
            rearm_date(AlertCondition::ChangeAbove, &next, day(22)),
            true
        ));
        // A level alert still counts by the wall clock.
        assert_eq!(rearm_date(AlertCondition::Above, &next, day(23)), day(23));
    }

    #[test]
    fn crossing_mode_needs_a_false_observation_first() {
        let mut s = WatchState::default();
        // Added while already above: quiet.
        assert!(!s.crossed("x", true));
        assert!(!s.crossed("x", true));
        assert!(!s.crossed("x", false));
        assert!(s.crossed("x", true));
        assert!(!s.crossed("x", true));
    }

    #[test]
    fn notified_state_moves_from_the_old_key_to_the_id() {
        let mut a =
            crate::alerts::Alert::new("TCS.NS", crate::alerts::AlertCondition::Above, 10.0, None);
        a.id = "a000000000001".into();
        let mut s = WatchState::default();
        s.fired.insert(
            a.legacy_key(),
            Fired {
                last: day(21),
                armed: false,
            },
        );
        s.migrate(std::slice::from_ref(&a));
        assert!(s.fired.contains_key(&a.id));
        assert!(!s.fired.contains_key(&a.legacy_key()));
        assert!(!s.should_notify(&alert_key(&a), true, day(21)));
    }

    #[test]
    fn undo_trigger_restores_seen_and_checked_through_and_caught_up_rearms() {
        let mut s = WatchState::default();
        assert!(!s.crossed("k", false));
        let prev_seen = Some(s.seen.get("k").copied());
        let prev_checked = Some(s.checked_through.get("k").copied());
        s.checked_through.insert("k".into(), day(20));
        assert!(s.crossed("k", true));
        let previous = s.fired.get("k").copied();
        assert!(s.should_notify_caught_up("k", true, day(20), false, false));

        let t = Trigger {
            key: "k".into(),
            previous,
            prev_seen,
            prev_checked_through: prev_checked,
            symbol: "TCS.NS".into(),
            condition: "above ₹100".into(),
            price: Some(101.0),
            currency: Some("INR".into()),
            reading: None,
        };
        s.undo_trigger(&t);
        assert_eq!(s.seen.get("k").copied(), Some(false));
        assert_eq!(s.checked_through.get("k").copied(), None);
        assert!(s.crossed("k", true));

        // Caught-up cross re-arms even if `f.armed` was false from an earlier session.
        s.fired.insert(
            "c".into(),
            Fired {
                last: day(15),
                armed: false,
            },
        );
        assert!(s.should_notify_caught_up("c", true, day(19), false, true));
    }
}
