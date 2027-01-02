//! Live async terminal desk runner wired to `KeylessRouter` and `PaperBackplane`.

use crate::RestoreGuard;
use crate::app::{DeskCommand, DeskState, DeskTab};
use crate::feeds::DeskFeeds;
use crate::look::SavedLook;
use crate::marks::ChartTrade;
use crate::status::Tone;
use crate::ui;
use anyhow::{Context, Result};
use ratatui::crossterm::event::{self, Event};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stockwise_bus::hours::session_day;
use stockwise_bus::{Clock, Kind, Notice, WallClock, notice};
use stockwise_engine::fill::{order_type_of, stop_mistake};
use stockwise_engine::{
    CostModel, EngineError, OpenOrder, OrderSize, PaperBackplane, SplitCheck, price_jumped,
};
use stockwise_types::{
    Bar, ExecutionEvent, Fill, InstrumentId, MarketEvent, OrderBookL2, OrderIntent, OrderType,
    Price, Qty, RiskLimits, SessionState, Side, Split, StartingCash, Tick, TimeInForce,
};
use stockwise_venues::risk::{ForWaiting, LiveRisk};
use stockwise_venues::waiting::{self, Missed};
use stockwise_venues::{
    KeylessRouter, LiveConfig, MarketFeed, OddBar, VenueError, ensure_bookable,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for a key, and so the shortest time between two frames without one.
const EVENT_POLL: Duration = Duration::from_millis(50);
/// Redraw at least this often, so that ages and feed states move without a new price.
const IDLE_REDRAW: Duration = Duration::from_millis(500);
/// How long the cursor rests on a symbol before its bars and order book are asked for.
const SETTLE: Duration = Duration::from_millis(150);
/// How often the daily bars on screen are read again.
const BARS_REFRESH: Duration = Duration::from_secs(15);
/// How often the limits on screen are read again. Orders do not wait for this.
const LIMITS_REFRESH: Duration = Duration::from_secs(1);
/// Pause before saved signals and screens are read again that could not be read.
const LOGS_RETRY_NS: i64 = 30 * 1_000_000_000;
/// A pause of the loop longer than this means the computer slept.
const SLEPT_NS: i64 = 5 * 60 * 1_000_000_000;
/// No session has a break this long.
const NEW_SESSION_NS: i64 = 4 * 3_600 * 1_000_000_000;
/// Pause before the volume is read again that an order waits for.
const VOLUME_PAUSE: Duration = Duration::from_secs(70);
/// How long the splits of a share with imported trades are taken as known.
const SPLITS_KNOWN: Duration = Duration::from_secs(4 * 3_600);
/// Years of days can take longer than the bars of a chart.
const SPLITS_TIMEOUT: Duration = Duration::from_secs(20);
/// Pause before splits are asked for again when there was no answer.
const SPLIT_RETRY: Duration = Duration::from_secs(10);

enum DetailUpdate {
    Bars(InstrumentId, Result<(Vec<Bar>, Vec<OddBar>), String>),
    Book(InstrumentId, Result<OrderBookL2, String>),
}

/// The bars or the order book of the selected instrument, while their pane is on the screen.
struct Detail {
    market: Arc<dyn MarketFeed>,
    /// The chart or the order book.
    pane: DeskTab,
    refresh: Duration,
    shown: Option<InstrumentId>,
    /// When to ask for `shown`, while that has not happened yet.
    ask_at: Option<Instant>,
    asked_at: Instant,
    tx: mpsc::UnboundedSender<DetailUpdate>,
    rx: mpsc::UnboundedReceiver<DetailUpdate>,
    task: JoinSet<()>,
}

impl Detail {
    fn new(market: Arc<dyn MarketFeed>, pane: DeskTab, refresh: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            market,
            pane,
            refresh: if pane == DeskTab::Chart {
                BARS_REFRESH.max(refresh)
            } else {
                refresh
            },
            shown: None,
            ask_at: None,
            asked_at: Instant::now(),
            tx,
            rx,
            task: JoinSet::new(),
        }
    }

    /// Ask for everything again.
    fn restart(&mut self) {
        self.shown = None;
    }

    /// Load what the pane needs and take in what arrived. Returns whether `state` changed.
    fn pump(&mut self, state: &mut DeskState) -> bool {
        let wanted = state
            .shows(self.pane)
            .then(|| state.selected_instrument())
            .flatten();
        let mut changed = false;
        if wanted != self.shown {
            if let Some(id) = &wanted {
                // Never show one instrument's bars or book under another's name.
                if self.pane == DeskTab::Chart {
                    if state.bars.first().is_some_and(|b| b.instrument != *id) {
                        state.bars.clear();
                        state.bars_odd.clear();
                    }
                    state.bars_note = format!("Loading daily bars for {}...", id.symbol());
                } else {
                    if state.book.as_ref().is_some_and(|b| b.instrument != *id) {
                        state.book = None;
                    }
                    state.book_note = format!("Loading the order book for {}...", id.symbol());
                }
                changed = true;
            }
            // Whoever goes through the list asks only for where the cursor stops.
            let pause = if self.shown.is_some() {
                SETTLE
            } else {
                Duration::ZERO
            };
            self.ask_at = wanted.is_some().then(|| Instant::now() + pause);
            self.task.abort_all();
            self.shown = wanted.clone();
        }
        while self.task.try_join_next().is_some() {}
        let due = match self.ask_at {
            Some(at) => Instant::now() >= at,
            None => self.task.is_empty() && self.asked_at.elapsed() >= self.refresh,
        };
        if let Some(id) = wanted.filter(|_| due) {
            self.ask_at = None;
            self.asked_at = Instant::now();
            let (market, tx, pane) = (Arc::clone(&self.market), self.tx.clone(), self.pane);
            self.task.spawn(async move {
                let update = fetch_detail(market.as_ref(), id, pane).await;
                let _ = tx.send(update);
            });
        }
        while let Ok(update) = self.rx.try_recv() {
            changed = true;
            let selected = state.selected_instrument();
            match update {
                DetailUpdate::Bars(id, _) | DetailUpdate::Book(id, _)
                    if selected.as_ref() != Some(&id) => {}
                DetailUpdate::Bars(id, Ok((bars, odd))) => {
                    state.bars_odd = odd_days(&odd);
                    state.bars_note = format!("No daily bars for {}.", id.symbol());
                    state.bars = bars;
                }
                DetailUpdate::Bars(id, Err(e)) => {
                    state.bars_note = format!("No daily bars for {}: {e}", id.symbol());
                }
                DetailUpdate::Book(_, Ok(book)) => state.book = Some(book),
                DetailUpdate::Book(id, Err(e)) => {
                    state.book = None;
                    state.book_note = format!("No order book for {}: {e}", id.symbol());
                }
            }
        }
        changed
    }
}

/// Finds out whether a share exists that is in no list.
struct LookUp {
    market: Arc<dyn MarketFeed>,
    task: JoinSet<(InstrumentId, Result<Tick, String>)>,
}

impl LookUp {
    fn new(market: Arc<dyn MarketFeed>) -> Self {
        Self {
            market,
            task: JoinSet::new(),
        }
    }

    /// Only the newest question gets an answer.
    fn ask(&mut self, id: InstrumentId) {
        self.task = JoinSet::new();
        let market = Arc::clone(&self.market);
        self.task.spawn(async move {
            let quote = tokio::time::timeout(FETCH_TIMEOUT, market.fetch_quote(&id)).await;
            let quote = match quote {
                Ok(Ok(tick)) => Ok(tick),
                Ok(Err(VenueError::NotFound(_))) => Err("there is no such symbol".into()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("no answer in time".into()),
            };
            (id, quote)
        });
    }

    /// Take in what arrived. Returns whether `state` changed.
    fn pump(&mut self, state: &mut DeskState) -> bool {
        let mut changed = false;
        while let Some(done) = self.task.try_join_next() {
            if let Ok((id, quote)) = done {
                state.looked_up(&id, quote);
                changed = true;
            }
        }
        changed
    }
}

/// Finds the splits since the first imported trade of the share on the chart, once a day.
struct OwnSplits {
    market: Arc<dyn MarketFeed>,
    task: JoinSet<(InstrumentId, Result<Vec<Split>, String>)>,
    /// The share asked for.
    asked: Option<InstrumentId>,
    /// When each answer is asked for again.
    until_ns: BTreeMap<InstrumentId, i64>,
}

impl OwnSplits {
    fn new(market: Arc<dyn MarketFeed>) -> Self {
        Self {
            market,
            task: JoinSet::new(),
            asked: None,
            until_ns: BTreeMap::new(),
        }
    }

    /// Returns whether `state` changed.
    fn pump(&mut self, state: &mut DeskState) -> bool {
        let mut changed = false;
        while let Some(done) = self.task.try_join_next() {
            self.asked = None;
            if let Ok((id, splits)) = done {
                let pause = if splits.is_ok() {
                    SPLITS_KNOWN
                } else {
                    VOLUME_PAUSE
                };
                let pause = i64::try_from(pause.as_nanos()).unwrap_or(i64::MAX);
                self.until_ns
                    .insert(id.clone(), state.now_ns.saturating_add(pause));
                state.own_splits.insert(id, splits);
                changed = true;
            }
        }
        if let Some((id, first_day)) = state.wants_splits()
            && self.asked.as_ref() != Some(&id)
            && self.until_ns.get(&id).is_none_or(|ns| *ns <= state.now_ns)
        {
            self.task = JoinSet::new();
            self.asked = Some(id.clone());
            let (market, now_ns) = (Arc::clone(&self.market), state.now_ns);
            // From the day before: the clocks of the exchanges differ.
            let from_ns = (first_day - 1).saturating_mul(86_400_000_000_000);
            self.task.spawn(async move {
                let ask = market.fetch_history(&id, "1d", from_ns, now_ns);
                let splits = match tokio::time::timeout(SPLITS_TIMEOUT, ask).await {
                    Ok(Ok(history)) => Ok(history.splits),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("no answer in time".into()),
                };
                (id, splits)
            });
        }
        changed
    }
}

/// Looks up what the size of the order on the ticket costs.
struct Sizes {
    market: Arc<dyn MarketFeed>,
    task: JoinSet<(InstrumentId, Result<OrderSize, String>)>,
    /// The share asked for and the day of its exchange then, which decides what days are over.
    asked: Option<(InstrumentId, i64)>,
    /// An order for this share was not sent for want of an answer.
    wanted: Option<InstrumentId>,
    /// What the ticket was told then. It goes with the answer.
    told: Option<String>,
    /// On which day of its exchange each answer was asked for.
    days: BTreeMap<InstrumentId, i64>,
}

impl Sizes {
    fn new(market: Arc<dyn MarketFeed>) -> Self {
        Self {
            market,
            task: JoinSet::new(),
            asked: None,
            wanted: None,
            told: None,
            days: BTreeMap::new(),
        }
    }

    /// Ask for the share of the open ticket, and take in what arrived. Returns whether `state` changed.
    fn pump(&mut self, state: &mut DeskState) -> bool {
        let today = |id: &InstrumentId| session_day(id, state.now_ns);
        self.days.retain(|id, day| *day == today(id));
        let old = self
            .asked
            .as_ref()
            .is_some_and(|(id, day)| *day != today(id));
        if old {
            // The answer on its way is one for the days before.
            self.task.abort_all();
            self.task = JoinSet::new();
            self.asked = None;
        }
        let days = &self.days;
        state.order_sizes.retain(|id, _| days.contains_key(id));
        let mut changed = false;
        while let Some(done) = self.task.try_join_next() {
            let asked = self.asked.take();
            if let (Ok((id, size)), Some((_, day))) = (done, asked) {
                self.days.insert(id.clone(), day);
                state.order_sizes.insert(id, size);
                changed = true;
                // Only its own words: anything else in there was said since, and still holds.
                let told = self.told.take();
                if let Some(ticket) = state.order_ticket.as_mut().filter(|_| told.is_some())
                    && ticket.error == told
                {
                    ticket.error = None;
                }
            }
        }
        if state.order_ticket.is_none() {
            // The next ticket asks again for one without an answer.
            state.order_sizes.retain(|_, size| size.is_ok());
            self.wanted = None;
        }
        if let Some(id) = state.sized_by_ticket().or_else(|| self.wanted.clone())
            && !state.order_sizes.contains_key(&id)
            && self.asked.as_ref().is_none_or(|(asked, _)| *asked != id)
        {
            self.task.abort_all();
            self.task = JoinSet::new();
            self.asked = Some((id.clone(), session_day(&id, state.now_ns)));
            let market = Arc::clone(&self.market);
            self.task.spawn(async move {
                let size = waiting::order_size(&*market, &id, now_ns()).await;
                (id, size)
            });
            changed = true;
        }
        changed
    }

    /// Why a market order for `symbol` has to wait a moment: nobody could see yet what its size costs.
    fn refuses(&mut self, state: &DeskState, symbol: &str) -> Option<String> {
        let id = state.identified(symbol.parse().ok()?);
        (!state.order_sizes.contains_key(&id)).then(|| {
            // Also while the symbol is still being typed.
            self.wanted = Some(id.clone());
            let why = format!(
                "No order placed: still reading how much of {} is traded. Try again in a moment.",
                id.symbol()
            );
            self.told = Some(why.clone());
            why
        })
    }
}

/// Fills waiting paper orders. The prices they missed come first and are read in the background;
/// until then newer quotes are held back, because one could fill an order at a worse price.
struct WaitingOrders {
    market: Arc<dyn MarketFeed>,
    /// What was found, what to say about it, and when the look began.
    task: JoinSet<(Missed, Vec<String>, i64)>,
    /// Orders missed a price because the risk limits were not known.
    held: bool,
    /// When the newest price of each held or ordered share was made. After a longer pause the next one
    /// can be the first of new shares after a split.
    priced_ns: BTreeMap<InstrumentId, i64>,
    /// And that price.
    priced: BTreeMap<InstrumentId, Price>,
    /// The last price from before the doubt, of each share in `unchecked` or `early`. `None` when the desk had none:
    /// its first price can be one of a new share already.
    before: BTreeMap<InstrumentId, Option<Price>>,
    /// Shares that trade before their session opens. After a split those are new shares, and nobody names it before
    /// the open.
    early: BTreeSet<InstrumentId>,
    /// Those of them whose price jumped. No order of theirs uses it.
    jumped: BTreeSet<InstrumentId>,
    /// Shares at the start of a session of which it is not known yet whether they were split. Their
    /// prices reach no order until then.
    unchecked: BTreeSet<InstrumentId>,
    /// Those prices, oldest first.
    kept: Vec<Tick>,
    asked_at: Option<Instant>,
    /// When the volume was last asked for that orders of `run` wait for, and how often without a break.
    volume_asked: Option<(Instant, u32)>,
    /// Those that the look now under way can answer for: their price came before it began.
    asked: BTreeSet<InstrumentId>,
    /// The last note in the status line.
    told: Option<String>,
}

impl WaitingOrders {
    fn new(market: Arc<dyn MarketFeed>) -> Self {
        Self {
            market,
            task: JoinSet::new(),
            held: false,
            priced_ns: BTreeMap::new(),
            priced: BTreeMap::new(),
            before: BTreeMap::new(),
            early: BTreeSet::new(),
            jumped: BTreeSet::new(),
            unchecked: BTreeSet::new(),
            kept: Vec::new(),
            asked_at: None,
            volume_asked: None,
            asked: BTreeSet::new(),
            told: None,
        }
    }

    fn catch_up(&mut self, paper: &PaperBackplane) -> Result<(), EngineError> {
        self.catch_up_with(paper, paper.split_checks(now_ns())?)
    }

    /// [`Self::catch_up`] that also looks for splits of the shares in `checks`.
    fn catch_up_with(
        &mut self,
        paper: &PaperBackplane,
        checks: Vec<SplitCheck>,
    ) -> Result<(), EngineError> {
        let (orders, positions) = (paper.open_orders()?, paper.positions()?);
        self.task.abort_all();
        self.task = JoinSet::new();
        if !checks.is_empty() {
            // Until there is an answer, none of their prices is used, and it is asked for again.
            self.unchecked
                .extend(checks.iter().map(|check| check.instrument.clone()));
            self.asked_at = Some(Instant::now());
        }
        self.asked = checks.iter().map(|c| c.instrument.clone()).collect();
        if !orders.is_empty() || !checks.is_empty() {
            let market = Arc::clone(&self.market);
            self.task.spawn(async move {
                let mut notes = Vec::new();
                let now_ns = now_ns();
                let missed = waiting::missed_prices(
                    &*market, &orders, &positions, &checks, now_ns, &mut notes,
                )
                .await;
                (missed, notes, now_ns)
            });
        }
        Ok(())
    }

