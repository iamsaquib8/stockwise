//! `vault record` and `watch --stream`, both fed by one [`LiveFeed`].

use crate::cli::alerts::{Alerts, close_for};
use crate::cli::quotes::{emit_quotes, failed_with_last, quote_row};
use crate::cli::runtime::emit_segments;
use crate::cli::statusbar::{self, Row};
use crate::cli::{OutputFormat, symbols};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use stockwise_types::{InstrumentId, MarketEvent, Price, Tick};
use stockwise_vault::{SegmentKind, SegmentMeta, Vault, VaultError};
use stockwise_venues::history::set_aside_text;
use stockwise_venues::{KeylessRouter, LiveConfig, LiveFeed, MarketFeed, SymbolState, VenueError};
use tokio::sync::mpsc::Receiver;
use tokio::sync::watch;
use tokio::time::Instant;

/// Longest a tick waits in memory, so a crash loses at most this much.
const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// Flush early past this many waiting ticks.
const MAX_BATCH: usize = 10_000;
/// How often `watch --stream` saves its prices, to show when their source fails later.
const KEEP_EVERY: Duration = Duration::from_secs(60);
/// How often `watch --stream` asks for the previous closes again.
const PREV_CLOSE_EVERY: Duration = Duration::from_secs(300);

/// Keep the previous close of each symbol current, off the drawing loop.
async fn prev_closes(
    router: Arc<KeylessRouter>,
    ids: Vec<InstrumentId>,
    send: watch::Sender<BTreeMap<InstrumentId, (Price, i64)>>,
) {
    let mut known = BTreeMap::new();
    loop {
        for id in &ids {
            if let Ok((tick, Some(prev))) = router.fetch_quote_with_prev_close(id).await {
                // With the quote's time, which says the session this close belongs to.
                known.insert(id.clone(), (prev, tick.ts_ns));
            }
        }
        if send.send(known.clone()).is_err() {
            return;
        }
        tokio::time::sleep(PREV_CLOSE_EVERY).await;
    }
}

/// Save `ticks`. A damaged file of the month would refuse them, so it is moved out of the way first.
fn write_ticks(
    vault: &Vault,
    id: &InstrumentId,
    ticks: &[Tick],
) -> Result<Vec<SegmentMeta>, VaultError> {
    let failed = match vault.write_ticks(id, ticks) {
        Ok(written) => return Ok(written),
        Err(err) => err,
    };
    let kind = SegmentKind::Ticks;
    let (first, last) = ticks.iter().fold((i64::MAX, i64::MIN), |(first, last), t| {
        (first.min(t.ts_ns), last.max(t.ts_ns))
    });
    let aside = vault.set_aside_damaged(id, kind, (first, last))?;
    if aside.is_empty() {
        return Err(failed);
    }
    for aside in &aside {
        eprintln!("warning: {}", set_aside_text(id, kind, aside));
    }
    // Nothing brings these back, so the month starts anew.
    vault.forget_gone(id, kind, (first, last))?;
    vault.write_ticks(id, ticks)
}

/// What reached the vault.
#[derive(Default)]
struct Recorded {
    segments: BTreeMap<(InstrumentId, String), SegmentMeta>,
    ticks: BTreeMap<InstrumentId, u64>,
    pending: BTreeMap<InstrumentId, Vec<Tick>>,
    failure: Option<String>,
}

impl Recorded {
    fn push(&mut self, event: MarketEvent) {
        if let MarketEvent::Tick(tick) = event {
            let id = tick.instrument.clone();
            *self.ticks.entry(id.clone()).or_default() += 1;
            self.pending.entry(id).or_default().push(tick);
        }
    }

    fn waiting(&self) -> usize {
        self.pending.values().map(Vec::len).sum()
    }

    /// Write each symbol's waiting ticks; a symbol that fails keeps them for the next try.
    // ponytail: every write re-reads and rewrites the month's segment, so it slows as the
    // file grows; an appending segment format is the fix.
    fn flush(&mut self, vault: &Vault) {
        self.failure = None;
        self.pending
            .retain(|id, ticks| match write_ticks(vault, id, ticks) {
                Ok(written) => {
                    for meta in written {
                        let key = (id.clone(), meta.period.clone());
                        self.segments.insert(key, meta);
                    }
                    false
                }
                Err(err) => {
                    eprintln!("warning: {id}: vault write failed: {err}");
                    self.failure = Some(format!("{id}: {err}"));
                    true
                }
            });
    }
}