    /// Note the held and ordered shares whose first price of a session has come, or one as far from the last as
    /// a split makes it: new shares can trade before the session opens. No order uses such a price before it is
    /// known whether they were split.
    fn note_new_sessions(&mut self, state: &DeskState) {
        let held = state.paper_positions.iter().map(|p| &p.instrument);
        let ordered = state.waiting_orders.iter().map(|o| &o.instrument);
        let own: BTreeSet<_> = held.chain(ordered).collect();
        for (id, date) in state.quote_dates() {
            let Some(ts_ns) = date
                .ts_ns
                .filter(|_| own.contains(&id) && !id.is_crypto_pair())
            else {
                continue;
            };
            let before = self.priced_ns.insert(id.clone(), ts_ns);
            if before.is_some_and(|before| ts_ns - before > NEW_SESSION_NS) {
                self.asked.remove(&id);
                self.unchecked.insert(id);
            }
        }
        // What was sold or cancelled is of no interest any more.
        self.early.retain(|id| own.contains(id));
        self.jumped.retain(|id| own.contains(id));
        for row in state.rows() {
            let (id, Some(price)) = (&row.instrument, row.last) else {
                continue;
            };
            if !own.contains(id) || id.is_crypto_pair() {
                continue;
            }
            let before = self.priced.insert(id.clone(), price);
            let jumped = before.is_some_and(|before| price_jumped(before, price));
            let was_early = self.early.contains(id);
            if row.session == SessionState::PreMarket {
                self.early.insert(id.clone());
                if jumped {
                    self.jumped.insert(id.clone());
                }
            } else {
                self.early.remove(id);
                self.jumped.remove(id);
                if row.session == SessionState::Regular && (jumped || was_early) {
                    self.asked.remove(id);
                    self.unchecked.insert(id.clone());
                }
            }
            if self.unchecked.contains(id) || self.early.contains(id) {
                self.before.entry(id.clone()).or_insert(before);
            }
        }
    }

    /// Whether no order of a share may use its price now.
    fn is_unknown(&self, id: &InstrumentId) -> bool {
        self.unchecked.contains(id) || self.jumped.contains(id)
    }

    /// Tell `paper` which prices can be of new shares.
    fn tell_unknown(&mut self, paper: &mut PaperBackplane) {
        let (unchecked, early) = (&self.unchecked, &self.early);
        self.before
            .retain(|id, _| unchecked.contains(id) || early.contains(id));
        let all = unchecked.union(early);
        let all = all.map(|id| (id.clone(), self.before.get(id).copied().flatten()));
        paper.set_unknown_splits(all.collect());
    }

    /// Ask for splits of the shares of which it is not known. Returns whether a look has just begun, which
    /// all prices wait for.
    fn look_for_splits(&mut self, paper: &PaperBackplane) -> Result<bool, EngineError> {
        if self.unchecked.is_empty() || self.asked_at.is_some_and(|at| at.elapsed() < SPLIT_RETRY) {
            return Ok(false);
        }
        // Those that gave no answer last time come last.
        let checks = paper.split_checks_of(&self.unchecked)?;
        // Others were sold or cancelled meanwhile.
        self.unchecked = checks.iter().map(|c| c.instrument.clone()).collect();
        if checks.is_empty() {
            return Ok(false);
        }
        self.catch_up_with(paper, checks)?;
        Ok(true)
    }

    /// Whether to look again how much was traded of the shares whose orders have their price and wait for that.
    fn volume_is_due(&mut self, state: &DeskState) -> bool {
        let waits = |o: &OpenOrder| o.by_volume.is_some_and(|by| by.priced.is_some());
        if !state.waiting_orders.iter().any(waits) {
            self.volume_asked = None;
            return false;
        }
        let (at, tries) = self.volume_asked.get_or_insert((Instant::now(), 0));
        // Once a minute at first, and up to four times an hour for one that takes the whole day.
        let due = at.elapsed() >= VOLUME_PAUSE * (1 << tries.saturating_sub(2).min(4));
        if due {
            (*at, *tries) = (Instant::now(), *tries + 1);
        }
        due
    }

    /// Why an order for `symbol` cannot be sent now. While the price on screen is from an earlier session, a
    /// share that is held or ordered needs a look first: a new session may have begun with a split, and
    /// its first price is not here yet.
    fn refuses(
        &mut self,
        state: &DeskState,
        paper: &PaperBackplane,
        symbol: &str,
    ) -> Option<String> {
        let id: InstrumentId = symbol.parse().ok()?;
        let date = state.quote_dates().get(&id).copied();
        let old = date.is_none_or(|date| !date.is_tradable(&id, state.now_ns));
        if old && !self.unchecked.contains(&id) {
            match waiting::split_unknown(paper, &id, state.now_ns) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    self.unchecked.insert(id.clone());
                    // At once, and not after the pause that follows a failed look.
                    self.asked_at = None;
                }
                Err(e) => return Some(format!("No order placed: {e}")),
            }
        }
        self.is_unknown(&id).then(|| {
            format!(
                "No order placed: still looking whether {} was split. Try again in a moment.",
                id.symbol()
            )
        })
    }

    /// Show the orders what has arrived. Returns whether `state` changed.
    fn pump(
        &mut self,
        state: &mut DeskState,
        paper: &mut PaperBackplane,
        risk: &mut LiveRisk,
        feeds: &mut DeskFeeds,
    ) -> bool {
        let mut changed = false;
        self.note_new_sessions(state);
        self.tell_unknown(paper);
        if self.held {
            changed |= read_limits(state, risk);
            if risk.unknown().is_none() {
                self.held = false;
                if let Err(e) = self.catch_up(paper) {
                    return report_waiting(state, paper, Err(e));
                }
            }
        }
        if let Some(Ok((mut missed, mut notes, looked_ns))) = self.task.try_join_next() {
            let mut looked_up = missed.looked_up().to_vec();
            looked_up.retain(|id| self.asked.contains(id));
            // A session that opened since then needs another look, also by other programs.
            match missed.book_splits(paper, looked_ns) {
                Ok(found) if found.is_empty() => {}
                Ok(found) => {
                    // The most important news of the day.
                    notes.splice(0..0, found);
                    let _ = sync_paper_state(state, paper);
                }
                Err(e) => {
                    // Asked again, before any price of theirs is used.
                    self.unchecked.extend(looked_up);
                    // Some of it can be saved.
                    let _ = sync_paper_state(state, paper);
                    return report_waiting(state, paper, Err(e));
                }
            }
            for id in &looked_up {
                self.unchecked.remove(id);
            }
            // Those of a session that opened during the look can be of new shares.
            missed.without(&self.unchecked.union(&self.jumped).cloned().collect());
            self.tell_unknown(paper);
            notes.extend(missed.currency_conflicts(paper).unwrap_or_default());
            // Asked for every few seconds, the same answer is no news.
            notes.retain(|note| self.told.as_ref() != Some(note));
            if let Some(note) = notes.first() {
                self.told = Some(note.clone());
                state.status_line.clone_from(note);
                changed = true;
            }
            changed |= read_limits(state, risk);
            let limits = for_waiting(state, risk);
            self.held |= limits.exits_only;
            let shown = waiting::show_missed(paper, missed, limits, state.now_ns);
            changed |= report_waiting(state, paper, shown);
            // An order of `run` that got its price is told by no event.
            if state.waiting_orders.iter().any(|o| o.by_volume.is_some()) {
                let _ = sync_paper_state(state, paper);
                changed = true;
            }
            if let Some(note) = paper.take_size_notes().pop() {
                state.status_line = note;
                changed = true;
            }
        }
        if self.task.is_empty() {
            match self.look_for_splits(paper) {
                Ok(true) => return changed,
                Ok(false) => self.tell_unknown(paper),
                Err(e) => return report_waiting(state, paper, Err(e)),
            }
            if self.volume_is_due(state) {
                if let Err(e) = self.catch_up(paper) {
                    return report_waiting(state, paper, Err(e));
                }
                return changed;
            }
            let mut ticks = std::mem::take(&mut self.kept);
            ticks.extend(feeds.take_ticks());
            for tick in ticks {
                if self.is_unknown(&tick.instrument) {
                    self.kept.push(tick);
                    continue;
                }
                changed |= read_limits(state, risk);
                let limits = for_waiting(state, risk);
                // The prices missed until now come first.
                if self.held && !limits.exits_only {
                    continue;
                }
                self.held |= limits.exits_only;
                changed |= show_tick(state, paper, limits, tick);
            }
        }
        changed
    }
}

/// Read the limits in the settings file again. Returns whether `state` changed.
fn read_limits(state: &mut DeskState, risk: &mut LiveRisk) -> bool {
    let notes = risk.refresh();
    let gate = risk.gate();
    state.risk_limits = Some(gate);
    state.settings_halt = match (gate.kill_switch_armed, risk.unknown()) {
        (_, Some(_)) => Some("unreadable settings"),
        (true, None) => Some("settings file"),
        (false, None) => None,
    };
    if !notes.is_empty() {
        state.status_line = notes.join("; ");
    }
    !notes.is_empty()
}

/// `limits` and the desk's own halt key: either halts trading.
fn with_key(state: &DeskState, limits: RiskLimits) -> RiskLimits {
    RiskLimits {
        kill_switch_armed: limits.kill_switch_armed || state.kill_switch_armed,
        ..limits
    }
}

/// The same for the waiting orders.
fn for_waiting(state: &DeskState, risk: &LiveRisk) -> ForWaiting {
    let waiting = risk.for_waiting();
    ForWaiting {
        limits: with_key(state, waiting.limits),
        ..waiting
    }
}

fn show_tick(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    limits: impl Into<ForWaiting>,
    tick: Tick,
) -> bool {
    let now_ns = state.now_ns;
    if let Ok(Some(why)) = paper.currency_conflict(&tick.instrument) {
        let changed = state.status_line != why;
        state.status_line = why;
        return changed;
    }
    let marks = state.marks_map();
    paper.set_quote_dates(&state.quote_dates());
    // An order of `run` that gets its price now is told by no event.
    let unpriced = |o: &OpenOrder| {
        o.instrument == tick.instrument && o.by_volume.is_some_and(|by| by.priced.is_none())
    };
    let may_be_priced = state.waiting_orders.iter().any(unpriced);
    let shown = waiting::on_price(paper, &MarketEvent::Tick(tick), limits, &marks, now_ns);
    let changed = report_waiting(state, paper, shown);
    if may_be_priced && !changed {
        let _ = sync_paper_state(state, paper);
    }
    changed || may_be_priced
}

/// Find the holdings whose newest price is in another unit than the account booked them in, say why, and
/// value them no more. Returns whether that changed anything.
fn note_changed_units(state: &mut DeskState, paper: &PaperBackplane) -> bool {
    let conflict = |id: InstrumentId| {
        let why = paper.currency_conflict(&id).ok()??;
        Some((id, why))
    };
    let changed = state.priced_holdings().into_iter().filter_map(conflict);
    state.set_changed_units(changed.collect())
}

/// Say what became of waiting orders. Returns whether anything did.
fn report_waiting(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    shown: Result<Vec<ExecutionEvent>, EngineError>,
) -> bool {
    let events = match shown {
        Ok(events) => events,
        Err(e) => {
            state.say(Tone::Bad, format!("Waiting orders were not checked: {e}"));
            return true;
        }
    };
    let Some(last) = events.last() else {
        return false;
    };
    let (tone, said) = match last {
        ExecutionEvent::Filled(fill) => (
            Tone::Good,
            format!(
                "WAITING ORDER FILLED: {} {} {} @ {}",
                fill.side, fill.fill_qty, fill.instrument, fill.fill_price
            ),
        ),
        ExecutionEvent::Rejected {
            client_order_id,
            reason,
        } => (
            Tone::Bad,
            format!("WAITING ORDER REFUSED: {client_order_id}: {reason}"),
        ),
        other => (
            Tone::Warning,
            format!("WAITING ORDER ENDED: {}", other.client_order_id()),
        ),
    };
    state.say(tone, said);
    let _ = sync_paper_state(state, paper);
    true
}

/// The files that the desk reads and writes.
pub struct DeskFiles {
    /// The paper account.
    pub paper: PathBuf,
    /// The watchlists, where the desk may change them.
    pub watchlists: Option<crate::watchlists::WatchlistSource>,
    /// Saved signals and screens.
    pub logs: crate::auto::SavedLogs,
    /// How the desk looked when it was closed.
    pub look: PathBuf,
}

/// Launch the interactive tabbed `ratatui` live trading desk against `KeylessRouter` and
/// a persistent SQLite `PaperBackplane`.
///
/// Terminal state is guaranteed to be restored on normal exit, error return, or panic via
/// [`RestoreGuard`]. Live broker order execution is intentionally never submitted from this TUI.
pub async fn run_desk(
    mut state: DeskState,
    router: KeylessRouter,
    mut risk: LiveRisk,
    starting_cash: StartingCash,
    files: DeskFiles,
) -> Result<()> {
    let DeskFiles {
        paper: paper_db_path,
        watchlists,
        logs,
        look,
    } = files;
    let mut look = SavedLook::open(look, &mut state);
    let mut logs_seen = LogsSeen::default();
    // The command told already when the file cannot be read.
    let saved = watchlists.as_ref().map(|src| {
        let path = &src.path;
        stockwise_types::watchlists::SavedWatchlists::load(path)
    });
    if let Some(Ok(saved)) = saved {
        state.notes = saved.notes;
    }
    refresh_logs(&mut state, &logs, &mut logs_seen, now_ns());
    let mut paper = PaperBackplane::open(&paper_db_path)?;
    paper.set_starting_cash(starting_cash);
    let mut paper_stamp = Some(crate::auto::db_stamp(&paper_db_path));
    sync_paper_state(&mut state, &mut paper)?;
    sync_proposals(&mut state, &paper_db_path);
    for cash in paper.cash_balances()? {
        if let Some(note) = paper.starting_cash_note(cash.currency)? {
            state.status_line = note;
        }
    }

    if paper.clock_in_doubt() {
        state.status_line = waiting::CLOCK_IN_DOUBT.into();
    }

    read_limits(&mut state, &mut risk);
    let mut limits_read = Instant::now();
    let mut watchlists_stamp = watchlists
        .as_ref()
        .and_then(|src| stockwise_types::watchlists::changed_at(&src.path));

    // `ratatui::init` would panic without a terminal.
    let _guard = RestoreGuard;
    // Printing would break the screen, so warnings go to the status line.
    notice::hold_warnings(true);
    let mut terminal = ratatui::try_init()
        .context("the desk needs an interactive terminal; `stockwise watch` prints quotes")?;

    let market: Arc<dyn MarketFeed> = Arc::new(router);
    let refresh = Duration::from_millis(state.refresh_ms.max(500));
    let config = LiveConfig {
        poll_interval: refresh,
        ..LiveConfig::default()
    };
    let mut feeds = DeskFeeds::new(Arc::clone(&market), config);
    let mut chart = Detail::new(Arc::clone(&market), DeskTab::Chart, refresh);
    let mut book = Detail::new(Arc::clone(&market), DeskTab::OrderBook, refresh);
    let mut sizes = Sizes::new(Arc::clone(&market));
    let mut look_up = LookUp::new(Arc::clone(&market));
    let mut own_splits = OwnSplits::new(Arc::clone(&market));
    let mut waiting_orders = WaitingOrders::new(market);
    waiting_orders.catch_up(&paper)?;
    let mut order_seq: u64 = 0;
    let mut last_draw: Option<Instant> = None;
    let mut dirty = true;

    while !state.should_quit {
        let size = terminal.size()?;
        state.size = (size.width, size.height);
        // Prices that grow old can change the order of the rows.
        let selected = state.selected_instrument();
        let paused_ns = now_ns() - state.now_ns;
        state.now_ns += paused_ns;
        // The computer slept: the orders meet the prices of that time before any newer one.
        if last_draw.is_some() && paused_ns > SLEPT_NS {
            waiting_orders.catch_up(&paper)?;
        }
        // The first frame is drawn before anything is asked of the network.
        if last_draw.is_some() {
            if feeds.pump(&mut state) {
                note_changed_units(&mut state, &paper);
                state.last_updated = Some(ui::fmt_utc_hms(state.now_ns));
                dirty = true;
            }
            dirty |= waiting_orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            state.select(selected.as_ref());
            dirty |= look_up.pump(&mut state);
            dirty |= chart.pump(&mut state);
            dirty |= book.pump(&mut state);
            dirty |= own_splits.pump(&mut state);
            dirty |= sizes.pump(&mut state);
        }
        if limits_read.elapsed() >= LIMITS_REFRESH {
            dirty |= read_limits(&mut state, &mut risk);
            if let Some(src) = &watchlists {
                let stamp = stockwise_types::watchlists::changed_at(&src.path);
                if stamp != watchlists_stamp {
                    watchlists_stamp = stamp;
                    if reload_watchlists(&mut state, src) {
                        feeds.restart();
                        dirty = true;
                    }
                }
            }
            dirty |= refresh_paper(&mut state, &mut paper, &paper_db_path, &mut paper_stamp);
            let now = state.now_ns;
            dirty |= refresh_logs(&mut state, &logs, &mut logs_seen, now);
            if let Some(why) = look.save(&state) {
                state.say(Tone::Bad, why);
                dirty = true;
            }
            limits_read = Instant::now();
        }
        let warnings = notice::take_warnings();
        if !warnings.is_empty() {
            state.status_line = warnings.join(" · ");
            dirty = true;
        }
        if dirty || last_draw.is_none_or(|at| at.elapsed() >= IDLE_REDRAW) {
            terminal.draw(|frame| ui::draw(frame, &state))?;
            last_draw = Some(Instant::now());
            dirty = false;
        }

        // Take every key that is waiting before the next frame, so that held keys do not lag.
        let mut wait = EVENT_POLL;
        while event::poll(wait)? {
            wait = Duration::ZERO;
            dirty = true;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            match state.handle_key(key) {
                Some(DeskCommand::SubmitOrder {
                    symbol,
                    side,
                    qty,
                    limit,
                    stop,
                    note,
                }) => {
                    let unread = limit.is_none().then(|| sizes.refuses(&state, &symbol));
                    let refused = waiting_orders.refuses(&state, &paper, &symbol);
                    if let Some(why) = refused.or(unread.flatten()) {
                        state.status_line.clone_from(&why);
                        set_ticket_error(&mut state, why);
                        continue;
                    }
                    order_seq = order_seq.saturating_add(1);
                    submit_with_live_limits(
                        &mut state,
                        &mut paper,
                        &mut risk,
                        symbol,
                        side,
                        qty,
                        TicketTerms { limit, stop, note },
                        order_seq,
                    );
                }
                Some(DeskCommand::RefreshNow) => {
                    feeds.restart();
                    chart.restart();
                    book.restart();
                    sync_proposals(&mut state, &paper_db_path);
                }
                Some(DeskCommand::LookUp(id)) => look_up.ask(id),
                Some(DeskCommand::ApproveProposal(id)) => {
                    approve_proposal(&mut state, &mut paper, &mut risk, &paper_db_path, &id);
                }
                Some(DeskCommand::RejectProposal(id)) => {
                    reject_proposal(&mut state, &paper_db_path, &id);
                }
                Some(DeskCommand::Watchlist(action)) => {
                    if let Some(src) = &watchlists {
                        let outcome =
                            apply_watchlist_action(&mut state, src, action, watchlists_stamp);
                        if outcome.saved {
                            watchlists_stamp = stockwise_types::watchlists::changed_at(&src.path);
                        }
                        if outcome.modified {
                            feeds.restart();
                        }
                    } else {
                        state.status_line =
                            "Watchlist editing is unavailable for this desk session".into();
                    }
                }
                Some(DeskCommand::KillSwitchToggled(true)) => {
                    let message = "kill switch turned on at the desk: paper orders are refused";
                    notice::send(Notice::new(Kind::KillSwitch, "desk", message));
                }
                // `Detail::pump` follows the selection by itself.
                Some(DeskCommand::SelectInstrument(_) | DeskCommand::KillSwitchToggled(false))
                | None => {}
            }
            if state.should_quit {
                break;
            }
        }
    }

    if let Some(why) = look.save(&state) {
        // Held back until the screen is the terminal again.
        notice::warn(why);
    }
    Ok(())
}