/// Write `events` to `vault` in batches until `stop` resolves, then write what is left.
async fn record_events(
    mut events: Receiver<MarketEvent>,
    vault: &Vault,
    flush_every: Duration,
    stop: impl Future<Output = ()>,
    mut on_flush: impl FnMut(),
) -> Recorded {
    let mut recorded = Recorded::default();
    let mut stop = pin!(stop);
    let mut next_flush = Instant::now() + flush_every;
    loop {
        tokio::select! {
            () = &mut stop => break,
            event = events.recv() => match event {
                Some(event) => recorded.push(event),
                None => break,
            },
            () = tokio::time::sleep_until(next_flush) => {}
        }
        // A full batch is written early, unless writes are failing.
        let full = recorded.failure.is_none() && recorded.waiting() >= MAX_BATCH;
        if full || Instant::now() >= next_flush {
            let began = Instant::now();
            recorded.flush(vault);
            on_flush();
            // Slow writes are spaced out so they do not take over the run.
            next_flush = Instant::now() + flush_every.max(began.elapsed() * 10);
        }
    }
    // Only what is queued now: a live feed never stops sending.
    for _ in 0..events.len() {
        let Ok(event) = events.try_recv() else { break };
        recorded.push(event);
    }
    recorded.flush(vault);
    recorded
}

fn summary_line(state: &SymbolState, ticks: u64) -> String {
    let mut line = format!(
        "  {}: {ticks} ticks ({} streamed, {} polled)",
        state.instrument, state.streamed, state.polled
    );
    if state.dropped > 0 {
        line.push_str(&format!(", gap: {} ticks dropped", state.dropped));
    }
    if state.stream_drops > 0 {
        line.push_str(&format!(
            ", gap: stream down {} time(s), {:.0}s polled instead",
            state.stream_drops,
            state.stream_down.as_secs_f64()
        ));
    }
    if state.outages > 0 {
        line.push_str(&format!(
            ", gap: {} outage(s), {:.0}s without quotes",
            state.outages,
            state.outage.as_secs_f64()
        ));
    }
    if state.dropped == 0 && state.outages == 0 && state.stream_drops == 0 {
        line.push_str(", no gaps");
    }
    if let Some(err) = &state.error {
        let why = symbols::plain_error(&state.instrument, err);
        line.push_str(&format!("; last error: {why}"));
    }
    line
}

fn warn(warnings: Vec<String>) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

/// Resolves on the first Ctrl+C.
async fn interrupted() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Execute `stockwise vault record`.
pub(super) async fn record(
    vault: &Vault,
    ids: &[InstrumentId],
    duration: Duration,
    format: OutputFormat,
) -> Result<()> {
    let router = Arc::new(KeylessRouter::new()?);
    let (feed, events) = LiveFeed::start(ids, router, LiveConfig::default());
    let stop = async {
        tokio::select! {
            () = interrupted() => {}
            // Every symbol gets one answer, however short the duration.
            _ = async { tokio::join!(tokio::time::sleep(duration), feed.settled()) } => {}
        }
        feed.stop();
    };
    let recorded = record_events(events, vault, FLUSH_EVERY, stop, || {
        warn(feed.take_warnings());
    })
    .await;
    warn(feed.take_warnings());

    let states = feed.states();
    let total: u64 = recorded.ticks.values().sum();
    if total == 0 {
        let errors: Vec<String> = states
            .iter()
            .filter_map(|s| {
                let err = s.error.as_ref()?;
                Some(symbols::plain_error(&s.instrument, err))
            })
            .collect();
        if !errors.is_empty() {
            bail!("vault record failed on all feeds: {}", errors.join("; "));
        }
    }
    let lines: Vec<String> = states
        .iter()
        .map(|s| {
            let ticks = recorded.ticks.get(&s.instrument).copied().unwrap_or(0);
            summary_line(s, ticks)
        })
        .collect();
    let mut summary = format!(
        "recorded {total} ticks into {}\n{}",
        vault.root().display(),
        lines.join("\n")
    );
    // Machine formats keep stdout to the segment list.
    if format != OutputFormat::Human {
        eprintln!("{summary}");
        summary.clear();
    }
    let segments: Vec<SegmentMeta> = recorded.segments.into_values().collect();
    emit_segments(format, &segments, &summary)?;
    if let Some(failure) = recorded.failure {
        bail!("vault record could not write every tick: {failure}");
    }
    Ok(())
}

fn take_bse_listing_warning(
    warned: &mut BTreeSet<InstrumentId>,
    id: &InstrumentId,
) -> Option<String> {
    let note = stockwise_venues::symbols::bse_listing_warning(id, None, false)?;
    warned.insert(id.clone()).then_some(note)
}