/// Reload the paper account when `paper_db_path` or its SQLite WAL file changed.
fn refresh_paper(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    paper_db_path: &std::path::Path,
    paper_stamp: &mut Option<crate::auto::DbStamp>,
) -> bool {
    let stamp = crate::auto::db_stamp(paper_db_path);
    if paper_stamp.as_ref() == Some(&stamp) {
        return false;
    }
    match sync_paper_state(state, paper) {
        Ok(()) => {
            *paper_stamp = Some(stamp);
            true
        }
        Err(e) => {
            state.say(Tone::Bad, format!("Could not refresh paper account: {e}"));
            true
        }
    }
}

/// The files of saved signals and screens as they were read last.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LogsSeen {
    good: Option<crate::auto::LogsStamp>,
    /// Files that could not be read, and when to try them again although they are unchanged. Opening a
    /// locked one stops the desk for seconds, so that must not happen at every look.
    failed: Option<(crate::auto::LogsStamp, i64)>,
}

/// Reload saved signals and screens when a file changed, a loaded signal expired past 7 days, or it is time
/// to try again after a failure.
fn refresh_logs(
    state: &mut DeskState,
    logs: &crate::auto::SavedLogs,
    seen: &mut LogsSeen,
    now_ns: i64,
) -> bool {
    let stamp = logs.stamp();
    let failed = seen.failed.filter(|(failed, _)| *failed == stamp);
    let due = match failed {
        Some((_, retry_at_ns)) => now_ns >= retry_at_ns,
        None => seen.good != Some(stamp) || state.answers.has_expired_signal(now_ns),
    };
    if !due {
        return false;
    }
    let said = (state.tone(), state.status_line.clone());
    let (dirty, ok) = read_logs(state, logs, now_ns);
    if ok {
        *seen = LogsSeen {
            good: Some(stamp),
            failed: None,
        };
    } else {
        seen.failed = Some((stamp, now_ns + LOGS_RETRY_NS));
        if failed.is_some() {
            // It was told when it began.
            state.say(said.0, said.1);
        }
    }
    dirty
}

/// Fill the lists of signals and of the newest screen. Returns `(dirty, ok)`.
fn read_logs(state: &mut DeskState, logs: &crate::auto::SavedLogs, now_ns: i64) -> (bool, bool) {
    let (answers, problem) = logs.read_keeping(now_ns, &state.answers);
    let ok = problem.is_none();
    let mut told = false;
    if let Some(problem) = problem
        && state.status_line != problem
    {
        state.say(Tone::Bad, problem);
        told = true;
    }
    (state.set_answers(answers) || told, ok)
}

fn reload_watchlists(state: &mut DeskState, src: &crate::watchlists::WatchlistSource) -> bool {
    match stockwise_types::watchlists::SavedWatchlists::load(&src.path) {
        Ok(saved) => {
            state.apply_watchlists(saved.merged(&src.settings));
            state.notes = saved.notes;
            state.say(Tone::Plain, "Watchlists reloaded".into());
            true
        }
        Err(err) => {
            state.say(Tone::Bad, format!("Could not reload watchlists: {err}"));
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchlistOutcome {
    /// Whether `watchlists.json` was written (so the poll stamp should advance).
    saved: bool,
    /// Whether watchlists actually changed (so feeds should restart).
    modified: bool,
}

fn apply_watchlist_action(
    state: &mut DeskState,
    src: &crate::watchlists::WatchlistSource,
    action: crate::watchlists::WatchlistAction,
    seen: Option<(std::time::SystemTime, u64)>,
) -> WatchlistOutcome {
    use crate::watchlists::{WatchlistAction, shown};
    use stockwise_types::watchlists::{SavedWatchlists, change};

    let mut unseen = false;
    let result: Result<(String, bool), stockwise_types::watchlists::WatchlistError> =
        change(&src.path, |saved| {
            // Nobody else writes now. What another program wrote since the last look is still to be shown.
            unseen = stockwise_types::watchlists::changed_at(&src.path) != seen;
            match action {
                WatchlistAction::Create { name } => {
                    saved.create(&src.settings, &name, Vec::new())?;
                    Ok((format!("Created watchlist `{name}`"), true))
                }
                WatchlistAction::Rename { from, to } => {
                    let old = saved.rename(&src.settings, &from, &to)?;
                    Ok((format!("Renamed `{old}` to `{to}`"), true))
                }
                WatchlistAction::Delete { name } => {
                    let removed = saved.delete(&src.settings, &name)?;
                    Ok((
                        format!(
                            "Deleted watchlist `{}` ({} symbols)",
                            removed.name,
                            removed.symbols.len()
                        ),
                        true,
                    ))
                }
                WatchlistAction::Shift { name, by } => {
                    let place = saved.shift(&src.settings, &name, by)?;
                    Ok((format!("Moved `{name}` to group {}", place + 1), true))
                }
                // No list changes, so the feeds can stay.
                WatchlistAction::SetNote { symbol, text } => {
                    let before = saved.set_note(&symbol, &text)?;
                    let name = shown(&symbol);
                    let said = match (text.trim().is_empty(), before) {
                        (false, _) => format!("Saved your note on {name}"),
                        (true, Some(_)) => format!("Forgot your note on {name}"),
                        (true, None) => format!("No note on {name}"),
                    };
                    Ok((said, false))
                }
                WatchlistAction::AddSymbol { name, symbol } => {
                    let (saved_name, changed) =
                        saved.add(&src.settings, &name, std::slice::from_ref(&symbol))?;
                    if changed.done.is_empty() {
                        Ok((
                            format!("`{}` is already in `{saved_name}`", shown(&symbol)),
                            false,
                        ))
                    } else {
                        Ok((
                            format!("Added `{}` to `{saved_name}`", shown(&symbol)),
                            true,
                        ))
                    }
                }
                WatchlistAction::RemoveSymbol { name, symbol } => {
                    let (saved_name, changed) =
                        saved.remove(&src.settings, &name, std::slice::from_ref(&symbol))?;
                    if changed.done.is_empty() {
                        Ok((
                            format!("`{}` was not in `{saved_name}`", shown(&symbol)),
                            false,
                        ))
                    } else {
                        Ok((
                            format!("Removed `{}` from `{saved_name}`", shown(&symbol)),
                            true,
                        ))
                    }
                }
            }
        });

    match result {
        Ok((msg, modified)) => {
            let lists = |state: &DeskState| -> Vec<(String, Vec<InstrumentId>)> {
                let groups = state.groups.iter();
                groups
                    .map(|g| (g.name.clone(), g.symbols.clone()))
                    .collect()
            };
            let before = lists(state);
            if let Ok(saved) = SavedWatchlists::load(&src.path) {
                if modified || unseen {
                    state.apply_watchlists(saved.merged(&src.settings));
                }
                state.notes = saved.notes;
            }
            // Another program can have changed only a note, and then the feeds can stay.
            let modified = before != lists(state);
            let tone = if modified { Tone::Good } else { Tone::Plain };
            state.say(tone, msg);
            WatchlistOutcome {
                saved: true,
                modified,
            }
        }
        Err(err) => {
            state.say(Tone::Bad, format!("Watchlist unchanged: {err}"));
            WatchlistOutcome {
                saved: false,
                modified: false,
            }
        }
    }
}

fn sync_paper_state(state: &mut DeskState, paper: &mut PaperBackplane) -> Result<()> {
    // Before the holdings: one that another program books in between is then found by the next order.
    let splits = paper.last_splits()?;
    paper.look_at(&BTreeMap::new())?;
    let cash = paper.cash_balances()?;
    let positions = paper.positions()?;
    let fills = paper.recent_fills(50)?;
    let trades = paper.all_fills()?;
    let waiting = paper.open_orders()?;
    if let Some(ticket) = state.order_ticket.as_mut() {
        // A second Enter must not send what was typed for the holdings from before.
        let new = |(id, last): &(&InstrumentId, _)| state.known_splits.get(*id) != Some(*last);
        splits
            .iter()
            .filter(new)
            .for_each(|(id, _)| ticket.note_split(id));
    }
    state.known_splits = splits;
    state.paper_cash = cash;
    state.paper_positions = positions;
    state.recent_fills = fills;
    let strategies = &state.strategies;
    let mark = |fill: Fill| ChartTrade {
        day: session_day(&fill.instrument, fill.ts_ns),
        at_ns: fill.ts_ns,
        side: fill.side,
        qty: fill.fill_qty.as_decimal(),
        price: fill.fill_price.as_decimal(),
        who: waiting::strategy_of(&fill.client_order_id, strategies)
            .unwrap_or("you")
            .into(),
        instrument: fill.instrument,
    };
    state.paper_trades = trades.into_iter().map(mark).collect();
    state.waiting_orders = waiting;
    state.sync_positions();
    Ok(())
}

fn sync_proposals(state: &mut DeskState, paper_db_path: &std::path::Path) {
    let path = stockwise_engine::proposal_queue::path_beside(paper_db_path);
    let now_ns = WallClock::new().now_ns();
    if let Ok(Some(queue)) = stockwise_engine::ProposalQueue::open_read_only(&path)
        && let Ok(items) = queue.list_read_only(None, now_ns)
    {
        state.proposals = items;
        if state.selected_proposal >= state.proposals.len() {
            state.selected_proposal = state.proposals.len().saturating_sub(1);
        }
    }
}

fn mark_at_cost(
    positions: &[stockwise_types::Position],
    currency: stockwise_types::Currency,
    marks: &mut BTreeMap<InstrumentId, Price>,
) {
    for p in positions.iter().filter(|p| p.currency == currency) {
        if let Some(cost) = waiting::average_cost(p) {
            marks.entry(p.instrument.clone()).or_insert(cost);
        }
    }
}

fn is_live_paper_status(status: &str) -> bool {
    matches!(status, "open" | "accepted" | "filled" | "partially_filled")
}

fn approve_proposal(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    risk: &mut LiveRisk,
    paper_db_path: &std::path::Path,
    id: &str,
) {
    let path = stockwise_engine::proposal_queue::path_beside(paper_db_path);
    let now_ns = WallClock::new().now_ns();
    let mut queue = match stockwise_engine::ProposalQueue::open(&path) {
        Ok(q) => q,
        Err(e) => {
            state.say(Tone::Bad, format!("Could not open approval queue: {e}"));
            return;
        }
    };
    let proposal = match queue.begin_approval(id, now_ns) {
        Ok(p) => p,
        Err(stockwise_engine::EngineError::OrderNotFound(_)) => {
            state.say(Tone::Bad, format!("Proposal {id} not found"));
            sync_proposals(state, paper_db_path);
            return;
        }
        Err(stockwise_engine::EngineError::InvalidParameter { detail, .. }) => {
            if let Ok(Some(existing)) = queue.get_read_only(id, now_ns)
                && existing.status == stockwise_engine::ProposalStatus::Approving
            {
                let cid = existing.client_order_id();
                match paper.order_status(&cid) {
                    Ok(Some(st)) if is_live_paper_status(&st) => {
                        let _ = sync_paper_state(state, paper);
                        match queue.finish_approval(id, now_ns, Some(cid.clone())) {
                            Ok(_) => {
                                state.status_line =
                                    format!("Recovered approved {id} -> paper order {cid}");
                            }
                            Err(e) => {
                                state.say(Tone::Bad, format!(
                                    "Paper order {cid} already placed, but could not mark {id} approved: {e}"
                                ));
                            }
                        }
                        sync_proposals(state, paper_db_path);
                        return;
                    }
                    Ok(Some(st)) if matches!(st.as_str(), "rejected" | "cancelled") => {
                        let msg =
                            format!("Previous attempt {cid} was {st}; released {id} for retry");
                        let _ = queue.abort_approval_and_advance(id, Some(msg.clone()));
                        state.say(Tone::Bad, msg);
                        sync_proposals(state, paper_db_path);
                        return;
                    }
                    _ => {}
                }
            }
            state.say(Tone::Bad, detail);
            sync_proposals(state, paper_db_path);
            return;
        }
        Err(e) => {
            state.say(Tone::Bad, format!("Could not claim proposal {id}: {e}"));
            return;
        }
    };
    let Ok(ref_price) = Price::try_new(proposal.reference_price) else {
        let msg = format!("{id} has invalid reference price");
        let _ = queue.abort_approval(id, Some(msg.clone()));
        state.say(Tone::Bad, msg);
        sync_proposals(state, paper_db_path);
        return;
    };
    let client_order_id = proposal.client_order_id();
    let intent = OrderIntent::Submit {
        client_order_id: client_order_id.clone(),
        instrument: proposal.instrument.clone(),
        side: proposal.side,
        qty: Qty::new(proposal.qty),
        order_type: proposal.order_type,
        tif: TimeInForce::Day,
    };
    let positions = match paper.positions() {
        Ok(pos) => pos,
        Err(e) => {
            let msg = format!("Paper account error: {e}");
            let _ = queue.abort_approval(id, Some(msg.clone()));
            state.say(Tone::Bad, msg);
            sync_proposals(state, paper_db_path);
            return;
        }
    };
    let mut marks = state.current_marks_map();
    marks.insert(proposal.instrument.clone(), ref_price);
    let reduces = match stockwise_venues::risk::only_reduces(
        paper,
        &proposal.instrument,
        proposal.side,
        Qty::new(proposal.qty),
    ) {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("Paper account error: {e}");
            let _ = queue.abort_approval(id, Some(msg.clone()));
            state.say(Tone::Bad, msg);
            sync_proposals(state, paper_db_path);
            return;
        }
    };
    if reduces {
        mark_at_cost(&positions, proposal.currency, &mut marks);
    } else if let Err(e) = paper.begin_currency(proposal.currency) {
        let msg = format!("Paper account error: {e}");
        let _ = queue.abort_approval(id, Some(msg.clone()));
        state.say(Tone::Bad, msg);
        sync_proposals(state, paper_db_path);
        return;
    }
    risk.refresh();
    let limits = with_key(state, risk.gate());
    let costs = state
        .charges
        .for_instrument(&proposal.instrument)
        .at(now_ns);
    paper.set_allow_short(false);
    let submitted = paper.submit_for_next_price(
        &intent,
        ref_price,
        proposal.currency,
        &costs,
        &limits,
        &marks,
        now_ns,
    );
    paper.set_allow_short(true);
    let event = match submitted {
        Ok(ev) => ev,
        Err(e) => {
            match paper.order_status(&client_order_id) {
                Ok(Some(st)) if is_live_paper_status(&st) => {
                    let _ = sync_paper_state(state, paper);
                    match queue.finish_approval(id, now_ns, Some(client_order_id.clone())) {
                        Ok(_) => {
                            state.status_line =
                                format!("Approved {id} -> paper order {client_order_id}");
                        }
                        Err(fe) => {
                            state.say(Tone::Bad, format!(
                                "Paper order {client_order_id} placed, but could not mark {id} approved: {fe}"
                            ));
                        }
                    }
                }
                Ok(Some(st)) if matches!(st.as_str(), "rejected" | "cancelled") => {
                    let msg = format!("Could not submit {id}: {e}");
                    let _ = queue.abort_approval_and_advance(id, Some(msg.clone()));
                    state.say(Tone::Bad, msg);
                }
                _ => {
                    let msg = format!("Could not submit {id}: {e}");
                    let _ = queue.abort_approval(id, Some(msg.clone()));
                    state.say(Tone::Bad, msg);
                }
            }
            sync_proposals(state, paper_db_path);
            return;
        }
    };
    let exec_id = match &event {
        ExecutionEvent::Accepted {
            client_order_id, ..
        } => Some(client_order_id.clone()),
        ExecutionEvent::Filled(fill) => Some(fill.client_order_id.clone()),
        ExecutionEvent::Rejected { reason, .. } => {
            let msg = format!("Paper account rejected {id}: {reason}");
            match paper.order_status(&client_order_id) {
                Ok(Some(st)) if is_live_paper_status(&st) => {
                    let _ = sync_paper_state(state, paper);
                    match queue.finish_approval(id, now_ns, Some(client_order_id.clone())) {
                        Ok(_) => {
                            state.status_line =
                                format!("Recovered approved {id} -> paper order {client_order_id}");
                        }
                        Err(fe) => {
                            state.say(Tone::Bad, format!(
                                "Paper order {client_order_id} placed, but could not mark {id} approved: {fe}"
                            ));
                        }
                    }
                }
                Ok(Some(_)) => {
                    let _ = queue.abort_approval_and_advance(id, Some(msg.clone()));
                    state.say(Tone::Bad, msg);
                }
                _ => {
                    let _ = queue.abort_approval(id, Some(msg.clone()));
                    state.say(Tone::Bad, msg);
                }
            }
            sync_proposals(state, paper_db_path);
            return;
        }
        ExecutionEvent::Cancelled { .. } => {
            let msg = format!("Proposal {id} was cancelled");
            let _ = queue.abort_approval_and_advance(id, Some(msg.clone()));
            state.say(Tone::Bad, msg);
            sync_proposals(state, paper_db_path);
            return;
        }
    };
    let _ = sync_paper_state(state, paper);
    match queue.finish_approval(id, now_ns, exec_id.clone()) {
        Ok(_) => {
            state.say(
                Tone::Good,
                format!(
                    "Approved {id} -> paper order {}",
                    exec_id.as_deref().unwrap_or("-")
                ),
            );
        }
        Err(e) => {
            state.say(
                Tone::Bad,
                format!(
                    "Paper order {} placed, but could not mark {id} approved: {e}",
                    exec_id.as_deref().unwrap_or("-")
                ),
            );
        }
    }
    sync_proposals(state, paper_db_path);
}

fn reject_proposal(state: &mut DeskState, paper_db_path: &std::path::Path, id: &str) {
    let path = stockwise_engine::proposal_queue::path_beside(paper_db_path);
    let now_ns = WallClock::new().now_ns();
    let mut queue = match stockwise_engine::ProposalQueue::open(&path) {
        Ok(q) => q,
        Err(e) => {
            state.say(Tone::Bad, format!("Could not open approval queue: {e}"));
            return;
        }
    };
    match queue.reject(id, now_ns, Some("rejected in TUI".into())) {
        Ok(_) => state.say(Tone::Plain, format!("Rejected {id}")),
        Err(e) => state.say(Tone::Bad, format!("Could not reject {id}: {e}")),
    }
    sync_proposals(state, paper_db_path);
}

/// [`submit_order`] within the limits as they are now.
#[allow(clippy::too_many_arguments)]
fn submit_with_live_limits(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    risk: &mut LiveRisk,
    symbol: String,
    side: Side,
    qty: rust_decimal::Decimal,
    terms: TicketTerms,
    order_seq: u64,
) {
    read_limits(state, risk);
    let limits = with_key(state, risk.gate());
    submit_order(state, paper, &limits, symbol, side, qty, terms, order_seq);
    if let Some(why) = risk.unknown().filter(|_| !state.kill_switch_armed)
        && state.status_line.starts_with(REJECTED)
    {
        state.say(Tone::Bad, format!("{REJECTED}{why}"));
        set_ticket_error(state, format!("Rejected: {why}"));
    }
}

/// Send an order without a stop and a note to the paper account, as the ticket of the desk does.
#[allow(clippy::too_many_arguments)]
pub fn handle_submit_order(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    risk_limits: &RiskLimits,
    symbol: String,
    side: Side,
    qty: rust_decimal::Decimal,
    limit: Option<rust_decimal::Decimal>,
    order_seq: u64,
) {
    let terms = TicketTerms {
        limit,
        ..TicketTerms::default()
    };
    submit_order(
        state,
        paper,
        risk_limits,
        symbol,
        side,
        qty,
        terms,
        order_seq,
    );
}

/// What a ticket says besides the share, the side and the quantity.
#[derive(Debug, Default)]
struct TicketTerms {
    limit: Option<rust_decimal::Decimal>,
    stop: Option<rust_decimal::Decimal>,
    note: Option<String>,
}

const REJECTED: &str = "ORDER REJECTED: ";

/// Send the order of a filled-in ticket to the paper account.
#[allow(clippy::too_many_arguments)]
fn submit_order(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    risk_limits: &RiskLimits,
    symbol: String,
    side: Side,
    qty: rust_decimal::Decimal,
    TicketTerms { limit, stop, note }: TicketTerms,
    order_seq: u64,
) {
    let inst: InstrumentId = match symbol.parse() {
        Ok(id) => state.identified(id),
        Err(e) => {
            set_ticket_error(state, format!("Invalid instrument: {e}"));
            return;
        }
    };
    let read = |what: &str, raw: Option<rust_decimal::Decimal>| {
        raw.map(Price::try_new)
            .transpose()
            .map_err(|e| format!("Invalid {what} price: {e}"))
    };
    let prices = read("limit", limit).and_then(|limit| Ok((limit, read("stop", stop)?)));
    let (limit_px, stop_px) = match prices {
        Ok(prices) => prices,
        Err(e) => {
            set_ticket_error(state, e);
            return;
        }
    };
    let order_type = order_type_of(limit_px, stop_px);

    let quantity = Qty::new(qty);
    let held = paper.positions().map_err(|e| e.to_string());
    let currency = held.and_then(|held| {
        ensure_bookable(&inst, side, quantity, &held).map_err(|e| e.to_string())?;
        Ok(inst.booking_currency(side, quantity, &held, state.currency))
    });
    let currency = match currency {
        Ok(currency) => currency,
        Err(e) => {
            state.say(Tone::Bad, e.clone());
            set_ticket_error(state, e);
            return;
        }
    };

    let marks = state.marks_map();
    let reference_price = match state.order_quote(&inst) {
        Ok(price) => price,
        Err(e) => {
            state.say(Tone::Bad, e.clone());
            set_ticket_error(state, e);
            return;
        }
    };

    if let Some(why) = stop_mistake(order_type, side, reference_price) {
        state.status_line.clone_from(&why);
        set_ticket_error(state, why);
        return;
    }

    // An order that is refused for its currency must not leave cash in it behind.
    let seeded = paper.currency_conflict(&inst).and_then(|why| match why {
        Some(_) => Ok(false),
        None => paper.begin_currency(currency),
    });
    match seeded {
        Ok(false) => {}
        Ok(true) => {
            let _ = sync_paper_state(state, paper);
        }
        Err(e) => {
            state.say(Tone::Bad, format!("No order placed: {e}"));
            set_ticket_error(state, state.status_line.clone());
            return;
        }
    }

    let ts_ns = WallClock::new().now_ns();
    let client_order_id = format!("tui-{ts_ns}-{order_seq}");
    let tif = match order_type {
        OrderType::Market => TimeInForce::Ioc,
        _ => TimeInForce::Gtc,
    };
    let intent = OrderIntent::Submit {
        client_order_id,
        instrument: inst.clone(),
        side,
        qty: quantity,
        order_type,
        tif,
    };

    paper.set_not_current(state.stale_marks());
    let dates = state.quote_dates();
    let trades = dates
        .get(&inst)
        .is_none_or(|date| date.is_tradable(&inst, ts_ns));
    paper.set_quote_dates(&dates);
    // The quantity was typed with the holdings on screen in view.
    let last = state.known_splits.get(&inst.canonical()).copied();
    paper.expect_split(&inst, last);
    let size = state.order_sizes.get(&inst).filter(|_| limit_px.is_none());
    let costs = CostModel {
        size: size.and_then(|size| size.as_ref().ok()).cloned(),
        ..state.charges.for_instrument(&inst)
    };
    let assumed = costs.assumption().filter(|_| side == Side::Buy);
    let mut assumed = assumed.map_or(String::new(), |note| format!(" · {note}"));
    if let Some(Err(_)) = size {
        assumed.push_str(" · size not checked, volume not known");
    }
    let answer = paper.execute_order_with_marks(
        &intent,
        reference_price,
        currency,
        &costs,
        risk_limits,
        &marks,
    );
    if let (Ok(ExecutionEvent::Filled(_) | ExecutionEvent::Accepted { .. }), Some(note)) =
        (&answer, note)
        && let Err(why) = paper.set_note(intent.client_order_id(), &note)
    {
        assumed.push_str(&format!(" · note not saved: {why}"));
    }
    match answer {
        Ok(ExecutionEvent::Filled(fill)) => {
            state.say(
                Tone::Good,
                format!(
                    "PAPER FILLED: {} {} {} @ {}{assumed}",
                    fill.side, fill.fill_qty, fill.instrument, fill.fill_price
                ),
            );
            state.order_ticket = None;
            let _ = sync_paper_state(state, paper);
        }
        Ok(ExecutionEvent::Accepted { venue_order_id, .. }) => {
            state.status_line = if let Some(stop) = stop_px {
                let then = match limit_px {
                    Some(limit) => {
                        format!(
                            "waits for the stop of {stop}, then for {limit} or better, so it may not fill"
                        )
                    }
                    None => format!("trades once the price is at the stop of {stop}"),
                };
                format!("WAITING: {venue_order_id} {then}{assumed}")
            } else if trades {
                format!(
                    "WAITING: {venue_order_id} is off the price of {reference_price}; it fills once the price reaches it{assumed}"
                )
            } else {
                format!(
                    "WAITING: the market is closed; {venue_order_id} fills in the next session{assumed}"
                )
            };
            state.order_ticket = None;
            let _ = sync_paper_state(state, paper);
        }
        Ok(ExecutionEvent::Rejected { reason, .. }) => {
            // Another program can have changed the account, which may be the reason.
            let _ = sync_paper_state(state, paper);
            state.say(Tone::Bad, format!("{REJECTED}{reason}"));
            let split = state.order_ticket.as_ref().filter(|t| t.unread_split);
            let go_on = split.map_or(String::new(), |ticket| match ticket.old_prices() {
                prices if prices.is_empty() => ". Enter to go on".into(),
                prices => format!(". Check{prices} too. Enter to go on"),
            });
            set_ticket_error(state, format!("Rejected: {reason}{go_on}"));
        }
        Ok(ExecutionEvent::Cancelled { client_order_id }) => {
            state.say(Tone::Plain, format!("ORDER CANCELLED: {client_order_id}"));
            state.order_ticket = None;
            let _ = sync_paper_state(state, paper);
        }
        Err(e) => {
            let msg = format!("Paper execution error: {e}");
            state.say(Tone::Bad, msg.clone());
            set_ticket_error(state, msg);
        }
    }
}

fn set_ticket_error(state: &mut DeskState, msg: String) {
    if let Some(ticket) = state.order_ticket.as_mut() {
        ticket.error = Some(msg);
        ticket.status = None;
    }
}

/// Which days of a chart are not as the venue gave them, short enough for one line.
fn odd_days(odd: &[OddBar]) -> String {
    let part = |left_out: bool, done: &str| {
        let days = odd.iter().rev().filter(|o| o.left_out == left_out);
        let days: Vec<String> = days.map(|o| o.day.to_string()).collect();
        (!days.is_empty()).then(|| format!(" {done}: {} ", days.join(", ")))
    };
    let parts = [part(true, "left out"), part(false, "range widened")];
    parts.into_iter().flatten().collect()
}

async fn fetch_detail(market: &dyn MarketFeed, id: InstrumentId, tab: DeskTab) -> DetailUpdate {
    let timeout = |_| "no answer in time".to_string();
    if tab == DeskTab::Chart {
        let bars =
            tokio::time::timeout(FETCH_TIMEOUT, market.fetch_bars_and_odd(&id, "1d", 60)).await;
        let bars = bars
            .map_err(timeout)
            .and_then(|r| r.map_err(|e| e.to_string()));
        return DetailUpdate::Bars(id, bars);
    }
    let book = tokio::time::timeout(FETCH_TIMEOUT, market.fetch_book(&id, 10)).await;
    let book = book.map_err(timeout).and_then(|r| {
        r.map_err(|e| match e {
            VenueError::Unsupported(_) => {
                "free share feeds have no depth, Binance and Coinbase pairs do".to_string()
            }
            e => e.to_string(),
        })
    });
    DetailUpdate::Book(id, book)
}

pub(crate) fn now_ns() -> i64 {
    WallClock::new().now_ns()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyCode;
    use rust_decimal_macros::dec;
    use stockwise_types::Money;

    #[test]
    fn odd_days_are_named_newest_first() {
        const DAY_NS: i64 = 86_400 * 1_000_000_000;
        let odd = |day: i64, left_out| OddBar::new(day * DAY_NS, day * DAY_NS + 1, 0, left_out);
        assert_eq!(odd_days(&[]), "");
        assert_eq!(
            odd_days(&[odd(0, true), odd(1, false), odd(2, true)]),
            " left out: 1970-01-03, 1970-01-01  range widened: 1970-01-02 "
        );
    }

    /// Knows one share.
    struct OnlySbin;

    #[async_trait::async_trait]
    impl MarketFeed for OnlySbin {
        fn id(&self) -> &str {
            "test"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            if id.symbol() != "SBIN.NS" {
                return Err(VenueError::NotFound(id.to_string()));
            }
            Ok(Tick {
                instrument: id.clone(),
                ts_ns: 1,
                last: Price::try_new(dec!(110)).unwrap(),
                size: Qty::default(),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            })
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_bars_between(
            &self,
            _: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_typed_symbol_is_added_only_when_a_price_source_knows_it() {
        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::INR, 5_000);
        let mut look_up = LookUp::new(Arc::new(OnlySbin));
        let press = |state: &mut DeskState, code| {
            use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
            state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
        };
        for (typed, groups, said) in [
            ("NOSUCH", 0, "NOSUCH was not added: there is no such symbol"),
            ("SBIN.NS", 1, "SBIN.NS is in the group"),
        ] {
            assert!(press(&mut state, KeyCode::Char('/')).is_none());
            for c in typed.chars() {
                press(&mut state, KeyCode::Char(c));
            }
            let Some(DeskCommand::LookUp(id)) = press(&mut state, KeyCode::Enter) else {
                panic!("{typed} was not looked up");
            };
            look_up.ask(id);
            while !look_up.pump(&mut state) {
                tokio::task::yield_now().await;
            }
            assert_eq!(state.groups.len(), groups);
            assert!(state.status_line.contains(said), "{}", state.status_line);
        }
        assert_eq!(state.selected_instrument().unwrap().symbol(), "SBIN.NS");
    }

    #[test]
    fn order_ticket_refuses_an_unknown_quote_currency() {
        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 5_000);
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        handle_submit_order(
            &mut state,
            &mut paper,
            &RiskLimits {
                max_order_notional: rust_decimal::Decimal::ONE_HUNDRED,
                max_position_weight_pct: rust_decimal::Decimal::ONE_HUNDRED,
                max_daily_loss: rust_decimal::Decimal::ONE_HUNDRED,
                kill_switch_armed: false,
            },
            "VWRL.L".into(),
            Side::Buy,
            rust_decimal::Decimal::ONE,
            Some(rust_decimal::Decimal::ONE),
            0,
        );
        assert!(
            state.status_line.contains("quote currency"),
            "{}",
            state.status_line
        );
    }

    #[test]
    fn a_limit_order_needs_a_live_price_and_not_just_its_own_limit() {
        let id: InstrumentId = "NVDA".parse().unwrap();
        let currency = stockwise_types::Currency::USD;
        let group = crate::WatchGroupState::new("us", vec![id.clone()]);
        let mut state = DeskState::new(vec![group], currency, 1_000);
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(stockwise_types::Money::new(dec!(1000), currency))
            .unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        };
        let mut submit = |state: &mut DeskState, symbol: &str| {
            state.open_order_ticket();
            handle_submit_order(
                state,
                &mut paper,
                &limits,
                symbol.into(),
                Side::Buy,
                dec!(1),
                Some(dec!(150)),
                1,
            );
            paper.recent_fills(10).unwrap().len()
        };

        assert_eq!(submit(&mut state, "NVDA"), 0);
        let screen = crate::render_text(&state, 80, 24);
        assert!(screen.contains("no current price for NVDA"), "{screen}");
        assert_eq!(submit(&mut state, "MSFT"), 0);
        assert!(state.status_line.contains("not in this list"));

        state.apply_quote(&stockwise_types::Tick {
            instrument: id,
            ts_ns: now_ns(),
            last: Price::try_new(dec!(141)).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        });
        assert_eq!(submit(&mut state, "NVDA"), 0, "nobody updates that price");
        state.groups[0].rows[0].status = stockwise_venues::SymbolStatus::Polling;
        assert_eq!(submit(&mut state, "NVDA"), 1);
        state.groups[0].rows[0].last = Some(Price::try_new(dec!(151)).unwrap());
        assert_eq!(submit(&mut state, "NVDA"), 1);
        assert!(state.status_line.starts_with("WAITING"));
        assert_eq!(state.paper_positions[0].avg_unit_cost(), Some(dec!(141)));
    }

    /// Desk with a live price of 100 for `symbol`, and a ledger holding `cash`.
    fn quoted(symbol: &str, cash: &[&str]) -> (DeskState, PaperBackplane) {
        let usd = stockwise_types::Currency::USD;
        let group = crate::WatchGroupState::new("one", vec![symbol.parse().unwrap()]);
        let mut state = DeskState::new(vec![group], usd, 1_000);
        state.groups[0].rows[0].last = Some(Price::try_new(dec!(100)).unwrap());
        state.groups[0].rows[0].price_ts_ns = now_ns();
        state.groups[0].rows[0].status = stockwise_venues::SymbolStatus::Polling;
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        for code in cash {
            let money = stockwise_types::Money::new(dec!(10000), code.parse().unwrap());
            paper.deposit(money).unwrap();
        }
        (state, paper)
    }

    const LIMITS: RiskLimits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };

    fn market(state: &mut DeskState, paper: &mut PaperBackplane, symbol: &str, side: Side) {
        let symbol = symbol.to_string();
        handle_submit_order(state, paper, &LIMITS, symbol, side, dec!(10), None, 1);
    }

    #[test]
    fn an_order_for_a_closed_market_says_that_it_waits_for_it_to_open() {
        let (mut state, mut paper) = quoted("SAP.DE", &["EUR"]);
        state.groups[0].rows[0].price_ts_ns -= 10 * 3_600_000_000_000;
        market(&mut state, &mut paper, "SAP.DE", Side::Buy);
        assert!(paper.recent_fills(1).unwrap().is_empty());
        assert_eq!(paper.open_orders().unwrap().len(), 1);
        assert!(
            state.status_line.contains("closed") && state.status_line.contains("next session"),
            "{}",
            state.status_line
        );
    }

    /// The ticket names the cost of the size before Enter, and the order pays it.
    #[test]
    fn a_ticket_says_what_the_size_of_its_order_costs() {
        let (mut state, mut paper) = quoted("SAP.DE", &["EUR"]);
        let id: InstrumentId = "SAP.DE".parse().unwrap();
        let price = state.order_quote(&id).unwrap();
        state.open_order_ticket();
        let ticket = state.order_ticket.as_mut().unwrap();
        (ticket.qty, ticket.limit) = ("10".into(), String::new());
        assert_eq!(state.size_line().unwrap(), "Reading how much is traded...");
        let mut sizes = Sizes::new(Arc::new(KeylessRouter::new().unwrap()));
        let why = sizes.refuses(&state, "SAP.DE").unwrap();
        assert!(why.contains("still reading"), "{why}");
        assert_eq!(sizes.wanted, Some(id.clone()));

        // A day that moved 10% and traded 1,000: 10 shares are 1% of it and pay a tenth of the move.
        let up = Price::try_new(price.as_decimal() * dec!(1.1)).unwrap();
        let day = Bar {
            instrument: id.clone(),
            open_ts_ns: 0,
            close_ts_ns: 1,
            open: price,
            high: up,
            low: price,
            close: up,
            volume: dec!(1000),
        };
        let size = OrderSize::from_bars(&[day]).ok_or_else(String::new);
        state.order_sizes.insert(id.clone(), size);
        assert_eq!(sizes.refuses(&state, "SAP.DE"), None);
        let line = state.size_line().unwrap();
        assert!(line.ends_with(", 1%"), "{line}");
        state.order_ticket.as_mut().unwrap().limit = "1".into();
        assert_eq!(state.size_line(), None, "a limit order pays its limit");

        market(&mut state, &mut paper, "SAP.DE", Side::Buy);
        let fill = &paper.recent_fills(1).unwrap()[0];
        // 0.1% is the usual slippage.
        let paid = fill.fill_price.as_decimal() / price.as_decimal();
        assert_eq!(paid.round_dp(6), dec!(1.011));

        state.order_sizes.insert(id, Err("no answer".into()));
        market(&mut state, &mut paper, "SAP.DE", Side::Buy);
        assert!(
            state.status_line.contains("size not checked"),
            "{}",
            state.status_line
        );
    }

    /// The wait for an answer leaves the ticket with that answer, and an old one does not count on the next day.
    #[tokio::test]
    async fn an_answer_about_the_size_ends_its_own_message_and_only_on_its_day() {
        let (mut state, _) = quoted("SAP.DE", &["EUR"]);
        let id: InstrumentId = "SAP.DE".parse().unwrap();
        let mut sizes = Sizes::new(Arc::new(KeylessRouter::new().unwrap()));
        state.open_order_ticket();
        // No question of its own: the limit is filled in.
        assert!(!sizes.pump(&mut state));
        let now_ns = state.now_ns;
        let answer = |sizes: &mut Sizes| {
            let id = id.clone();
            sizes.asked = Some((id.clone(), session_day(&id, now_ns)));
            sizes
                .task
                .spawn(async move { (id, Err("no answer".to_string())) });
        };
        let error = |state: &DeskState| state.order_ticket.as_ref().unwrap().error.clone();
        for other in [false, true] {
            state.order_sizes.clear();
            let why = sizes.refuses(&state, "SAP.DE").unwrap();
            let shown = if other {
                "Rejected: too large".into()
            } else {
                why
            };
            set_ticket_error(&mut state, shown.clone());
            answer(&mut sizes);
            while !state.order_sizes.contains_key(&id) {
                tokio::task::yield_now().await;
                sizes.pump(&mut state);
            }
            assert_eq!(error(&state), other.then_some(shown));
        }

        sizes.wanted = None;
        answer(&mut sizes);
        state.now_ns += 86_400 * 1_000_000_000;
        tokio::task::yield_now().await;
        assert!(!sizes.pump(&mut state));
        assert!(state.order_sizes.is_empty() && sizes.asked.is_none());
    }

    #[test]
    fn a_german_share_is_booked_in_euros_and_pays_fees() {
        let (mut state, mut paper) = quoted("SAP.DE", &["USD", "EUR"]);
        market(&mut state, &mut paper, "SAP.DE", Side::Buy);
        let fills = paper.recent_fills(1).unwrap();
        let fee = &fills.first().expect(&state.status_line).fee;
        assert_eq!(fee.currency.code(), "EUR");
        assert!(fee.amount > dec!(0), "not a free US trade");
        assert_eq!(state.paper_positions[0].currency.code(), "EUR");
    }

    #[test]
    fn the_desk_says_what_it_assumes_about_a_london_share() {
        for (symbol, told) in [("BARC.L", true), ("SAP.DE", false)] {
            let (mut state, mut paper) = quoted(symbol, &["USD", "EUR", "GBP"]);
            let id: InstrumentId = symbol.parse().unwrap();
            let unit = if told { "GBp" } else { "EUR" };
            let unit = stockwise_types::QuoteUnit::from_feed(unit).unwrap();
            state.groups[0].rows[0].instrument = id.with_unit(unit);
            for side in [Side::Buy, Side::Sell] {
                market(&mut state, &mut paper, symbol, side);
                let line = &state.status_line;
                assert!(line.starts_with("PAPER FILLED"), "{line}");
                let noted = line.contains("stamp duty");
                assert_eq!(noted, told && side == Side::Buy, "{line}");
            }
        }
    }

    #[test]
    fn a_london_share_is_booked_in_pounds_once_its_price_says_so() {
        let (mut state, mut paper) = quoted("LON:VOD", &["USD", "GBP"]);
        market(&mut state, &mut paper, "VOD.L", Side::Buy);
        assert!(paper.recent_fills(1).unwrap().is_empty());
        assert!(state.status_line.contains("quote currency"));
        let tick = |code, price| stockwise_types::Tick {
            instrument: "VOD.L"
                .parse::<InstrumentId>()
                .unwrap()
                .with_unit(stockwise_types::QuoteUnit::from_feed(code).unwrap()),
            ts_ns: now_ns(),
            last: Price::try_new(price).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        };
        state.apply_quote(&tick("GBp", dec!(1.267)));
        market(&mut state, &mut paper, "VOD.L", Side::Buy);
        let fills = paper.recent_fills(1).unwrap();
        let fill = fills.first().expect(&state.status_line);
        assert_eq!(fill.fee.currency.code(), "GBP");
        assert!(fill.fill_price.as_decimal() < dec!(1.3));
        let total = state.groups[0].rows[0].market_value;
        assert_eq!(total, Some(dec!(12.67)), "10 shares, in pounds");

        // The feed names another currency: the desk says so and books nothing.
        state.apply_quote(&tick("USD", dec!(1.7)));
        market(&mut state, &mut paper, "VOD.L", Side::Sell);
        assert_eq!(paper.recent_fills(9).unwrap().len(), 1);
        assert!(state.status_line.contains("now quotes it in USD"));
    }

    #[test]
    fn a_price_in_another_unit_is_in_no_total_until_the_feed_is_back() {
        let (mut state, mut paper) = quoted("VOD.L", &["GBP"]);
        let tick = |code, price| stockwise_types::Tick {
            instrument: "VOD.L"
                .parse::<InstrumentId>()
                .unwrap()
                .with_unit(stockwise_types::QuoteUnit::from_feed(code).unwrap()),
            ts_ns: now_ns(),
            last: Price::try_new(price).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        };
        state.apply_quote(&tick("GBp", dec!(1.267)));
        market(&mut state, &mut paper, "VOD.L", Side::Buy);
        for (code, price) in [("USD", dec!(1.7)), ("GBP", dec!(126.7))] {
            state.apply_quote(&tick(code, price));
            assert!(note_changed_units(&mut state, &paper));
            let row = &state.groups[0].rows[0];
            assert_eq!((row.market_value, row.unrealized_pnl), (None, None));
            let totals = state.totals();
            assert!(totals.by_currency.is_empty(), "{totals:?}");
            assert_eq!(totals.left_out, 1);
            assert!(
                state
                    .status_line
                    .contains(&format!("now quotes it in {code}"))
            );
            // Said once, and it stays out with every further price.
            state.status_line.clear();
            state.apply_quote(&tick(code, price));
            assert!(!note_changed_units(&mut state, &paper));
            assert_eq!(state.groups[0].rows[0].market_value, None);
        }
        state.apply_quote(&tick("GBp", dec!(1.267)));
        assert!(note_changed_units(&mut state, &paper));
        assert_eq!(state.totals().by_currency[0].value, dec!(12.67));

        // Sold, an order in the new currency is refused and brings no cash in it.
        market(&mut state, &mut paper, "VOD.L", Side::Sell);
        state.apply_quote(&tick("USD", dec!(1.7)));
        market(&mut state, &mut paper, "VOD.L", Side::Buy);
        assert!(state.status_line.contains("now quotes it in USD"));
        assert_eq!(paper.cash_balances().unwrap().len(), 1);
    }

    #[test]
    fn an_old_holding_closes_in_the_currency_it_was_booked_in() {
        let (mut state, mut paper) = quoted("AAPL", &["USD", "INR"]);
        let buy = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let price = Price::try_new(dec!(100)).unwrap();
        let inr = stockwise_types::Currency::INR;
        paper
            .execute_order(&buy, price, inr, &CostModel::none(), &LIMITS)
            .unwrap();
        market(&mut state, &mut paper, "AAPL", Side::Sell);
        let cash = paper.cash_balances().unwrap();
        let usd = cash.iter().find(|m| m.currency != inr).unwrap();
        assert_eq!(usd.amount, dec!(10000), "{}", state.status_line);
        assert_eq!(paper.recent_fills(9).unwrap().len(), 2);
        assert!(state.paper_positions.iter().all(|p| p.lots.is_empty()));
    }

    #[test]
    fn a_stop_with_a_limit_is_not_said_to_trade_at_the_stop() {
        for (limit, said) in [
            (None, "trades once the price is at the stop of 90"),
            (
                Some(dec!(80)),
                "waits for the stop of 90, then for 80 or better, so it may not fill",
            ),
        ] {
            let (mut state, mut paper) = quoted("NVDA", &["USD"]);
            let terms = TicketTerms {
                limit,
                stop: Some(dec!(90)),
                note: None,
            };
            let nvda = "NVDA".to_string();
            submit_order(
                &mut state,
                &mut paper,
                &LIMITS,
                nvda,
                Side::Sell,
                dec!(1),
                terms,
                1,
            );
            let line = &state.status_line;
            assert!(
                line.starts_with("WAITING: ") && line.contains(said),
                "{line}"
            );
        }
    }

    #[test]
    fn a_waiting_order_is_quoted_and_fills_on_a_later_price() {
        let (mut state, mut paper) = quoted("NVDA", &["USD"]);
        let (qty, limit) = (dec!(1), Some(dec!(90)));
        let symbol = "NVDA".to_string();
        handle_submit_order(
            &mut state,
            &mut paper,
            &LIMITS,
            symbol,
            Side::Buy,
            qty,
            limit,
            1,
        );
        assert!(
            state.status_line.starts_with("WAITING:"),
            "{}",
            state.status_line
        );
        // Also while another group is on screen.
        state.groups.clear();
        let nvda: InstrumentId = "NVDA".parse().unwrap();
        assert_eq!(state.quoted_instruments(), std::slice::from_ref(&nvda));

        let tick = |price| Tick {
            instrument: nvda.clone(),
            ts_ns: now_ns(),
            last: Price::try_new(price).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        };
        assert!(!show_tick(&mut state, &mut paper, &LIMITS, tick(dec!(91))));
        assert!(show_tick(&mut state, &mut paper, &LIMITS, tick(dec!(89))));
        assert!(
            state.status_line.starts_with("WAITING ORDER FILLED"),
            "{}",
            state.status_line
        );
        assert!(state.waiting_orders.is_empty());
        assert_eq!(state.paper_positions[0].avg_unit_cost(), Some(dec!(89)));
    }

    /// An order of `run` gets its price here and is booked later, so the desk has to see that it waits for volume.
    #[test]
    fn an_order_of_run_that_gets_its_price_at_the_desk_is_looked_after() {
        let (mut state, mut paper) = quoted("NVDA", &["USD"]);
        let nvda: InstrumentId = "NVDA".parse().unwrap();
        let price = Price::try_new(dec!(100)).unwrap();
        let day = Bar {
            instrument: nvda.clone(),
            open_ts_ns: 0,
            close_ts_ns: 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1000),
        };
        let size = OrderSize::from_bars(&[day]).unwrap();
        let costs = CostModel {
            size: Some(size.limited(stockwise_engine::LimitedBy::Day)),
            ..CostModel::none()
        };
        let order = OrderIntent::Submit {
            client_order_id: "run-1-s-1".into(),
            instrument: nvda.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let (usd, none) = (stockwise_types::Currency::USD, BTreeMap::new());
        let at_ns = now_ns() - 1;
        paper
            .submit_for_next_price(&order, price, usd, &costs, &LIMITS, &none, at_ns)
            .unwrap();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let mut orders = WaitingOrders::new(Arc::new(KeylessRouter::new().unwrap()));
        assert!(!orders.volume_is_due(&state) && orders.volume_asked.is_none());
        let tick = Tick {
            instrument: nvda,
            ts_ns: now_ns(),
            last: price,
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        assert!(show_tick(&mut state, &mut paper, &LIMITS, tick));
        assert!(paper.recent_fills(1).unwrap().is_empty());
        assert!(!orders.volume_is_due(&state), "not at once");
        assert!(orders.volume_asked.is_some(), "but soon");
    }

    /// Desk with prices for AAPL and NVDA, on an account that bought 10 AAPL at 100 weeks ago.
    fn old_holding() -> (DeskState, PaperBackplane) {
        let usd = stockwise_types::Currency::USD;
        let [aapl, nvda]: [InstrumentId; 2] = ["AAPL", "NVDA"].map(|s| s.parse().unwrap());
        let group = crate::WatchGroupState::new("us", vec![aapl.clone(), nvda]);
        let mut state = DeskState::new(vec![group], usd, 1_000);
        state.now_ns = now_ns();
        for row in &mut state.groups[0].rows {
            row.last = Some(Price::try_new(dec!(70)).unwrap());
            row.price_ts_ns = state.now_ns;
            row.status = stockwise_venues::SymbolStatus::Polling;
        }
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(stockwise_types::Money::new(dec!(100000), usd))
            .unwrap();
        let buy = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let then = state.now_ns - 21 * 86_400_000_000_000;
        let (price, free) = (Price::try_new(dec!(100)).unwrap(), CostModel::none());
        let none = std::collections::BTreeMap::new();
        paper
            .submit_for_next_price(&buy, price, usd, &free, &LIMITS, &none, then)
            .unwrap();
        let tick = stockwise_engine::fill::price_quote(aapl, price, then);
        paper.on_market(&tick, &LIMITS, &none, then).unwrap();
        (state, paper)
    }

    /// Quotes 10 for every share, which was split 10 for 1 at the given time. While the flag is set it
    /// does not say so.
    struct AfterSplit(i64, std::sync::atomic::AtomicBool);

    /// Quotes 10 at the given time, and names no split.
    struct NoSplit(i64);

    #[async_trait::async_trait]
    impl MarketFeed for NoSplit {
        fn id(&self) -> &str {
            "test"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            AfterSplit(self.0 - 1, false.into()).fetch_quote(id).await
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_bars_between(
            &self,
            _: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }
    }

    /// Writes down what it is asked for.
    #[derive(Default)]
    struct Asked(std::sync::Mutex<Vec<String>>);

    impl Asked {
        fn note(&self, what: &str, id: &InstrumentId) {
            let asked = format!("{what} {}", id.symbol());
            self.0.lock().unwrap().push(asked);
        }

        fn take(&self) -> Vec<String> {
            let mut asked = std::mem::take(&mut *self.0.lock().unwrap());
            asked.sort();
            asked
        }
    }

    #[async_trait::async_trait]
    impl MarketFeed for Asked {
        fn id(&self) -> &str {
            "test"
        }

        async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
            Err(VenueError::Unsupported("no prices".into()))
        }

        async fn fetch_bars(
            &self,
            id: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            self.note("bars", id);
            Ok(Vec::new())
        }

        async fn fetch_bars_between(
            &self,
            _: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_book(&self, id: &InstrumentId, _: usize) -> Result<OrderBookL2, VenueError> {
            self.note("book", id);
            Err(VenueError::Unsupported("no depth".into()))
        }
    }

    #[tokio::test]
    async fn only_what_is_on_the_screen_is_asked_for_and_only_where_the_cursor_stops() {
        let ids = ["AAA", "BBB", "CCC"].map(|s| s.parse().unwrap()).to_vec();
        let group = crate::WatchGroupState::new("us", ids);
        let usd = stockwise_types::Currency::USD;
        let mut state = DeskState::new(vec![group], usd, 1_000);
        state.sort = crate::SortOrder::Custom;
        let feed = Arc::new(Asked::default());
        let detail = |pane| Detail::new(Arc::clone(&feed) as _, pane, Duration::from_secs(60));
        let mut panes = [detail(DeskTab::Chart), detail(DeskTab::OrderBook)];
        let mut look = async |state: &mut DeskState, rest: Duration| {
            for pane in &mut panes {
                pane.pump(state);
            }
            tokio::time::sleep(rest).await;
            for pane in &mut panes {
                pane.pump(state);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            feed.take()
        };
        let stop = SETTLE + Duration::from_millis(50);
        assert_eq!(look(&mut state, stop).await, [] as [String; 0], "one pane");
        state.size = (160, 40);
        assert_eq!(look(&mut state, stop).await, ["bars AAA", "book AAA"]);
        // Through the list without a stop.
        state.move_selection(1);
        let none: [String; 0] = [];
        assert_eq!(look(&mut state, Duration::from_millis(5)).await, none);
        state.move_selection(1);
        assert_eq!(look(&mut state, stop).await, ["bars CCC", "book CCC"]);
        // With one pane below the chart, and that is not the book.
        state.size = (110, 40);
        state.move_selection(-1);
        assert_eq!(look(&mut state, stop).await, ["bars BBB"]);
        state.focus(DeskTab::OrderBook);
        assert_eq!(look(&mut state, stop).await, ["book BBB"]);
    }

    #[test]
    fn the_chart_gets_every_trade_of_the_account() {
        let (mut state, mut paper) = old_holding();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let [trade] = &state.paper_trades[..] else {
            panic!("{:?}", state.paper_trades);
        };
        assert_eq!((trade.qty, trade.price), (dec!(10), dec!(100)));
        assert_eq!((trade.side, trade.who.as_str()), (Side::Buy, "you"));
        let then = state.now_ns - 21 * 86_400_000_000_000;
        assert_eq!(trade.day, session_day(&trade.instrument, then));
    }

    #[tokio::test]
    async fn the_splits_of_imported_trades_are_asked_for_until_they_are_known() {
        let (mut state, _) = old_holding();
        let aapl = state.groups[0].symbols[0].clone();
        state.sort = crate::SortOrder::Custom;
        let today = session_day(&aapl, state.now_ns);
        state.own_trades = vec![ChartTrade {
            instrument: aapl.clone(),
            day: today - 10,
            at_ns: 0,
            side: Side::Buy,
            qty: dec!(1),
            price: dec!(700),
            who: "you".into(),
        }];
        let feed = Arc::new(AfterSplit(
            state.now_ns - 5 * 86_400_000_000_000,
            true.into(),
        ));
        let mut splits = OwnSplits::new(feed.clone());
        async fn answer(splits: &mut OwnSplits, state: &mut DeskState) {
            while !splits.pump(state) {
                tokio::task::yield_now().await;
            }
        }
        // Nobody asks for the paper account, or on another tab.
        state.own_marks = true;
        assert!(!splits.pump(&mut state) && splits.asked.is_none());
        state.set_tab(DeskTab::Chart);
        answer(&mut splits, &mut state).await;
        assert!(state.own_splits[&aapl].is_err());
        // Not again at once.
        assert!(!splits.pump(&mut state) && splits.asked.is_none());
        feed.1.store(false, std::sync::atomic::Ordering::Relaxed);
        state.now_ns += 71 * 1_000_000_000;
        answer(&mut splits, &mut state).await;
        assert_eq!(state.own_splits[&aapl].as_ref().unwrap().len(), 1);
    }

    /// The same for a reverse split of 1 for 10.
    struct ReverseSplit(i64);

    #[async_trait::async_trait]
    impl MarketFeed for ReverseSplit {
        fn id(&self) -> &str {
            "test"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            AfterSplit(self.0, false.into()).fetch_quote(id).await
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_history(
            &self,
            id: &InstrumentId,
            resolution: &str,
            from_ns: i64,
            to_ns: i64,
        ) -> Result<stockwise_venues::History, VenueError> {
            let split = AfterSplit(self.0, false.into());
            let mut history = split.fetch_history(id, resolution, from_ns, to_ns).await?;
            for split in &mut history.splits {
                split.ratio = stockwise_types::SplitRatio::try_new(dec!(1), dec!(10));
            }
            Ok(history)
        }
    }

    #[async_trait::async_trait]
    impl MarketFeed for AfterSplit {
        fn id(&self) -> &str {
            "test"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            let price = Price::try_new(dec!(10)).unwrap();
            let quote = stockwise_engine::fill::price_quote(id.clone(), price, self.0 + 1);
            let MarketEvent::Tick(tick) = quote else {
                unreachable!()
            };
            Ok(tick)
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_history(
            &self,
            id: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<stockwise_venues::History, VenueError> {
            if self.1.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(VenueError::Http("test".into()));
            }
            let split = stockwise_types::Split {
                instrument: id.clone(),
                ex_ns: self.0,
                ratio: stockwise_types::SplitRatio::try_new(dec!(10), dec!(1)),
            };
            Ok(stockwise_venues::History {
                splits: vec![split],
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn a_desk_that_opens_without_an_answer_about_splits_uses_no_price_of_the_share() {
        let (mut state, mut paper) = old_holding();
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let waits = OrderIntent::Submit {
            client_order_id: "exit".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(5)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let (usd, free) = (stockwise_types::Currency::USD, CostModel::none());
        let then = state.now_ns - 86_400_000_000_000;
        let price = Price::try_new(dec!(100)).unwrap();
        let none = BTreeMap::new();
        paper
            .submit_for_next_price(&waits, price, usd, &free, &LIMITS, &none, then)
            .unwrap();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let venue = Arc::new(AfterSplit(state.now_ns - 60_000_000_000, true.into()));
        let market: Arc<dyn MarketFeed> = Arc::clone(&venue) as _;
        let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
        let mut orders = WaitingOrders::new(market);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(|| Ok(LIMITS)));
        orders.catch_up(&paper).unwrap();
        // From the start on, and after the look has failed.
        assert!(orders.refuses(&state, &paper, "AAPL").is_some());
        for _ in 0..20 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(orders.refuses(&state, &paper, "AAPL").is_some());
        let live = stockwise_engine::fill::price_quote(aapl, price, state.now_ns);
        let MarketEvent::Tick(live) = live else {
            unreachable!()
        };
        orders.kept.push(live);
        orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
        assert_eq!(paper.open_orders().unwrap().len(), 1);

        // The answer: 100 shares at 10, and an order for all of them at 0.50.
        venue.1.store(false, std::sync::atomic::Ordering::Relaxed);
        orders.asked_at = None;
        for _ in 0..200 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            tokio::time::sleep(Duration::from_millis(5)).await;
            if orders.unchecked.is_empty() {
                break;
            }
        }
        assert_eq!(orders.refuses(&state, &paper, "AAPL"), None);
        assert!(
            paper.positions().unwrap().is_empty(),
            "{}",
            state.status_line
        );
        assert_eq!(
            paper.recent_fills(1).unwrap()[0].fill_qty,
            Qty::new(dec!(100))
        );
    }

    /// The desk still shows ten old shares when a command corrects the account to one.
    #[test]
    fn an_order_typed_for_old_shares_is_refused_after_another_program_booked_the_split() {
        let dir = std::env::temp_dir().join(format!("stockwise-desk-two-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("paper.db");
        let (mut state, _) = old_holding();
        let mut paper = PaperBackplane::open(&path).unwrap();
        let (usd, price) = (
            stockwise_types::Currency::USD,
            Price::try_new(dec!(100)).unwrap(),
        );
        paper.deposit(Money::new(dec!(100000), usd)).unwrap();
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let buy = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let (free, none) = (CostModel::none(), BTreeMap::new());
        let then = state.now_ns - 21 * 86_400_000_000_000;
        paper
            .submit_for_next_price(&buy, price, usd, &free, &LIMITS, &none, then)
            .unwrap();
        let tick = stockwise_engine::fill::price_quote(aapl.clone(), price, then);
        paper.on_market(&tick, &LIMITS, &none, then).unwrap();
        sync_paper_state(&mut state, &mut paper).unwrap();
        assert_eq!(state.paper_positions[0].net_qty(), dec!(10));

        let split = stockwise_types::Split {
            instrument: aapl,
            ex_ns: state.now_ns - 60_000_000_000,
            ratio: stockwise_types::SplitRatio::try_new(dec!(1), dec!(10)),
        };
        let mut command = PaperBackplane::open(&path).unwrap();
        command.book_split(&split, state.now_ns).unwrap();

        state.open_order_ticket();
        let ticket = state.order_ticket.as_mut().unwrap();
        (ticket.qty, ticket.limit, ticket.stop) = ("10".into(), "80".into(), "90".into());
        let mut sell = |state: &mut DeskState, qty| {
            let symbol = "AAPL".to_string();
            handle_submit_order(state, &mut paper, &LIMITS, symbol, Side::Sell, qty, None, 1);
        };
        sell(&mut state, dec!(10));
        assert!(
            state.status_line.contains("you hold 1"),
            "{}",
            state.status_line
        );
        let error = state.order_ticket.as_ref().unwrap().error.clone();
        let error = error.unwrap();
        assert!(error.contains("you hold 1"));
        // Its prices are for an old share, too.
        let prices = "Check the limit of 80 and the stop of 90 too. Enter to go on";
        assert!(error.ends_with(prices), "{error}");
        // Enter once more, before anybody has read that, sends nothing, and neither does what was typed.
        let press = |state: &mut DeskState, code| {
            state.handle_key(ratatui::crossterm::event::KeyEvent::from(code))
        };
        assert!(press(&mut state, KeyCode::Char('5')).is_none());
        for _ in 0..3 {
            assert!(press(&mut state, KeyCode::Enter).is_none());
        }
        assert_eq!(state.order_ticket.as_ref().unwrap().qty, "");
        // Now it counts.
        press(&mut state, KeyCode::Char('1'));
        assert!(press(&mut state, KeyCode::Enter).is_some());
        // A split of another share leaves the ticket alone.
        let ticket = state.order_ticket.as_mut().unwrap();
        ticket.note_split(&"MSFT".parse().unwrap());
        assert_eq!((ticket.qty.as_str(), ticket.unread_split), ("1", false));
        // Now the desk shows what is held, and an order for that goes through.
        assert_eq!(state.paper_positions[0].net_qty(), dec!(1));
        sell(&mut state, dec!(1));
        assert!(state.paper_positions.is_empty(), "{}", state.status_line);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The correction cancels the only order of a share and is saved. What follows it is not.
    #[tokio::test]
    async fn a_correction_saved_in_part_leaves_no_share_waiting_for_ever() {
        let dir = std::env::temp_dir().join(format!("stockwise-desk-part-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("paper.db");
        let (mut state, _) = old_holding();
        let mut paper = PaperBackplane::open(&path).unwrap();
        let usd = stockwise_types::Currency::USD;
        paper
            .deposit(stockwise_types::Money::new(dec!(100000), usd))
            .unwrap();
        let price = Price::try_new(dec!(100)).unwrap();
        let odd = OrderIntent::Submit {
            client_order_id: "odd".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Buy,
            // One new share for ten old ones: no whole share is left of this order.
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Limit { price },
            tif: TimeInForce::Gtc,
        };
        let (free, none) = (CostModel::none(), BTreeMap::new());
        let then = state.now_ns - 86_400_000_000_000;
        paper
            .submit_for_next_price(&odd, price, usd, &free, &LIMITS, &none, then)
            .unwrap();
        sync_paper_state(&mut state, &mut paper).unwrap();
        assert_eq!(state.waiting_orders.len(), 1);
        let market: Arc<dyn MarketFeed> = Arc::new(ReverseSplit(state.now_ns - 60_000_000_000));
        let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
        let mut orders = WaitingOrders::new(market);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(|| Ok(LIMITS)));
        orders.catch_up(&paper).unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("DROP TABLE split_checks").unwrap();
        for _ in 0..200 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            tokio::time::sleep(Duration::from_millis(5)).await;
            if orders.task.is_empty() {
                break;
            }
        }
        assert!(
            state.status_line.contains("split_checks"),
            "{}",
            state.status_line
        );
        // The desk shows that the order is gone, and the next look finds nothing to ask for.
        assert!(state.waiting_orders.is_empty());
        orders.asked_at = None;
        orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
        assert_eq!(orders.refuses(&state, &paper, "AAPL"), None);
        drop((paper, other));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_note_does_not_hide_what_another_program_did_to_the_lists() {
        use crate::watchlists::{WatchlistAction, WatchlistSource};
        use stockwise_types::watchlists::{SavedWatchlists, change, changed_at};
        let dir = std::env::temp_dir().join(format!("stockwise-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let [aapl, nvda]: [InstrumentId; 2] = ["AAPL", "NVDA"].map(|s| s.parse().unwrap());
        let src = WatchlistSource {
            path: dir.join("watchlists.json"),
            settings: Vec::new(),
        };
        change(&src.path, |saved| {
            saved.create(&[], "core", vec![aapl.clone()])
        })
        .unwrap();
        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        state.apply_watchlists(SavedWatchlists::load(&src.path).unwrap().lists);
        let seen = changed_at(&src.path);
        let note = || WatchlistAction::SetNote {
            symbol: aapl.clone(),
            text: "wait".into(),
        };
        // Nothing else happened, so the feeds can stay.
        assert!(!apply_watchlist_action(&mut state, &src, note(), seen).modified);

        let seen = changed_at(&src.path);
        change(&src.path, |saved| {
            saved.add(&[], "core", std::slice::from_ref(&nvda))
        })
        .unwrap();
        assert!(apply_watchlist_action(&mut state, &src, note(), seen).modified);
        assert_eq!(state.groups[0].symbols, [aapl.clone(), nvda.clone()]);
        assert!(state.status_line.contains("Saved your note"));

        // A note of another program is shown, and no feed starts again.
        let seen = changed_at(&src.path);
        change(&src.path, |saved| saved.set_note(&nvda, "from elsewhere")).unwrap();
        assert!(!apply_watchlist_action(&mut state, &src, note(), seen).modified);
        assert_eq!(state.notes[&nvda], "from elsewhere");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// As if every price on the desk was made at `ts_ns`. A share can be in several lists.
    fn priced_at(state: &mut DeskState, ts_ns: i64) {
        state.rows_mut().for_each(|row| row.price_ts_ns = ts_ns);
    }

    #[tokio::test]
    async fn a_session_that_opens_during_a_look_needs_another_one() {
        let (mut state, mut paper) = old_holding();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let open_ns = state.now_ns - 60_000_000_000;
        // Asked before the open, the venue names no split.
        let market: Arc<dyn MarketFeed> = Arc::new(NoSplit(open_ns + 1));
        let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
        let mut orders = WaitingOrders::new(market);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(|| Ok(LIMITS)));
        priced_at(&mut state, open_ns - 17 * 3_600_000_000_000);
        orders.note_new_sessions(&state);
        // An exit at 9 for old shares, which the first price of 10 for a new one would fill.
        let exit = OrderIntent::Submit {
            client_order_id: "exit".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(9)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let (usd, free) = (stockwise_types::Currency::USD, CostModel::none());
        let (price, none) = (Price::try_new(dec!(100)).unwrap(), BTreeMap::new());
        paper
            .submit_for_next_price(&exit, price, usd, &free, &LIMITS, &none, open_ns)
            .unwrap();
        orders.catch_up(&paper).unwrap();
        priced_at(&mut state, open_ns + 1);
        for _ in 0..20 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            assert!(orders.refuses(&state, &paper, "AAPL").is_some());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            paper.open_orders().unwrap().len(),
            1,
            "{}",
            state.status_line
        );
        // Sold elsewhere, it is no longer waited for.
        paper = PaperBackplane::open_in_memory().unwrap();
        orders.asked_at = None;
        orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
        assert_eq!(orders.refuses(&state, &paper, "AAPL"), None);
    }

    /// A session has opened, and the row still shows the price of the one before.
    #[tokio::test]
    async fn an_order_on_an_old_price_waits_for_a_look_for_splits() {
        let (mut state, mut paper) = old_holding();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let market: Arc<dyn MarketFeed> = Arc::new(NoSplit(state.now_ns));
        let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
        let mut orders = WaitingOrders::new(market);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(|| Ok(LIMITS)));
        // With a price of now, its first one of the session has asked for a look already.
        assert_eq!(orders.refuses(&state, &paper, "AAPL"), None);
        let old = state.now_ns - 3 * 86_400_000_000_000;
        priced_at(&mut state, old);
        let why = orders.refuses(&state, &paper, "AAPL");
        assert!(why.unwrap().contains("was split"));
        // Nothing of this one is held or ordered.
        assert_eq!(orders.refuses(&state, &paper, "NVDA"), None);
        for _ in 0..200 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            if orders.unchecked.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        state.now_ns = now_ns();
        assert_eq!(orders.refuses(&state, &paper, "AAPL"), None);
    }

    /// Others that use the account must look again themselves when a session opened during the look.
    #[tokio::test]
    async fn a_look_counts_from_when_it_began() {
        let (mut state, mut paper) = old_holding();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let market: Arc<dyn MarketFeed> = Arc::new(NoSplit(state.now_ns));
        let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
        let mut orders = WaitingOrders::new(market);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(|| Ok(LIMITS)));
        orders.catch_up(&paper).unwrap();
        let began_ns = now_ns();
        // The answer is only taken in after the next quarter of an hour has begun.
        state.now_ns = began_ns + 16 * 60 * 1_000_000_000;
        for _ in 0..200 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            if orders.unchecked.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(orders.unchecked.is_empty(), "{}", state.status_line);
        assert_eq!(paper.split_checks(state.now_ns).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_desk_left_open_corrects_a_split_at_the_first_price_of_the_session() {
        let (mut state, mut paper) = old_holding();
        sync_paper_state(&mut state, &mut paper).unwrap();
        let open_ns = state.now_ns - 60_000_000_000;
        let venue = Arc::new(AfterSplit(open_ns, true.into()));
        let market: Arc<dyn MarketFeed> = Arc::clone(&venue) as _;
        let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
        let mut orders = WaitingOrders::new(market);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(|| Ok(LIMITS)));
        // The last price of the evening before asks for nothing.
        priced_at(&mut state, open_ns - 17 * 3_600_000_000_000);
        orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
        assert!(orders.task.is_empty());

        priced_at(&mut state, open_ns + 1);
        // Without an answer nothing is corrected, and no order for that share is sent.
        orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
        while orders.task.try_join_next().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            orders
                .refuses(&state, &paper, "AAPL")
                .unwrap()
                .contains("split")
        );
        assert_eq!(orders.refuses(&state, &paper, "NVDA"), None);
        assert_eq!(paper.positions().unwrap()[0].net_qty(), dec!(10));

        venue.1.store(false, std::sync::atomic::Ordering::Relaxed);
        orders.asked_at = None;
        for _ in 0..200 {
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            tokio::time::sleep(Duration::from_millis(5)).await;
            if orders.unchecked.is_empty() {
                break;
            }
        }
        let held = &state.paper_positions[0];
        let now = (held.net_qty(), held.avg_unit_cost().unwrap());
        assert_eq!(now, (dec!(100), dec!(10)), "{}", state.status_line);
        assert!(
            state.status_line.contains("10 for 1"),
            "{}",
            state.status_line
        );
        // Not again with the next price.
        priced_at(&mut state, open_ns + 2);
        orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
        assert!(orders.task.is_empty() && orders.unchecked.is_empty());
        assert_eq!(orders.refuses(&state, &paper, "AAPL"), None);
    }

    /// Today's result with everything at `price`, and whether every start is known.
    fn today(
        paper: &PaperBackplane,
        price: rust_decimal::Decimal,
    ) -> (rust_decimal::Decimal, bool) {
        let price = Price::try_new(price).unwrap();
        let usd = stockwise_types::Currency::USD;
        let (today, unsure) = paper.ledger().today_pnl(usd, |_| Some(price)).unwrap();
        (today, unsure.is_empty())
    }

    #[test]
    fn a_stale_price_is_not_a_price_of_today() {
        for stale in [true, false] {
            let (mut state, mut paper) = old_holding();
            state.groups[0].rows[0].stale = stale;
            state.groups[0].rows[0].last = Some(Price::try_new(dec!(150)).unwrap());
            market(&mut state, &mut paper, "NVDA", Side::Buy);
            assert_eq!(
                paper.recent_fills(9).unwrap().len(),
                2,
                "{}",
                state.status_line
            );
            // From the cost of 100, or from the 150 seen today. NVDA was bought at 70 and slippage.
            let expected = if stale { dec!(0) } else { dec!(-500) };
            assert_eq!((today(&paper, dec!(100)).0 - dec!(300)).trunc(), expected);
        }
    }

    #[test]
    fn the_desk_passes_on_where_the_day_began() {
        let start = Some(stockwise_engine::StartPrice {
            price: Price::try_new(dec!(71)).unwrap(),
            day: now_ns().div_euclid(86_400_000_000_000),
            made_ns: 0,
        });
        for by_order in [true, false] {
            let (mut state, mut paper) = old_holding();
            state.groups[0].rows[0].start = start;
            if by_order {
                market(&mut state, &mut paper, "NVDA", Side::Buy);
            } else {
                let tick = Tick {
                    instrument: "NVDA".parse().unwrap(),
                    ts_ns: state.now_ns,
                    last: Price::try_new(dec!(70)).unwrap(),
                    size: Qty::ZERO,
                    bid: None,
                    ask: None,
                    session: stockwise_types::SessionState::Regular,
                };
                show_tick(&mut state, &mut paper, &LIMITS, tick);
            }
            let (result, known) = today(&paper, dec!(70));
            assert!(known);
            assert!(result <= dec!(-10) && result > dec!(-20), "{result}");
        }
    }

    #[test]
    fn the_first_order_in_a_new_currency_starts_with_its_cash() {
        let (mut state, mut paper) = quoted("TCS.NS", &["USD"]);
        let limits = RiskLimits {
            max_position_weight_pct: dec!(25),
            ..LIMITS
        };
        let (symbol, qty) = ("TCS.NS".to_string(), dec!(10));
        let side = Side::Buy;
        handle_submit_order(&mut state, &mut paper, &limits, symbol, side, qty, None, 1);
        assert!(
            state.status_line.contains("FILLED"),
            "{}",
            state.status_line
        );
        assert_eq!(paper.cash_balances().unwrap().len(), 2);
    }

    #[test]
    fn the_note_of_the_ticket_is_saved_with_the_order_and_not_with_a_refused_one() {
        let (mut state, mut paper) = quoted("NVDA", &["USD"]);
        for (qty, seq) in [(dec!(1), 1), (dec!(1_000_000), 2)] {
            let terms = TicketTerms {
                note: Some("breakout".into()),
                ..TicketTerms::default()
            };
            let (symbol, side) = ("NVDA".into(), Side::Buy);
            submit_order(
                &mut state, &mut paper, &LIMITS, symbol, side, qty, terms, seq,
            );
        }
        let notes = paper.order_notes().unwrap();
        let fills = paper.recent_fills(9).unwrap();
        assert_eq!((fills.len(), notes.len()), (1, 1), "{}", state.status_line);
        let note = &notes[&fills[0].client_order_id];
        assert_eq!(note.note.as_deref(), Some("breakout"));
    }

    #[test]
    fn the_settings_file_and_the_key_both_halt_a_running_desk() {
        use std::sync::Mutex;
        let file = Arc::new(Mutex::new(Ok(LIMITS)));
        let read = Arc::clone(&file);
        let mut risk = LiveRisk::new(LIMITS, Arc::new(move || read.lock().unwrap().clone()));
        let (mut state, mut paper) = quoted("NVDA", &["USD"]);
        let mut order = |state: &mut DeskState, side, qty| {
            let before = paper.recent_fills(99).unwrap().len();
            submit_with_live_limits(
                state,
                &mut paper,
                &mut risk,
                "NVDA".into(),
                side,
                qty,
                TicketTerms::default(),
                1,
            );
            paper.recent_fills(99).unwrap().len() > before
        };
        let armed = RiskLimits {
            kill_switch_armed: true,
            ..LIMITS
        };
        assert!(order(&mut state, Side::Buy, dec!(10)));

        *file.lock().unwrap() = Ok(armed);
        assert!(!order(&mut state, Side::Buy, dec!(1)));
        assert_eq!(state.halted_by().unwrap(), "settings file");
        assert!(order(&mut state, Side::Sell, dec!(1)));
        // The key cannot undo the file, nor the file the key.
        state.toggle_kill_switch();
        assert_eq!(state.halted_by().unwrap(), "you (!) and settings file");
        state.toggle_kill_switch();
        assert!(!order(&mut state, Side::Buy, dec!(1)));
        state.toggle_kill_switch();
        *file.lock().unwrap() = Ok(LIMITS);
        assert!(!order(&mut state, Side::Buy, dec!(1)));
        assert_eq!(state.halted_by().unwrap(), "you (!)");
        state.toggle_kill_switch();

        *file.lock().unwrap() = Err("broken line 3".into());
        assert!(!order(&mut state, Side::Buy, dec!(1)));
        assert!(
            state.status_line.contains("broken line 3"),
            "{}",
            state.status_line
        );
        assert!(order(&mut state, Side::Sell, dec!(1)));
        *file.lock().unwrap() = Ok(LIMITS);
        assert!(order(&mut state, Side::Buy, dec!(1)));
        assert_eq!(state.halted_by(), None);
    }

    #[test]
    fn a_fill_keeps_the_cursor_and_an_open_form_on_their_share() {
        let (mut state, mut paper) = old_holding();
        state.sort = crate::SortOrder::Value;
        sync_paper_state(&mut state, &mut paper).unwrap();
        state.select(Some(&"NVDA".parse().unwrap()));
        assert_eq!(state.selected_row, 1);
        state.open_order_ticket();
        let symbol = "NVDA".to_string();
        let form = state.order_ticket.clone();
        let (side, qty) = (Side::Buy, dec!(20));
        handle_submit_order(&mut state, &mut paper, &LIMITS, symbol, side, qty, None, 1);
        assert_eq!(state.selected_row, 0, "{}", state.status_line);
        assert_eq!(state.selected_instrument().unwrap().symbol(), "NVDA");
        state.order_ticket = form;
        sync_paper_state(&mut state, &mut paper).unwrap();
        assert!(state.order_ticket.unwrap().symbol.contains("NVDA"));
    }

    #[test]
    fn the_change_is_never_measured_from_the_close_of_another_session() {
        let (mut state, _) = quoted("NVDA", &[]);
        let price = |p| Price::try_new(p).unwrap();
        let tick = |hours: i64, last| Tick {
            instrument: "NVDA".parse().unwrap(),
            ts_ns: hours * 3_600_000_000_000,
            last: price(last),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        };
        let evening = tick(100, dec!(110));
        state.apply_quote(&evening);
        state.apply_prev_close(&evening, Some(price(dec!(100))), 0);
        let change = |state: &DeskState| state.groups[0].rows[0].change_pct;
        assert_eq!(change(&state), Some(dec!(10)));
        let morning = tick(118, dec!(121));
        state.apply_quote(&morning);
        assert_eq!(change(&state), None, "100 is the close before the last one");
        state.apply_prev_close(&morning, Some(price(dec!(110))), 0);
        assert_eq!(change(&state), Some(dec!(10)));
    }

    #[test]
    fn a_price_after_hours_goes_without_a_date() {
        let (mut state, _) = old_holding();
        state.groups[0].rows[0].session = stockwise_types::SessionState::PostMarket;
        let dates = state.quote_dates();
        let ts = |symbol: &str| dates[&symbol.parse::<InstrumentId>().unwrap()].ts_ns;
        assert_eq!((ts("AAPL"), ts("NVDA")), (None, Some(state.now_ns)));
    }

    fn trade(symbol: &str, price: rust_decimal::Decimal, ts_ns: i64) -> Tick {
        let price = Price::try_new(price).unwrap();
        let quote = stockwise_engine::fill::price_quote(symbol.parse().unwrap(), price, ts_ns);
        let MarketEvent::Tick(tick) = quote else {
            unreachable!()
        };
        tick
    }

    /// 100 AAPL bought at 100 are split 10 for 1, and cost 10 each. That is no loss of 9,000, for which a buy of
    /// NVDA that waits would be ended. Without an answer about the split it goes on waiting.
    #[tokio::test]
    async fn a_split_of_one_share_does_not_end_the_order_of_another() {
        const TIGHT: RiskLimits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
        const DAY_NS: i64 = 86_400_000_000_000;
        // Before the open new shares trade already, and a source that answers names no split yet. A desk that starts
        // then has never seen the price of an old one.
        for (answers, early, starts) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (false, true, false),
            (false, false, true),
            (true, true, true),
        ] {
            let (mut state, mut paper) = old_holding();
            let (usd, free) = (stockwise_types::Currency::USD, CostModel::none());
            let px = |price| Price::try_new(price).unwrap();
            let marks = BTreeMap::from([("AAPL".parse().unwrap(), px(dec!(100)))]);
            let yesterday = state.now_ns - DAY_NS;
            for (id, symbol, qty, order_type, price) in [
                ("more", "AAPL", dec!(90), OrderType::Market, dec!(100)),
                (
                    "waits",
                    "NVDA",
                    dec!(1),
                    OrderType::Limit {
                        price: px(dec!(69)),
                    },
                    dec!(70),
                ),
            ] {
                let order = OrderIntent::Submit {
                    client_order_id: id.into(),
                    instrument: symbol.parse().unwrap(),
                    side: Side::Buy,
                    qty: Qty::new(qty),
                    order_type,
                    tif: TimeInForce::Gtc,
                };
                paper
                    .submit_for_next_price(&order, px(price), usd, &free, &TIGHT, &marks, yesterday)
                    .unwrap();
                let event = MarketEvent::Tick(trade(symbol, price, yesterday));
                paper.on_market(&event, &TIGHT, &marks, yesterday).unwrap();
            }
            sync_paper_state(&mut state, &mut paper).unwrap();
            let open_ns = state.now_ns - 60_000_000_000;
            let market: Arc<dyn MarketFeed> = if answers && early {
                Arc::new(NoSplit(open_ns))
            } else {
                Arc::new(AfterSplit(open_ns, (!answers).into()))
            };
            let mut feeds = DeskFeeds::new(Arc::clone(&market), LiveConfig::default());
            let mut orders = WaitingOrders::new(market);
            let mut risk = LiveRisk::new(TIGHT, Arc::new(|| Ok(TIGHT)));
            // Before the open the desk read that the day began at the last close, per old share.
            let aapl: InstrumentId = "AAPL".parse().unwrap();
            for row in state.rows_mut().filter(|row| row.instrument == aapl) {
                row.price_ts_ns = open_ns - 17 * 3_600_000_000_000;
                row.last = (!starts).then(|| px(dec!(100)));
                let start = stockwise_engine::StartPrice {
                    price: px(dec!(100)),
                    day: now_ns().div_euclid(DAY_NS),
                    made_ns: row.price_ts_ns,
                };
                row.start = (!starts).then_some(start);
            }
            if starts {
                orders.catch_up(&paper).unwrap();
            } else {
                orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            }
            // The first price of a new share.
            let mut first = trade("AAPL", dec!(10), open_ns + 1);
            if early {
                first.session = SessionState::PreMarket;
            }
            state.apply_quote(&first);
            for _ in 0..40 {
                orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let held = paper.positions().unwrap()[0].net_qty();
            let split = answers && !early;
            assert_eq!(held, if split { dec!(1000) } else { dec!(100) });
            // One sent by hand is refused for the right reason.
            if !split {
                submit_with_live_limits(
                    &mut state,
                    &mut paper,
                    &mut risk,
                    "NVDA".into(),
                    Side::Buy,
                    dec!(1),
                    TicketTerms::default(),
                    1,
                );
                let said = &state.status_line;
                assert!(said.contains("AAPL") && !said.contains("loss of"), "{said}");
            }
            // The price reaches the buy of the other share.
            let price = trade("NVDA", dec!(68.9), state.now_ns);
            state.apply_quote(&price);
            orders.kept.push(price);
            orders.pump(&mut state, &mut paper, &mut risk, &mut feeds);
            let filled = paper.fills_for_order("waits").unwrap().len();
            let open = paper.open_orders().unwrap().len();
            let want = if split { (1, 0) } else { (0, 1) };
            assert_eq!((filled, open), want, "{}", state.status_line);
        }
    }

    #[test]
    fn approve_proposal_rejects_short_sell_and_does_not_double_approve() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-tui-queue-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();

        let mut queue = stockwise_engine::ProposalQueue::open(&qpath).unwrap();
        let stockwise_engine::StageOutcome::Staged(p) = queue
            .stage(stockwise_engine::NewProposal {
                strategy: "sma-cross".into(),
                instrument: "AAPL".parse().unwrap(),
                side: Side::Sell,
                qty: dec!(5),
                reference_price: dec!(180),
                currency: stockwise_types::Currency::USD,
                order_type: OrderType::Market,
                cost_model: "us-zero".into(),
                charges: stockwise_engine::Charges::default(),
                fees: dec!(0),
                exit_fees: dec!(0),
                breakeven_price: Some(dec!(180)),
                risk_verdict: stockwise_engine::RiskVerdict::Allowed,
                rationale: "exit signal".into(),
                created_ns: now_ns,
                expires_ns: now_ns + stockwise_engine::DEFAULT_TTL_NS,
            })
            .unwrap()
        else {
            panic!("expected staged");
        };

        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        let mut paper = PaperBackplane::open(&paper_db).unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
        let mut risk = LiveRisk::new(limits, Arc::new(move || Ok(limits)));

        approve_proposal(&mut state, &mut paper, &mut risk, &paper_db, &p.id);
        assert!(
            state.status_line.contains("rejected"),
            "{}",
            state.status_line
        );
        assert!(paper.open_orders().unwrap().is_empty());
        // Reverted to pending with reason recorded.
        let stored = queue.get_read_only(&p.id, now_ns + 1).unwrap().unwrap();
        assert_eq!(stored.status, stockwise_engine::ProposalStatus::Pending);
        assert!(stored.decision_reason.is_some());

        // Claiming in-flight prevents a second approval from submitting.
        queue.begin_approval(&p.id, now_ns + 2).unwrap();
        approve_proposal(&mut state, &mut paper, &mut risk, &paper_db, &p.id);
        assert!(
            state.status_line.contains("approving"),
            "{}",
            state.status_line
        );
        assert!(paper.open_orders().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approve_proposal_respects_halt_key_and_advances_attempt_on_retry() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-tui-queue-halt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();

        let mut queue = stockwise_engine::ProposalQueue::open(&qpath).unwrap();
        let stockwise_engine::StageOutcome::Staged(p) = queue
            .stage(stockwise_engine::NewProposal {
                strategy: "sma-cross".into(),
                instrument: "NVDA".parse().unwrap(),
                side: Side::Buy,
                qty: dec!(2),
                reference_price: dec!(100),
                currency: stockwise_types::Currency::USD,
                order_type: OrderType::Market,
                cost_model: "us-zero".into(),
                charges: stockwise_engine::Charges::default(),
                fees: dec!(0),
                exit_fees: dec!(0),
                breakeven_price: Some(dec!(100)),
                risk_verdict: stockwise_engine::RiskVerdict::Allowed,
                rationale: "buy signal".into(),
                created_ns: now_ns,
                expires_ns: now_ns + stockwise_engine::DEFAULT_TTL_NS,
            })
            .unwrap()
        else {
            panic!("expected staged");
        };

        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        state.kill_switch_armed = true;
        let mut paper = PaperBackplane::open(&paper_db).unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
        let mut risk = LiveRisk::new(limits, Arc::new(move || Ok(limits)));

        approve_proposal(&mut state, &mut paper, &mut risk, &paper_db, &p.id);
        assert!(
            state.status_line.contains("kill switch"),
            "{}",
            state.status_line
        );
        let after_halt = queue.get_read_only(&p.id, now_ns + 1).unwrap().unwrap();
        assert_eq!(after_halt.status, stockwise_engine::ProposalStatus::Pending);
        assert_eq!(after_halt.approval_attempt, 1);

        // Clearing the halt key allows retry to succeed with queue-prop-1-a1.
        state.kill_switch_armed = false;
        approve_proposal(&mut state, &mut paper, &mut risk, &paper_db, &p.id);
        assert!(
            state.status_line.contains("queue-prop-1-a1"),
            "{}",
            state.status_line
        );
        let approved = queue.get_read_only(&p.id, now_ns + 2).unwrap().unwrap();
        assert_eq!(approved.status, stockwise_engine::ProposalStatus::Approved);
        assert_eq!(
            approved.execution_order_id.as_deref(),
            Some("queue-prop-1-a1")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approve_proposal_uses_current_desk_marks_for_other_holdings() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-tui-queue-marks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let nvda: InstrumentId = "NVDA".parse().unwrap();

        let mut paper = PaperBackplane::open(&paper_db).unwrap();
        paper
            .begin_currency(stockwise_types::Currency::USD)
            .unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
        let buy_aapl = OrderIntent::Submit {
            client_order_id: "seed-aapl".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        paper
            .execute_order(
                &buy_aapl,
                Price::try_new(dec!(150)).unwrap(),
                stockwise_types::Currency::USD,
                &CostModel::none(),
                &limits,
            )
            .unwrap();

        let mut queue = stockwise_engine::ProposalQueue::open(&qpath).unwrap();
        let stockwise_engine::StageOutcome::Staged(p) = queue
            .stage(stockwise_engine::NewProposal {
                strategy: "sma-cross".into(),
                instrument: nvda.clone(),
                side: Side::Buy,
                qty: dec!(2),
                reference_price: dec!(120),
                currency: stockwise_types::Currency::USD,
                order_type: OrderType::Market,
                cost_model: "us-zero".into(),
                charges: stockwise_engine::Charges::default(),
                fees: dec!(0),
                exit_fees: dec!(0),
                breakeven_price: Some(dec!(120)),
                risk_verdict: stockwise_engine::RiskVerdict::Allowed,
                rationale: "buy nvda".into(),
                created_ns: now_ns,
                expires_ns: now_ns + stockwise_engine::DEFAULT_TTL_NS,
            })
            .unwrap()
        else {
            panic!("expected staged");
        };

        let group = crate::WatchGroupState::new("us", vec![aapl.clone(), nvda]);
        let mut state = DeskState::new(vec![group], stockwise_types::Currency::USD, 1_000);
        state.groups[0].rows[0].status = stockwise_venues::SymbolStatus::Polling;
        state.apply_quote(&Tick {
            instrument: aapl,
            ts_ns: now_ns,
            last: Price::try_new(dec!(155)).unwrap(),
            size: Qty::new(dec!(10)),
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        });
        let mut risk = LiveRisk::new(limits, Arc::new(move || Ok(limits)));

        approve_proposal(&mut state, &mut paper, &mut risk, &paper_db, &p.id);
        assert!(
            state.status_line.starts_with("Approved prop-1"),
            "{}",
            state.status_line
        );
        let stored = queue.get_read_only(&p.id, now_ns + 1).unwrap().unwrap();
        assert_eq!(stored.status, stockwise_engine::ProposalStatus::Approved);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approve_proposal_recovers_in_flight_existing_paper_order() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-tui-queue-recover-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();
        let nvda: InstrumentId = "NVDA".parse().unwrap();

        let mut queue = stockwise_engine::ProposalQueue::open(&qpath).unwrap();
        let stockwise_engine::StageOutcome::Staged(p) = queue
            .stage(stockwise_engine::NewProposal {
                strategy: "sma-cross".into(),
                instrument: nvda.clone(),
                side: Side::Buy,
                qty: dec!(1),
                reference_price: dec!(100),
                currency: stockwise_types::Currency::USD,
                order_type: OrderType::Market,
                cost_model: "us-zero".into(),
                charges: stockwise_engine::Charges::default(),
                fees: dec!(0),
                exit_fees: dec!(0),
                breakeven_price: Some(dec!(100)),
                risk_verdict: stockwise_engine::RiskVerdict::Allowed,
                rationale: "buy nvda".into(),
                created_ns: now_ns,
                expires_ns: now_ns + stockwise_engine::DEFAULT_TTL_NS,
            })
            .unwrap()
        else {
            panic!("expected staged");
        };
        queue.begin_approval(&p.id, now_ns + 1).unwrap();

        // Simulate paper order having committed before crash/finish_approval.
        let mut paper = PaperBackplane::open(&paper_db).unwrap();
        paper
            .begin_currency(stockwise_types::Currency::USD)
            .unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
        paper
            .execute_order(
                &OrderIntent::Submit {
                    client_order_id: "queue-prop-1".into(),
                    instrument: nvda,
                    side: Side::Buy,
                    qty: Qty::new(dec!(1)),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Ioc,
                },
                Price::try_new(dec!(100)).unwrap(),
                stockwise_types::Currency::USD,
                &CostModel::none(),
                &limits,
            )
            .unwrap();

        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        let mut risk = LiveRisk::new(limits, Arc::new(move || Ok(limits)));
        approve_proposal(&mut state, &mut paper, &mut risk, &paper_db, &p.id);
        assert!(
            state.status_line.contains("Recovered approved prop-1"),
            "{}",
            state.status_line
        );
        let stored = queue.get_read_only(&p.id, now_ns + 2).unwrap().unwrap();
        assert_eq!(stored.status, stockwise_engine::ProposalStatus::Approved);
        assert_eq!(stored.execution_order_id.as_deref(), Some("queue-prop-1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_logs_keeps_prior_entries_and_retries_after_read_failure() {
        use stockwise_engine::{Answer, LogEntry, SignalLog};
        let dir =
            std::env::temp_dir().join(format!("stockwise-tui-logs-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let logs = crate::auto::SavedLogs {
            signals: dir.join("signals.db"),
            screens: dir.join("screens.db"),
        };
        // Saturday, 2 January 2027, 12:00 UTC.
        let t0: i64 = 1_798_891_200 * 1_000_000_000;
        let log = SignalLog::open(&logs.signals).unwrap();
        log.add(&LogEntry {
            made_at_ns: 1,
            day: "2026-12-31".parse().unwrap(),
            since: None,
            instrument: "AAPL".parse::<InstrumentId>().unwrap().canonical(),
            currency: stockwise_types::Currency::USD,
            answer: Answer::Enter,
            close: dec!(100),
            official_close: true,
            source: "yahoo".into(),
            strategy: "cross".into(),
            settings: "a".into(),
            settings_hash: "a".into(),
            version: "0.9.0".into(),
        })
        .unwrap();
        drop(log);

        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        let mut stamp = LogsSeen::default();
        assert!(refresh_logs(&mut state, &logs, &mut stamp, t0));
        let ok_stamp = stamp;
        assert!(ok_stamp.good.is_some());
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].symbols, ["AAPL".parse().unwrap()]);

        // Simulate a corrupt/unreadable signals.db update.
        let backup = dir.join("signals.bak");
        std::fs::rename(&logs.signals, &backup).unwrap();
        std::fs::write(&logs.signals, "temporarily unreadable").unwrap();
        assert!(refresh_logs(&mut state, &logs, &mut stamp, t0));
        // Stamp must NOT advance on error, and prior AAPL entry must remain.
        assert_eq!(stamp.good, ok_stamp.good);
        assert_eq!(state.groups[0].symbols, ["AAPL".parse().unwrap()]);
        assert!(
            state.status_line.contains("keeping previous"),
            "{}",
            state.status_line
        );

        // The unchanged file is left alone for a while, and its problem is told once.
        state.status_line.clear();
        assert!(!refresh_logs(&mut state, &logs, &mut stamp, t0 + 1));
        let retried = stamp.failed;
        refresh_logs(&mut state, &logs, &mut stamp, t0 + LOGS_RETRY_NS);
        assert_ne!(stamp.failed, retried);
        assert!(state.status_line.is_empty());

        // Restore valid DB with a new signal and verify retry picks it up.
        std::fs::remove_file(&logs.signals).unwrap();
        std::fs::rename(&backup, &logs.signals).unwrap();
        let log = SignalLog::open(&logs.signals).unwrap();
        log.add(&LogEntry {
            made_at_ns: 2,
            day: "2027-01-01".parse().unwrap(),
            since: None,
            instrument: "MSFT".parse::<InstrumentId>().unwrap().canonical(),
            currency: stockwise_types::Currency::USD,
            answer: Answer::Hold,
            close: dec!(200),
            official_close: true,
            source: "yahoo".into(),
            strategy: "cross".into(),
            settings: "a".into(),
            settings_hash: "a".into(),
            version: "0.9.0".into(),
        })
        .unwrap();
        drop(log);

        assert!(refresh_logs(&mut state, &logs, &mut stamp, t0));
        assert_ne!(stamp, ok_stamp);
        assert_eq!(state.groups[0].symbols.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_logs_expires_signals_after_seven_days_without_file_change() {
        use stockwise_engine::{Answer, LogEntry, SignalLog};
        let dir =
            std::env::temp_dir().join(format!("stockwise-tui-logs-expiry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let logs = crate::auto::SavedLogs {
            signals: dir.join("signals.db"),
            screens: dir.join("screens.db"),
        };
        let log = SignalLog::open(&logs.signals).unwrap();
        log.add(&LogEntry {
            made_at_ns: 1,
            day: "2026-12-26".parse().unwrap(),
            since: None,
            instrument: "AAPL".parse::<InstrumentId>().unwrap().canonical(),
            currency: stockwise_types::Currency::USD,
            answer: Answer::Enter,
            close: dec!(100),
            official_close: true,
            source: "yahoo".into(),
            strategy: "cross".into(),
            settings: "a".into(),
            settings_hash: "a".into(),
            version: "0.9.0".into(),
        })
        .unwrap();
        drop(log);

        // Saturday, 2 January 2027, 12:00 UTC (7 days after 2026-12-26 -> still shown).
        let day_7: i64 = 1_798_891_200 * 1_000_000_000;
        let day_8: i64 = day_7 + 86_400 * 1_000_000_000;
        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        let mut stamp = LogsSeen::default();
        assert!(refresh_logs(&mut state, &logs, &mut stamp, day_7));
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].symbols, ["AAPL".parse().unwrap()]);

        // Same day: no re-read needed.
        assert!(!refresh_logs(&mut state, &logs, &mut stamp, day_7));
        // Advance clock to day 8 with no change to signals.db: signal expires.
        // Because Signals is active on screen (index 0), it stays visible as empty.
        assert!(refresh_logs(&mut state, &logs, &mut stamp, day_8));
        assert_eq!(state.groups.len(), 1);
        assert!(state.groups[0].symbols.is_empty());

        // With another list active on screen, the expired Signals list disappears.
        let mut other_state = DeskState::new(
            vec![crate::WatchGroupState::new(
                "core",
                vec!["MSFT".parse().unwrap()],
            )],
            stockwise_types::Currency::USD,
            1_000,
        );
        let mut other_stamp = LogsSeen::default();
        assert!(refresh_logs(
            &mut other_state,
            &logs,
            &mut other_stamp,
            day_7
        ));
        assert_eq!(other_state.groups.len(), 2);
        assert!(refresh_logs(
            &mut other_state,
            &logs,
            &mut other_stamp,
            day_8
        ));
        assert_eq!(other_state.groups.len(), 1);
        assert_eq!(other_state.groups[0].name, "core");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_paper_picks_up_external_paper_db_writes() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-tui-paper-refresh-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paper_db = dir.join("paper.db");

        let mut paper = PaperBackplane::open(&paper_db).unwrap();
        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 1_000);
        let mut stamp = Some(crate::auto::db_stamp(&paper_db));
        sync_paper_state(&mut state, &mut paper).unwrap();
        assert!(state.paper_positions.is_empty());
        assert!(!refresh_paper(
            &mut state, &mut paper, &paper_db, &mut stamp
        ));

        // Another connection writes a fill to the WAL-backed paper.db.
        let mut other = PaperBackplane::open(&paper_db).unwrap();
        other
            .begin_currency(stockwise_types::Currency::USD)
            .unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
        other
            .execute_order(
                &OrderIntent::Submit {
                    client_order_id: "ext-1".into(),
                    instrument: "NVDA".parse().unwrap(),
                    side: Side::Buy,
                    qty: Qty::new(dec!(2)),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Ioc,
                },
                Price::try_new(dec!(120)).unwrap(),
                stockwise_types::Currency::USD,
                &CostModel::none(),
                &limits,
            )
            .unwrap();

        assert!(refresh_paper(&mut state, &mut paper, &paper_db, &mut stamp));
        assert_eq!(state.paper_positions.len(), 1);
        assert_eq!(state.paper_positions[0].instrument.symbol(), "NVDA");
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].name, "Paper");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