/// Whether asking again cannot help.
fn is_permanent(err: &VenueError) -> bool {
    matches!(err, VenueError::NotFound(_) | VenueError::Unsupported(_))
}

/// Execute `stockwise watch --stream`: redraw every `interval` until Ctrl+C.
pub(super) async fn watch_stream(
    router: KeylessRouter,
    ids: &[InstrumentId],
    interval: Duration,
    format: OutputFormat,
    mut alerts: Alerts,
) -> Result<()> {
    let ids = &alerts.with_symbols(ids);
    let config = LiveConfig {
        poll_interval: interval,
        ..LiveConfig::default()
    };
    let router = Arc::new(router);
    let (feed, mut events) = LiveFeed::start(ids, router.clone(), config);
    // Only alerts look at every tick; the table is drawn from the state.
    if alerts.is_empty() {
        events.close();
    }
    alerts.announce();
    alerts.follow(&router, interval);
    let (send, mut closes) = watch::channel(BTreeMap::new());
    tokio::spawn(prev_closes(router, ids.to_vec(), send));
    let mut stop = pin!(interrupted());
    tokio::select! {
        () = &mut stop => return Ok(()),
        _ = async { tokio::join!(feed.settled(), closes.changed()) } => {}
    }
    // With no such symbol anywhere there is nothing to wait for.
    let hopeless = ids.iter().all(|id| {
        feed.state(id)
            .and_then(|s| s.error)
            .is_some_and(|e| is_permanent(&e))
    });
    let mut quoted = false;
    let mut first = true;
    let mut bse_warned = BTreeSet::new();
    let mut next_keep = Instant::now();
    loop {
        // Often enough for a price to show when the source fails, without writing at every redraw.
        let keep = Instant::now() >= next_keep;
        if keep {
            next_keep = Instant::now() + KEEP_EVERY;
        }
        let mut rows = Vec::with_capacity(ids.len());
        let mut warnings = feed.take_warnings();
        for id in ids {
            let Some(state) = feed.state(id) else {
                continue;
            };
            if let Some(err) = state.error {
                let now = chrono::Utc::now().timestamp();
                let seen = state.latest.map(|tick| Row::quoted(id, &tick, None, now));
                let (row, warning) = failed_with_last(id, &err, seen, now);
                warnings.push(warning);
                rows.push(row);
            } else if let Some(tick) = state.latest {
                let prev = close_for(&tick, closes.borrow().get(id).copied());
                rows.push(quote_row(id, &tick, prev));
                if let Some(note) = take_bse_listing_warning(&mut bse_warned, id) {
                    warnings.push(note);
                }
                if keep {
                    let now = chrono::Utc::now().timestamp();
                    statusbar::keep_quote(id, &tick, prev, now);
                }
                quoted = true;
            }
        }
        emit_quotes(format, &rows, &warnings, first)?;
        first = false;
        alerts.run(&feed, &mut events, &closes.borrow(), format);
        if hopeless {
            bail!("no symbol could be quoted");
        }
        tokio::select! {
            () = &mut stop => {
                // A second Ctrl+C leaves without waiting for deliveries.
                tokio::select! {
                    () = alerts.finish() => {}
                    () = interrupted() => {}
                }
                if quoted {
                    return Ok(());
                }
                bail!("no symbol was ever quoted");
            }
            () = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use stockwise_types::{Price, Qty, SessionState};
    use stockwise_venues::SymbolStatus;
    use tokio::sync::{mpsc, oneshot};

    fn event(id: &InstrumentId, second: i64) -> MarketEvent {
        MarketEvent::Tick(Tick {
            instrument: id.clone(),
            ts_ns: 1_700_000_000_000_000_000 + second * 1_000_000_000,
            last: Price::from_mantissa(100 + second, 0).unwrap(),
            size: Qty::new(Decimal::ONE),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
    }

    fn stored(root: &std::path::Path, id: &InstrumentId) -> usize {
        let vault = Vault::open(root).unwrap();
        vault.read_ticks(id, i64::MIN, i64::MAX).unwrap().len()
    }

    #[test]
    fn a_close_is_only_used_for_its_own_session() {
        let id: InstrumentId = "AAPL".parse().unwrap();
        let MarketEvent::Tick(tick) = event(&id, 0) else {
            unreachable!()
        };
        let close = Price::from_mantissa(100, 0).unwrap();
        let quoted = |hours_ago: i64| Some((close, tick.ts_ns - hours_ago * 3_600_000_000_000));
        assert_eq!(close_for(&tick, quoted(0)), Some(close));
        assert_eq!(close_for(&tick, quoted(1)), Some(close));
        // Just after the open, with a quote from before it: its close is a day too old.
        assert_eq!(close_for(&tick, quoted(17)), None);
    }

    #[test]
    fn bse_listing_warning_is_emitted_once_per_symbol() {
        let mut warned = BTreeSet::new();
        let bse: InstrumentId = "RELIANCE.BO".parse().unwrap();
        let other_bse: InstrumentId = "TCS.BO".parse().unwrap();
        let nse: InstrumentId = "INFY.NS".parse().unwrap();

        assert!(take_bse_listing_warning(&mut warned, &nse).is_none());
        let first = take_bse_listing_warning(&mut warned, &bse).unwrap();
        assert!(first.contains("RELIANCE.BO"), "{first}");
        assert!(take_bse_listing_warning(&mut warned, &bse).is_none());
        let second = take_bse_listing_warning(&mut warned, &other_bse).unwrap();
        assert!(second.contains("TCS.BO"), "{second}");
        assert!(take_bse_listing_warning(&mut warned, &other_bse).is_none());
    }

    #[test]
    fn only_a_missing_symbol_ends_a_stream() {
        assert!(is_permanent(&VenueError::NotFound("404".into())));
        assert!(!is_permanent(&VenueError::Timeout("yahoo".into())));
    }

    #[test]
    fn a_dropped_stream_is_a_gap_even_when_polls_worked() {
        let mut state = SymbolState {
            instrument: "COINBASE:BTC-USD".parse().unwrap(),
            status: SymbolStatus::Polling,
            stale: false,
            error: None,
            latest: None,
            streamed: 3,
            polled: 2,
            dropped: 0,
            outages: 0,
            outage: Duration::ZERO,
            stream_error: None,
            stream_drops: 1,
            stream_down: Duration::from_secs(12),
        };
        let line = summary_line(&state, 5);
        assert!(
            line.ends_with("stream down 1 time(s), 12s polled instead"),
            "{line}"
        );
        state.stream_drops = 0;
        assert!(summary_line(&state, 5).ends_with("no gaps"));
    }

    #[tokio::test]
    async fn batches_in_one_period_accumulate_and_survive_a_kill() {
        let root = std::env::temp_dir().join(format!("sw-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let id: InstrumentId = "COINBASE:BTC-USD".parse().unwrap();
        let every = Duration::from_millis(20);

        let (send, events) = mpsc::channel(8);
        let vault = Vault::open(&root).unwrap();
        let (flushed, first_flush) = oneshot::channel();
        let mut flushed = Some(flushed);
        send.send(event(&id, 1)).await.unwrap();
        {
            let run = record_events(events, &vault, every, std::future::pending(), || {
                if let Some(done) = flushed.take() {
                    let _ = done.send(());
                }
            });
            // Dropping the recorder after its first flush stands in for a crash.
            tokio::select! {
                _ = run => panic!("recorder stopped on its own"),
                _ = first_flush => {}
            }
        }
        assert_eq!(stored(&root, &id), 1);

        let (send, events) = mpsc::channel(8);
        let (stop, stopped) = oneshot::channel::<()>();
        send.send(event(&id, 2)).await.unwrap();
        let run = record_events(
            events,
            &vault,
            every,
            async {
                let _ = stopped.await;
            },
            || {},
        );
        let feed = async {
            tokio::time::sleep(every * 3).await;
            // Queued when the stop arrives, so only the final flush can write it.
            send.send(event(&id, 3)).await.unwrap();
            stop.send(()).unwrap();
        };
        let (recorded, ()) = tokio::join!(run, feed);
        assert_eq!(recorded.ticks[&id], 2);
        assert_eq!(recorded.segments.len(), 1);
        assert_eq!(stored(&root, &id), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_damaged_file_is_kept_aside_and_recording_goes_on() {
        let root = std::env::temp_dir().join(format!("sw-record-damaged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let id: InstrumentId = "COINBASE:BTC-USD".parse().unwrap();
        let vault = Vault::open(&root).unwrap();
        let mut recorded = Recorded::default();
        recorded.push(event(&id, 1));
        recorded.flush(&vault);
        let path = vault.list_segments(None).unwrap()[0].rel_path.clone();
        std::fs::write(root.join(path), b"half a file").unwrap();

        recorded.push(event(&id, 2));
        recorded.flush(&vault);
        assert_eq!(recorded.failure, None);
        assert_eq!(stored(&root, &id), 1);
        let kept = std::fs::read_dir(root.join("set-aside")).unwrap();
        let kept: Vec<_> = kept.map(|e| std::fs::read(e.unwrap().path())).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].as_ref().unwrap(), b"half a file");
        let _ = std::fs::remove_dir_all(&root);
    }
}
