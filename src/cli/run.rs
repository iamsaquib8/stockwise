//! `stockwise run`: trades a strategy on the finished bars that `backtest` reads.
//!
//! The strategy sees finished bars only. The orders it decides on fill on later live quotes, by the
//! same fill model as a backtest.

use crate::cli::best_days::{self, BestDays};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::exchange_time::{hours_known, local_date, next_local_day, time_zone};
use crate::cli::pause::{self, PAUSED, Pause, Pauses};
use crate::cli::run_days::{self, Days};
use crate::cli::run_log::{self, Asked, Line, RunLog, Seen};
use crate::cli::runtime::{default_backtest_symbols_or_fallback, parse_ids};
use crate::cli::screens::once as screen;
use crate::cli::{OutputFormat, account, figures, history, orders, paper, references, symbols};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use stockwise_bus::holidays::{
    DayStatus, ExtraDays, closed_holiday, day_status, is_trading_day, list_ended_notes,
    session_window_ns,
};
use stockwise_bus::hours::{self, Hours, session_day};
use stockwise_bus::notice::{self, Kind, Notice};
use stockwise_bus::{Clock, SimulatedClock, TzRule, WallClock};
use stockwise_engine::calendar::{is_long, week_start};
use stockwise_engine::{
    Broker, ByVolume, CostModel, DEFAULT_ORDER_QTY, EngineError, LimitedBy, LossLimit, NewPrice,
    OpenOrder, OrderSize, PaperBackplane, PortfolioLedger, PriceList, Proposal, ProposalQueue,
    ProposalStatus, Reason, SplitCheck, Strategy, StrategyKind, end_bars, ends_of_time,
    fill::is_one_shot, first_attempt, price_jumped, resolve_strategy_source, step,
};
use stockwise_mcp::runs::RunFile;
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, Price, Qty,
    SessionState, Side, StartingCash, Tick,
};
use stockwise_vault::{SegmentKind, Vault, series_key};
use stockwise_venues::frames::{Known, LATE_MINUTE_NS};
use stockwise_venues::risk::{ForWaiting, LiveRisk};
use stockwise_venues::{
    History, KeylessRouter, LiveConfig, LiveFeed, MarketFeed, OddBar, TimeFrame, VenueError,
    ensure_bookable, ensure_supported, history::days_between, history::leave_out_idle,
    history::unofficial_text, splits, waiting, with_currency,
};
use tokio::sync::mpsc::Receiver;

#[path = "run_once.rs"]
mod once;
pub(super) use once::{Wait, parse_wait, tell_failure, without_home};

const SECOND_NS: i64 = 1_000_000_000;
const MINUTE_NS: i64 = 60 * SECOND_NS;
const HOUR_NS: i64 = 60 * MINUTE_NS;
const DAY_NS: i64 = 24 * HOUR_NS;

/// Closing prices are still published for some minutes after a session ends. An order decided on
/// its last bar must not fill on them: a backtest fills it at the next session's open.
const AFTER_CLOSE_NS: i64 = 2 * HOUR_NS;
/// How long after the close a venue's last price stands in for the official close at the earliest.
const LAST_PRICE_SETTLED_NS: i64 = 5 * MINUTE_NS;
/// Why `run` does not decide on an Indian day as soon as normal trading ends.
const INDIA_WAITS: &str = "note: a day in India is decided on 30 minutes after normal trading, at 16:00 there. Its \
     closing price can come from an auction that ends at 15:45, and free prices are up to 15 minutes late";
/// How long after its end a bar that the rules look at is waited for, before a decision goes without
/// it. Orders on daily bars fill at the next open, orders on minute bars right away.
const REFERENCE_DAY_WAIT_NS: i64 = HOUR_NS;
const REFERENCE_MINUTE_WAIT_NS: i64 = 20 * SECOND_NS;
/// The same for bars that are built from minutes, whose last minute can come late, and for a week, which
/// may only be known to be over on Saturday.
const REFERENCE_PART_WAIT_NS: i64 = LATE_MINUTE_NS + MINUTE_NS;
const REFERENCE_WEEK_WAIT_NS: i64 = 48 * HOUR_NS;
/// How long after its end a strategy with `max_positions` waits for the bar of each share before it chooses. Its
/// sales do not wait. A share of which nothing is traded for some minutes has no bar for them.
const CHOOSE_MINUTE_WAIT_NS: i64 = 20 * SECOND_NS;
const CHOOSE_PART_WAIT_NS: i64 = MINUTE_NS;
const CHOOSE_DAY_WAIT_NS: i64 = HOUR_NS;
const CHOOSE_WEEK_WAIT_NS: i64 = 48 * HOUR_NS;
/// Days that end at most this far apart are of one time.
const CLOSES_APART_NS: i64 = 3 * HOUR_NS;

/// How far back daily bars of an Indian share are asked for again. A day without trading is only known by
/// the close before it, and by the share having a volume on other days.
const IDLE_CONTEXT_NS: i64 = 30 * DAY_NS;

/// Longest the loop sleeps, so that it notices an opening market or a woken computer.
const MAX_SLEEP_NS: i64 = 30 * SECOND_NS;
/// Pause between two looks whether the market of a listed holiday opened after all.
const HOLIDAY_LOOK_NS: i64 = 10 * MINUTE_NS;
/// Free prices are up to 20 minutes late. When none of the day is there this long after the usual open, it is closed.
const HOLIDAY_SURE_NS: i64 = 30 * MINUTE_NS;

/// How long the first prices of a session wait for that of another share, whose buy was placed first or
/// next to theirs and is paid from the same cash.
const TOGETHER_NS: i64 = MINUTE_NS;

/// No session has a break this long, so after it a price can be the first of a new session, and that
/// the first of new shares after a split.
const NEW_SESSION_NS: i64 = 4 * HOUR_NS;

/// Pause before splits are asked for again, when there was no answer or the last price is too old.
const SPLIT_RETRY_NS: i64 = 10 * SECOND_NS;

/// Pause before bars are loaded again when those of the new shares are not there.
const RELOAD_PAUSE: Duration = Duration::from_secs(60);

/// A pause of the loop longer than this means the computer slept.
const SLEPT_NS: i64 = 5 * MINUTE_NS;

/// After a minute has ended, its volume can still change for so long.
const VOLUME_SETTLED_NS: i64 = 10 * SECOND_NS;

/// Shares whose volume is asked for one after the other before quotes are looked at again.
const VOLUMES_AT_ONCE: usize = 5;
/// Longest the loop waits for one of those answers.
const VOLUME_TIMEOUT: Duration = Duration::from_secs(10);

/// `run` on the paper account, until Ctrl+C or, with the `wait` of `--once`, until the finished day is decided on.
#[allow(clippy::too_many_arguments)]
pub(super) async fn paper(
    cfg: &WorkspaceConfig,
    config: Option<&std::path::Path>,
    strategy_spec: &str,
    symbols: &[String],
    list: Option<&str>,
    size: Option<&str>,
    resolution: &str,
    wait: Option<Wait>,
    propose: bool,
    format: OutputFormat,
) -> Result<()> {
    let once = wait.is_some();
    let ids = parse_ids(&default_backtest_symbols_or_fallback(symbols))?;
    let frame = history::time_frame(resolution)?;
    if once {
        once::ensure_possible(&ids, frame)?;
    }
    let feed = Arc::new(KeylessRouter::new()?);
    if let (Some(first), Some(wait)) = (ids.first(), wait) {
        once::connected(&*feed, first, &WallClock::new(), wait).await?;
    }
    let ids = InstrumentId::one_per_listing(ids);
    if let Some(note) = account::told_at_start() {
        eprintln!("{note}");
    }
    eprintln!("{}", history::loading_text(&ids));
    let ask = |id: &InstrumentId| id.currency_from_feed() && id.unit().is_none();
    let asked = ids.iter().filter(|id| ask(id)).count();
    let mut loading = history::Loading::new("currencies", asked);
    let mut listed = Vec::new();
    for id in ids {
        if !hours_known(&id) {
            bail_invalid!(
                "`run` does not know the trading days and hours of {id}'s exchange, so it cannot tell when a bar is finished; `order` and `backtest` work with it"
            );
        }
        ensure_supported(&id)?;
        history::ensure_frame(frame, &id)?;
        let place = ask(&id).then(|| loading.next(&id)).flatten();
        let known = with_currency(&*feed, &id)
            .await
            .with_context(|| format!("the currency of {id} is not known, so it cannot be traded"));
        drop(place);
        listed.push(symbols::suggest(&id, known).await?);
    }
    let ids = listed;
    let one = Qty::new(DEFAULT_ORDER_QTY);
    let (mut spec, file) = resolve_strategy_source(strategy_spec, one)
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    if let Some(size) = size {
        spec = spec
            .with_size(size)
            .with_context(|| format!("cannot use `--size {size}`"))?;
    }
    screen::ensure_once(&spec, once)?;
    // What the basket of a screen bought and the list no longer has is followed until it is sold.
    let (listed, mut ids) = (ids.clone(), ids);
    let (mut leaving, mut held) = (Vec::new(), Vec::new());
    if spec.is_screen() {
        let account = paper::open_account(cfg)?;
        let days = run_days::dir_beside(&paper::db_path());
        let orders = account.open_orders()?;
        leaving = screen::left_the_list(account.ledger(), &orders, &days, spec.name.trim(), &ids);
        ids.extend(leaving.iter().cloned());
        held = screen::held(account.ledger(), &ids);
        // A share that waits for its order is needed like one that is held, as `skippable` in `run_once.rs` has it.
        for order in orders {
            if ids.contains(&order.instrument) && !held.contains(&order.instrument) {
                held.push(order.instrument);
            }
        }
    }
    let mut spec = spec
        .with_max_drawdown(cfg.max_drawdown_pct)
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?
        .with_symbols(&ids)
        .with_leaving(&leaving)
        .on_bars(frame.bar_size());
    spec.check_limits(&cfg.risk)
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    let about_coins = spec.warning_for_run();
    // Before the prices are loaded, which can take a while.
    if let Some(warning) = about_coins {
        eprintln!("warning: {warning}");
    }
    let mut bse_ids: Vec<String> = ids
        .iter()
        .filter(|id| stockwise_venues::symbols::is_bse_listing(id))
        .map(ToString::to_string)
        .collect();
    if !bse_ids.is_empty() {
        let more = match bse_ids.len() {
            0..=5 => String::new(),
            n => format!(" and {} more", n - 5),
        };
        bse_ids.truncate(5);
        eprintln!(
            "warning: BSE listing(s) {}{more}: verify group (T/XT/Z are delivery-only), price band (5%/10% circuits), and daily turnover",
            bse_ids.join(", ")
        );
    }
    let basket = spec.kind == StrategyKind::Rebalance;
    let picks = spec.max_positions.is_some();
    let looked_at = spec
        .reference_symbols()
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    looked_at
        .iter()
        .try_for_each(references::ensure_followable)?;
    looked_at
        .iter()
        .try_for_each(|id| history::ensure_frame(frame, id))?;
    let build = |spec: &stockwise_engine::TomlStrategySpec| {
        // The bars follow, those of the past included.
        let mut s = spec.clone().with_references(Vec::new());
        if s.has_earnings_guardrail() && s.earnings.is_none() {
            let (cal, warnings) = stockwise_engine::EarningsCalendar::load_default_checked();
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            s = s.with_earnings(std::sync::Arc::new(cal));
        }
        let built = s.build();
        built.with_context(|| format!("failed to load strategy `{strategy_spec}`"))
    };
    let knows_companies = !spec.figure_names()?.is_empty();
    let own = figures::Own::needed_by([&spec])?;
    figures::check(&spec, &ids, cfg.sec_contact.as_deref(), &own)?;
    // The figures follow too, once the prices are there.
    let mut strategy = build(&spec.clone().with_figures(Default::default()))?;
    for id in &ids {
        symbols::suggest(id, ensure_bookable(id, Side::Buy, one, &[])).await?;
    }
    let currencies: BTreeSet<_> = ids
        .iter()
        .filter_map(|id| id.quote_currency().ok())
        .collect();
    if basket && currencies.len() > 1 {
        bail_invalid!("all symbols of a basket must trade in the same currency");
    }
    if picks && currencies.len() > 1 {
        bail_invalid!(
            "with max_positions all symbols must trade in the same currency; start one `run` for each currency"
        );
    }
    let known_by = once::known_by(&spec, &listed);
    let run_days = run_days::dir_beside(&paper::db_path());
    let _shares = once::hold_shares(&run_days, strategy.name(), &ids, frame);
    let once::Claim::Days(days) = once::claim(once, strategy.name(), &ids, frame).await? else {
        eprintln!(
            "nothing to do: `run` is on for `{}` and decides itself, or another `run --once` is at work",
            strategy.name()
        );
        return Ok(());
    };
    let clock = WallClock::new();
    let started_ns = clock.now_ns();
    let (mut loaded_ns, mut decided, mut current) = (started_ns, BTreeMap::new(), false);
    let load = async || {
        let needed = |id: &InstrumentId| !spec.is_screen() || held.contains(id);
        load_bars(
            &*feed,
            (&ids, &needed),
            &looked_at,
            frame,
            &clock,
            true,
            &cfg.holidays,
        )
        .await
    };
    let (mut history, mut references) = if let Some(wait) = wait {
        once::patiently(&clock, wait, load).await?
    } else {
        load().await?
    };
    let mut unknown = BTreeSet::new();
    for id in &ids {
        let own = history.iter().filter(|bar| bar.instrument == *id).cloned();
        let own: Vec<Bar> = own.collect();
        match ensure_ready(frame, id, &own, spec.warmup_bars()) {
            // A screen has no answer for it, and chooses between the others.
            Err(why) if spec.is_screen() && !held.contains(id) => {
                eprintln!("note: {id} takes no part: {why:#}");
                unknown.insert(id.clone());
            }
            ready => ready?,
        }
    }
    ids.retain(|id| !unknown.contains(id));
    history.retain(|bar| !unknown.contains(&bar.instrument));
    if ids.is_empty() {
        bail!("no symbol of the list has enough prices");
    }
    if knows_companies {
        let vault = Vault::open(&paper::vault_dir())?;
        let edgar = figures::edgar(cfg.sec_contact.as_deref())?;
        let sources = figures::Sources {
            feed: &*feed,
            edgar: edgar.as_ref(),
            own: &own,
            cache: figures::cache(),
            now_ns: clock.now_ns(),
        };
        let bars: Vec<Vec<Bar>> = (ids.iter())
            .map(|id| {
                history
                    .iter()
                    .filter(|bar| bar.instrument == *id)
                    .cloned()
                    .collect()
            })
            .collect();
        let shares = ids
            .iter()
            .zip(&bars)
            .map(|(id, bars)| (id, &bars[..], &vault));
        let (known, about) = figures::load(spec, frame.base(), shares, &sources).await?;
        for warning in about.warnings() {
            eprintln!("note: {warning}");
        }
        if basket {
            let own = screen::held(paper::open_account(cfg)?.ledger(), &ids);
            let answers = about.ensure_answers(&own, ids.len());
            answers.context("start `run --once` again before the market opens")?;
        }
        spec = known;
        strategy = build(&spec)?;
    }
    for (id, bars) in &references {
        ensure_ready(frame, id, bars, spec.reference_warmup_bars())?;
    }
    let mut account = paper::open_account(cfg)?;
    match account::left_elsewhere(strategy.name()) {
        Ok(notes) => notes.iter().for_each(|note| eprintln!("note: {note}")),
        // It must not keep this account from trading.
        Err(why) => eprintln!("warning: another paper account cannot be read: {why:#}"),
    }
    for id in &ids {
        if let Some(why) = account.currency_conflict(id)? {
            bail_rejected!("{why}");
        }
    }
    let used: BTreeSet<_> = (ids.iter())
        .map(|id| id.infer_currency(cfg.currency))
        .collect();
    for currency in used {
        if let Some(note) = account.starting_cash_note(currency)? {
            eprintln!("note: {note}");
        }
    }
    let mut costs = ids.iter().map(|id| cfg.charges.for_instrument(id));
    if let Some(note) = costs.find_map(|c| c.assumption()) {
        eprintln!("note: for shares in London, {note}");
    }
    let mut csv_header = true;
    let mut show = |message: Report<'_>| match message {
        Report::Note(text) => eprintln!("{text}"),
        // Machine formats keep stdout to one record per execution event.
        Report::Decision(line) if format == OutputFormat::Human => println!("{line}"),
        Report::Decision(line) => eprintln!("{line}"),
        Report::Bar(..) | Report::Anew { .. } => {}
        Report::Execution(event) => {
            // The decision line already says what became of a new order.
            let said = match event {
                ExecutionEvent::Accepted { .. } => true,
                ExecutionEvent::Rejected { reason, .. } => reason == PAUSED,
                _ => false,
            };
            let shown = format != OutputFormat::Human || !said;
            if shown && paper::emit_execution_event(format, event, csv_header).is_ok() {
                csv_header = false;
            }
        }
    };
    let names = ids.iter().map(ToString::to_string).collect();
    let runs = stockwise_mcp::runs::dir_beside(&paper::db_path());
    let status = RunFile::start(&runs, strategy.name(), names, resolution);
    let status = status.inspect_err(|e| {
        eprintln!("warning: AI apps cannot see this run, its status file failed: {e}");
    });
    if let (Ok(status), Some(warning)) = (&status, about_coins) {
        status.warning(&format!("warning: {warning}"));
    }
    let mut kept = run_log::Settings::of(
        started_ns,
        strategy_spec,
        file,
        size,
        &spec,
        resolution,
        cfg.risk,
    )
    .paying(cfg.charges)
    .in_account(account.ledger());
    kept.once = once;
    let log = RunLog::start(&run_log::dir_beside(&paper::db_path()), kept);
    let log = log.inspect_err(|e| {
        eprintln!("warning: `compare` will not know this run, its file failed: {e}");
    });
    // One more after each split, and orders of the ones before can still wait.
    let own = RefCell::new(vec![order_prefix(started_ns)]);
    let mut report = |message: Report<'_>| {
        if let (Ok(log), Some(line)) = (&log, message.line()) {
            log.add(&line);
        }
        if let Ok(status) = &status {
            message.save(status, &own.borrow());
        }
        show(message);
    };
    let stop = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let mut stop = pin!(stop);
    loop {
        let start = days.as_ref().filter(|_| once);
        let start = start.map(|days| {
            let named = (strategy.name(), basket, known_by.clone());
            once::Once::begin(days, &ids, named, &account, &history, &mut decided)
        });
        let settings = Settings {
            once: start.transpose()?.map(|start| start.waiting(wait)),
            pauses: Pauses::beside(&paper::db_path()),
            best_days: BestDays::beside(&paper::db_path()),
            days: days.clone(),
            symbols: ids.clone(),
            frame,
            fallback: cfg.currency,
            charges: cfg.charges,
            live: LiveConfig {
                poll_interval: Duration::from_millis(cfg.refresh_ms.max(500)),
                ..LiveConfig::default()
            },
            started_ns,
            loaded_ns,
            decided,
            current,
            basket,
            picks,
            references,
            screen: spec.is_screen().then(|| {
                screen::Screened::new(&spec, list, &listed, &cfg.starting_cash, paper::vault_dir())
            }),
            propose_queue: propose
                .then(|| stockwise_engine::proposal_queue::path_beside(&paper::db_path())),
            starting_cash: cfg.starting_cash.clone(),
            holidays: cfg.holidays.clone(),
        };
        let ended = run(
            settings,
            super::risk::live(cfg, config),
            strategy,
            account,
            history,
            Arc::clone(&feed) as Arc<dyn MarketFeed>,
            &clock,
            &mut stop,
            &mut report,
        )
        .await?;
        let Ended::Split { decided: newest } = ended else {
            return Ok(());
        };
        // After a split every earlier price is another one, and so are the strategy's averages.
        (loaded_ns, decided, current) = (clock.now_ns(), newest, true);
        own.borrow_mut().push(order_prefix(loaded_ns));
        // `run --once` says itself whether it could go on.
        if let Some(log) = log.as_ref().ok().filter(|_| !once) {
            log.add(&Line::Anew { at_ns: loaded_ns });
        }
        let mut told = false;
        (history, references) = loop {
            let loading = async {
                let loaded = load_bars(
                    &*feed,
                    (&ids, &|_| true),
                    &looked_at,
                    frame,
                    &clock,
                    false,
                    &cfg.holidays,
                )
                .await?;
                at_current_prices(&*feed, loaded, frame, &clock, &cfg.holidays).await
            };
            let loaded = tokio::select! {
                () = &mut stop => return Ok(()),
                loaded = loading => loaded,
            };
            match loaded {
                Ok(loaded) => break loaded,
                Err(e) if wait.is_some_and(|w| clock.now_ns() - loaded_ns >= w.ns) => {
                    return Err(e.context("the prices after a split did not come in time"));
                }
                Err(e) if !std::mem::replace(&mut told, true) => report(Report::Note(format!(
                    "warning: the prices of the new shares are not there yet, so the strategy waits: {e:#}"
                ))),
                Err(_) => {}
            }
            tokio::select! {
                () = &mut stop => return Ok(()),
                () = tokio::time::sleep(RELOAD_PAUSE) => {}
            }
        };
        (strategy, account) = (build(&spec)?, paper::open_account(cfg)?);
    }
}

/// Refuse to start on fewer bars than the strategy needs, where the source has no more of that size.
fn ensure_ready(frame: TimeFrame, id: &InstrumentId, bars: &[Bar], warmup: usize) -> Result<()> {
    if let Err(why) = frame.check_ready(id, bars, warmup) {
        bail_invalid!("{why}");
    }
    Ok(())
}

/// Symbols that the rules look at, with their bars.
type References = Vec<(InstrumentId, Vec<Bar>)>;

/// Whether a symbol has to have prices, for [`load_bars`].
type Needed<'a> = &'a (dyn Fn(&InstrumentId) -> bool + Sync);

/// The finished bars of the symbols to trade, and of those the rules only look at. Only the `first` time
/// can a symbol be a wrong name, so only then are matches searched for it.
/// A symbol that is not `needed` is left out when it has no prices, with a note.
async fn load_bars(
    feed: &dyn MarketFeed,
    (ids, needed): (&[InstrumentId], Needed<'_>),
    looked_at: &[InstrumentId],
    frame: TimeFrame,
    clock: &dyn Clock,
    first: bool,
    holidays: &ExtraDays,
) -> Result<(Vec<Bar>, References)> {
    let vault = Vault::open(&paper::vault_dir())?;
    let mut loading = history::Loading::new("prices", ids.len() + looked_at.len());
    let mut load = async |id: &InstrumentId| -> Result<Vec<Bar>> {
        let place = loading.next(id);
        let (kind, start) = (frame.base(), frame.base_from(&vault, id, None, None)?);
        let mut loaded =
            history::load_saved(place, None, feed, &vault, id, kind, start, None, 0).await?;
        let known = loaded.known(Known {
            now: clock.now_ns(),
            ..Known::of(frame, None, None)
        });
        let bars = &mut loaded.bars;
        if let Some(bar) = drop_unsettled(bars, loaded.unofficial, clock.now_ns()) {
            eprintln!("note: {}", unofficial_text(&bar));
        }
        match frame.build_with(loaded.bars, known, holidays) {
            Ok(bars) => Ok(bars),
            Err(message) => bail_invalid!("{message}"),
        }
    };
    let explain = async |id: &InstrumentId, loaded: Result<Vec<Bar>>| match loaded {
        Err(err) if first => Err(symbols::explained(id, err).await),
        loaded => loaded,
    };
    let mut history = Vec::new();
    for id in ids {
        let bars = match load(id).await {
            Err(why) if !needed(id) => {
                eprintln!("note: {id} could not be loaded: {why:#}");
                continue;
            }
            loaded => explain(id, loaded).await?,
        };
        ensure_same_currency(id, &bars)?;
        history.extend(bars);
    }
    let mut references = Vec::new();
    for id in looked_at {
        let loaded = load(id)
            .await
            .with_context(|| format!("no prices for {id}, which the rules look at"));
        let bars = explain(id, loaded).await?;
        references.push((id.clone(), bars));
    }
    Ok((history, references))
}

/// The loaded bars at the prices the venue gives for them now. Without a connection the saved ones stand
/// in, and after a split those, or some among them, can be of old shares.
async fn at_current_prices(
    feed: &dyn MarketFeed,
    (history, references): (Vec<Bar>, References),
    frame: TimeFrame,
    clock: &dyn Clock,
    holidays: &ExtraDays,
) -> Result<(Vec<Bar>, References)> {
    let resolution = TimeFrame::from(frame.base()).name();
    let current = async |id: &InstrumentId, saved: Vec<Bar>| -> Result<Vec<Bar>> {
        let Some(from_ns) = saved.iter().map(|bar| bar.open_ts_ns).min() else {
            return Ok(saved);
        };
        let mut now = feed
            .fetch_history(id, resolution, from_ns, clock.now_ns())
            .await
            .with_context(|| format!("no prices for {id}"))?;
        if frame.is_built() {
            now.bars.extend(now.unofficial.take());
            let known = Known {
                now: clock.now_ns(),
                ..Known::of(frame, Some(from_ns), None)
            };
            now.bars = match frame.build_with(now.bars, known, holidays) {
                Ok(bars) => bars,
                Err(message) => bail_invalid!("{message}"),
            };
        } else {
            history::say_odd(id, &odd_changes(&saved, &now));
        }
        replace_bars(saved, now).with_context(|| format!("no prices for {id} yet"))
    };
    let mut by_symbol: BTreeMap<InstrumentId, Vec<Bar>> = BTreeMap::new();
    for bar in history {
        let bars = by_symbol.entry(bar.instrument.clone()).or_default();
        bars.push(bar);
    }
    let mut history = Vec::new();
    for (id, bars) in by_symbol {
        history.extend(current(&id, bars).await?);
    }
    let mut looked_at = Vec::new();
    for (id, bars) in references {
        let bars = current(&id, bars).await?;
        looked_at.push((id, bars));
    }
    Ok((history, looked_at))
}

/// The odd bars of `now` that change `saved`: a bar that goes, or that gets another range.
fn odd_changes(saved: &[Bar], now: &History) -> Vec<OddBar> {
    let prices = |bars: &[Bar], open_ts_ns: i64| {
        let bar = bars.iter().find(|b| b.open_ts_ns == open_ts_ns);
        bar.map(|b| (b.open, b.high, b.low, b.close))
    };
    let changes = |o: &&OddBar| {
        let before = prices(saved, o.open_ts_ns);
        before.is_some() && (o.left_out || before != prices(&now.bars, o.open_ts_ns))
    };
    now.odd.iter().filter(changes).copied().collect()
}

/// The bars of `saved` as they are in `now`, also a last day without an official close. One that is missing
/// there is left out: it can be of old shares. `None` when `now` has none of them.
fn replace_bars(saved: Vec<Bar>, now: History) -> Option<Vec<Bar>> {
    let now = now.bars.into_iter().chain(now.unofficial);
    let mut now: BTreeMap<i64, Bar> = now.map(|bar| (bar.open_ts_ns, bar)).collect();
    let bars = saved.iter().filter_map(|bar| now.remove(&bar.open_ts_ns));
    let bars: Vec<_> = bars.collect();
    (!bars.is_empty()).then_some(bars)
}

/// Refuse saved prices in another currency than the feed quotes `id` in now: the strategy would see a
/// jump that never was.
fn ensure_same_currency(id: &InstrumentId, bars: &[Bar]) -> Result<()> {
    let saved = bars.first().and_then(|b| b.instrument.unit());
    if let (Some(saved), Some(now)) = (saved, id.unit())
        && saved.currency() != now.currency()
    {
        bail_rejected!(
            "the saved prices of {id} are in {saved}, and the price feed now quotes it in {now}, so `run` cannot use them. If the change is right, `stockwise order currency {} {}` sets them aside",
            id.to_string().trim_start_matches("AUTO:"),
            now.code()
        );
    }
    Ok(())
}

/// Why the loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ended {
    Stopped,
    /// A share the strategy trades or looks at was split, so it has to start again on the new prices.
    Split {
        /// Open of the newest bar of each traded symbol that was decided on. Later ones still are to be.
        decided: BTreeMap<InstrumentId, i64>,
    },
}

/// How long after the open `run` asks for the dividends of the day. The price falls by them at the open, and the source can
/// name them a little later.
const DIVIDENDS_AFTER_OPEN_NS: [i64; 3] = [0, 15 * MINUTE_NS, HOUR_NS];

/// The pause after a source that did not answer about dividends.
const DIVIDENDS_RETRY_NS: i64 = 10 * MINUTE_NS;

/// The newest time up to `now_ns` from which on the source can name a dividend of `id` that it did not name before: some
/// times after the open, and the official close, when the losses of the day are looked at. An answer from before that
/// does not count for the day. Where the hours are not known, every four hours.
fn dividends_due_ns(id: &InstrumentId, now_ns: i64, holidays: &ExtraDays) -> i64 {
    let today = now_ns.div_euclid(DAY_NS);
    if hours::session_ns(id, today).is_none() {
        return now_ns.div_euclid(4 * HOUR_NS) * 4 * HOUR_NS;
    }
    let traded = |day: &i64| {
        let date = i32::try_from(*day)
            .ok()
            .and_then(NaiveDate::from_epoch_days);
        date.is_some_and(|date| is_trading_day(id, date, holidays))
    };
    // The day at the exchange can be the one before or after.
    let sessions = (today - 1..=today + 1).filter(traded);
    let sessions = sessions.filter_map(|day| hours::session_ns(id, day));
    let times = sessions.flat_map(|session| {
        let closed_ns = hours::close_final_ns(id, session.start, session.end);
        let opened = DIVIDENDS_AFTER_OPEN_NS.map(|after_ns| session.start + after_ns);
        opened.into_iter().chain([closed_ns])
    });
    times
        .filter(|at_ns| *at_ns <= now_ns)
        .max()
        .unwrap_or(i64::MIN)
}

/// Put before the ids of all orders of the run whose bars were loaded at `loaded_ns`.
fn order_prefix(loaded_ns: i64) -> String {
    format!("run-{loaded_ns}")
}

/// What the loop tells its user.
enum Report<'a> {
    Note(String),
    Decision(String),
    /// A bar the strategy saw, what it asked for, and whether it could still trade.
    Bar(&'a Bar, &'a [Signal], bool),
    Execution(&'a ExecutionEvent),
    /// `run --once` could not go on with its basket. The bars that ended after `at_ns` are its first ones.
    Anew {
        at_ns: i64,
    },
}

/// Bars that ran side by side, between whose shares the strategy still has to choose.
struct Choosing {
    /// The end of the first of them. A bar that opens later is of another time.
    first_end_ns: i64,
    seen: Vec<Decided>,
}

/// A bar that the strategy saw, what it asked for, and whether it could still trade.
struct Decided {
    bar: Bar,
    signals: Vec<Signal>,
    trade: bool,
}

/// Whether a `Rejected` event carries an informational approval-queue note instead of a refusal.
fn is_proposal_note(reason: &str) -> bool {
    reason.starts_with("staged for approval as ")
        || reason.starts_with("duplicate pending proposal ")
        || reason.starts_with("already approved as ")
}

impl Report<'_> {
    /// `own` has each [`order_prefix`] of this run. The paper account also reports manual orders and those
    /// of other runs, which are not this strategy's.
    fn save(&self, status: &RunFile, own: &[String]) {
        match self {
            Self::Note(text) if text.starts_with("warning:") => status.warning(text),
            Self::Note(_) | Self::Bar(..) | Self::Anew { .. } => {}
            Self::Decision(line) => status.decision(line),
            Self::Execution(event)
                if !own.iter().any(|own| {
                    let id = event.client_order_id().strip_prefix(own.as_str());
                    id.is_some_and(|id| id.starts_with('-'))
                }) => {}
            Self::Execution(event) => status.order(&match event {
                ExecutionEvent::Filled(f) => format!(
                    "{:?} {} {} filled at {}",
                    f.side, f.fill_qty, f.instrument, f.fill_price
                ),
                ExecutionEvent::Accepted { .. } => "an order waits for its price".into(),
                ExecutionEvent::Cancelled { .. } => "an order was cancelled".into(),
                ExecutionEvent::Rejected { reason, .. } => {
                    if is_proposal_note(reason) {
                        reason.clone()
                    } else {
                        format!("an order was refused: {reason}")
                    }
                }
            }),
        }
    }
}

struct Settings {
    symbols: Vec<InstrumentId>,
    /// The size of the bars that the strategy sees.
    frame: TimeFrame,
    fallback: Currency,
    /// Whose charges the orders pay.
    charges: PriceList,
    /// How quotes are fetched while a market is open.
    live: LiveConfig,
    /// Bars that ended before this only warm the strategy up.
    started_ns: i64,
    /// When the bars were loaded: earlier splits are in their prices.
    loaded_ns: i64,
    /// After a split, from [`Ended::Split`]: these bars warm the strategy up, and later ones do not.
    decided: BTreeMap<InstrumentId, i64>,
    /// The bars are at the prices the venue gives now. Otherwise saved ones can be among them.
    current: bool,
    /// The strategy holds a basket at target weights.
    basket: bool,
    /// The strategy chooses between the symbols that give a signal on the same bar, so it needs all of them.
    picks: bool,
    /// Symbols that the rules look at, with their bars so far. They are not traded.
    references: References,
    /// Where the days that were decided on are noted, for daily bars.
    days: Option<Arc<Days>>,
    /// Set for `run --once`.
    once: Option<once::Once>,
    /// The strategies that may not buy.
    pauses: Pauses,
    /// What each strategy had on its best day.
    best_days: BestDays,
    /// User-added holidays and special sessions from `stockwise.toml`.
    holidays: ExtraDays,
    /// Set for a basket with `screen = true`.
    screen: Option<screen::Screened>,
    /// When set (`--propose`), stage buy/sell decisions into this approval queue instead of
    /// submitting paper orders directly.
    propose_queue: Option<std::path::PathBuf>,
    /// Starting cash per currency, used read-only for staging views under `--propose`.
    starting_cash: StartingCash,
}

/// Regular trading hours of one instrument, taken from the session the venue names, else from its
/// latest daily bar, and carried over to other days in the exchange's own time.
#[derive(Debug, Clone, Copy)]
struct Session {
    tz: TzRule,
    /// Start of one session.
    open_ns: i64,
    len_ns: i64,
    weekends: bool,
}

impl Session {
    const ALWAYS: Self = Self {
        tz: TzRule::UTC,
        open_ns: 0,
        len_ns: DAY_NS,
        weekends: true,
    };

    fn from_daily(id: &InstrumentId, daily: &History) -> Option<Self> {
        let last = || daily.bars.last().map(|b| (b.open_ts_ns, b.close_ts_ns + 1));
        let (open_ns, end_ns) = daily.hours.or_else(last)?;
        Some(Self {
            tz: time_zone(id),
            open_ns,
            len_ns: end_ns - open_ns,
            weekends: false,
        })
    }

    /// The usual hours of `id`, when these are those of a special session with times of its own, such as
    /// Muhurat Trading. They hold on that day alone, and `on_day_for` knows them.
    fn usual(self, id: &InstrumentId, extra: &ExtraDays) -> Self {
        let special = session_window_ns(id, local_date(id, self.open_ns), extra).is_some();
        let Some(hours) = Hours::of(id).filter(|_| special) else {
            return self;
        };
        let day = self.local(self.open_ns).div_euclid(DAY_NS);
        // `Hours` has none on a weekend.
        let Some((open, end)) = (0..3).find_map(|back| hours.on_day(day - back)) else {
            return self;
        };
        Self {
            open_ns: open,
            len_ns: end - open,
            ..self
        }
    }

    fn local(&self, ts_ns: i64) -> i64 {
        let offset = self.tz.offset_at(DateTime::from_timestamp_nanos(ts_ns));
        ts_ns + i64::from(offset.local_minus_utc()) * SECOND_NS
    }

    fn regular_on_day(&self, date: NaiveDate, day: i64) -> (i64, i64) {
        let offset = i64::from(self.tz.offset_on_local_date(date).local_minus_utc()) * SECOND_NS;
        let open = day * DAY_NS + self.local(self.open_ns).rem_euclid(DAY_NS) - offset;
        (open, open + self.len_ns)
    }

    /// Start and end of the session on a local calendar day, accounting for built-in and user holidays
    /// and special weekend/holiday sessions. Crypto (`weekends`) is never affected by the list.
    fn on_day_for(
        &self,
        id: &InstrumentId,
        day: i64,
        extra: &ExtraDays,
        open_override: &BTreeSet<(InstrumentId, NaiveDate)>,
    ) -> Option<(i64, i64)> {
        let date = NaiveDate::from_epoch_days(i32::try_from(day).ok()?)?;
        if self.weekends || id.is_crypto_pair() {
            return Some(self.regular_on_day(date, day));
        }
        match day_status(id, date, extra) {
            DayStatus::SpecialSession { .. } => match session_window_ns(id, date, extra) {
                Some(window) => Some((window.start, window.end)),
                None => Some(self.regular_on_day(date, day)),
            },
            DayStatus::Holiday { .. } => open_override
                .contains(&(id.canonical(), date))
                .then(|| self.regular_on_day(date, day)),
            DayStatus::Weekend => None,
            DayStatus::Regular => Some(self.regular_on_day(date, day)),
        }
    }

    /// The session running at `ts_ns`, or the next one.
    fn next_for(
        &self,
        id: &InstrumentId,
        ts_ns: i64,
        extra: &ExtraDays,
        open_override: &BTreeSet<(InstrumentId, NaiveDate)>,
    ) -> Option<(i64, i64)> {
        let day = self.local(ts_ns).div_euclid(DAY_NS);
        (day - 1..day + 14)
            .filter_map(|d| self.on_day_for(id, d, extra, open_override))
            .find(|(_, end)| *end > ts_ns)
    }

    fn contains_for(
        &self,
        id: &InstrumentId,
        ts_ns: i64,
        extra: &ExtraDays,
        open_override: &BTreeSet<(InstrumentId, NaiveDate)>,
    ) -> bool {
        let day = self.local(ts_ns).div_euclid(DAY_NS);
        [day - 1, day]
            .into_iter()
            .filter_map(|d| self.on_day_for(id, d, extra, open_override))
            .any(|(open, end)| open <= ts_ns && ts_ns < end)
    }

    /// Start and end of the newest bar of `id` that should have finished by `now_ns`, for any size.
    /// Known holidays (including a Friday holiday for weekly bars) are skipped unless a price proved
    /// them open; unlisted holidays still behave as before.
    fn newest_for(
        &self,
        id: &InstrumentId,
        frame: TimeFrame,
        now_ns: i64,
        extra: &ExtraDays,
        open_override: &BTreeSet<(InstrumentId, NaiveDate)>,
    ) -> Option<(i64, i64)> {
        match frame {
            TimeFrame::M1 | TimeFrame::D1 => {
                self.newest_bar_for(id, frame.base(), now_ns, extra, open_override)
            }
            TimeFrame::W1 => {
                let today = self.local(now_ns).div_euclid(DAY_NS);
                (0..21)
                    .filter_map(|back| {
                        let day = today - back;
                        if week_start(id, day) != day {
                            return None;
                        }
                        let mut sessions = (day..day + 7)
                            .filter_map(|d| self.on_day_for(id, d, extra, open_override));
                        let first = sessions.next()?;
                        let last = sessions.next_back().unwrap_or(first);
                        Some((first.0, last.1))
                    })
                    .find(|(_, end)| *end <= now_ns)
            }
            // After an early close no bar begins any more, and the last one before it stays the newest. The same on
            // holidays. Ten days of the shortest bars have less than 800.
            _ => {
                let newest = frame.newest(id, now_ns);
                let mut bars =
                    std::iter::successors(newest, |(open, _)| frame.newest(id, *open)).take(800);
                bars.find(|(open, _)| self.contains_for(id, *open, extra, open_override))
            }
        }
    }

    /// From when on the closing price of a bar of `id` can be the official one. That of a week is the close of
    /// its last day. Bars shorter than a day leave the closing auction out, so nothing changes them later.
    fn final_ns(&self, id: &InstrumentId, frame: TimeFrame, (open_ns, end_ns): (i64, i64)) -> i64 {
        match frame {
            TimeFrame::D1 => hours::close_final_ns(id, open_ns, end_ns),
            TimeFrame::W1 => hours::close_final_ns(id, end_ns - self.len_ns, end_ns),
            _ => end_ns,
        }
    }

    /// Start and end of the newest saved bar that should have finished by `now_ns`.
    fn newest_bar_for(
        &self,
        id: &InstrumentId,
        kind: SegmentKind,
        now_ns: i64,
        extra: &ExtraDays,
        open_override: &BTreeSet<(InstrumentId, NaiveDate)>,
    ) -> Option<(i64, i64)> {
        let minute = now_ns.div_euclid(MINUTE_NS) * MINUTE_NS;
        if kind == SegmentKind::Bars1m
            && self.contains_for(id, minute - MINUTE_NS, extra, open_override)
        {
            return Some((minute - MINUTE_NS, minute));
        }
        let day = self.local(now_ns).div_euclid(DAY_NS);
        let (open, end) = (0..14)
            .filter_map(|back| self.on_day_for(id, day - back, extra, open_override))
            .find(|(_, end)| *end <= now_ns)?;
        if kind == SegmentKind::Bars1m {
            return Some((end - MINUTE_NS, end));
        }
        Some((open, end))
    }
}

/// What a strategy asked for on one bar, the answer when the order was sent, and why it was.
type Signal = (OrderIntent, Option<ExecutionEvent>, Option<Reason>);

/// The new order in `signal`, once it was sent.
fn asked((intent, answer, reason): &Signal) -> Option<Asked> {
    let OrderIntent::Submit {
        instrument, side, ..
    } = intent
    else {
        return None;
    };
    Some(Asked {
        id: answer.as_ref()?.client_order_id().to_string(),
        symbol: instrument.to_string(),
        side: *side,
        reason: reason.clone(),
    })
}

impl Report<'_> {
    /// What `compare` needs to know of it.
    fn line(&self) -> Option<Line> {
        Some(match self {
            Self::Note(_) | Self::Decision(_) => return None,
            Self::Anew { at_ns } => Line::Anew { at_ns: *at_ns },
            Self::Bar(bar, signals, traded) => Line::Bar(Seen {
                symbol: bar.instrument.to_string(),
                open_ns: bar.open_ts_ns,
                close_ns: bar.close_ts_ns,
                traded: *traded,
                orders: signals.iter().filter_map(asked).collect(),
            }),
            Self::Execution(event) => {
                let id = event.client_order_id();
                waiting::strategy_order_id(id)?;
                let id = id.to_string();
                match event {
                    ExecutionEvent::Accepted { .. } => return None,
                    ExecutionEvent::Filled(_) => Line::Filled { id },
                    ExecutionEvent::Cancelled { .. } => Line::Ended { id, reason: None },
                    ExecutionEvent::Rejected { reason, .. } => Line::Ended {
                        id,
                        reason: Some(reason.clone()),
                    },
                }
            }
        })
    }
}

/// The paper account as `run` uses it. Unlike [`stockwise_engine::PaperBroker`] it closes a holding
/// in the currency it is booked in, does not let a holding without a price block an exit, and
/// keeps the strategy's order ids apart from those of earlier runs.
struct RunBroker {
    paper: PaperBackplane,
    risk: LiveRisk,
    /// What the user has to know about the limits.
    risk_notes: Vec<String>,
    /// Waiting orders missed a price because the limits were not known.
    held: bool,
    /// What the user knows of prices in another unit than their share was booked in.
    changed: BTreeSet<String>,
    fallback: Currency,
    charges: PriceList,
    /// Put before each of the strategy's order ids.
    prefix: String,
    /// The name of the strategy, and where its pauses are.
    name: String,
    pauses: Pauses,
    /// Why the strategy may not buy, as last read, and its newest pause.
    paused: Option<String>,
    last_pause: Option<Pause>,
    /// The cancelled orders that it was told of.
    told_cancelled: BTreeSet<String>,
    /// Why it is not known how far the strategy is below its best day.
    unjudged: Option<String>,
    prices: BTreeMap<InstrumentId, Price>,
    /// Newest quote per instrument.
    quotes: BTreeMap<InstrumentId, Tick>,
    sessions: BTreeMap<InstrumentId, Session>,
    /// User-added holidays and special sessions from settings.
    holidays: ExtraDays,
    /// Listed holidays that had a regular price (a price always wins over the list).
    holiday_open: BTreeSet<(InstrumentId, NaiveDate)>,
    /// Executions that a quote caused. The strategy hears of them just before its next bar of that
    /// instrument, as in a backtest, so a trailing stop starts from the same price.
    untold: BTreeMap<InstrumentId, Vec<Untold>>,
    /// How many fills of each order, by its id in the account, the strategy has heard of.
    told_fills: BTreeMap<String, usize>,
    /// Maps stored account order ids to the strategy order ids generated during warm-up.
    replayed_ids: BTreeMap<String, String>,
    /// Instruments of the bars last given to [`Self::show_together`], until the strategy sees the
    /// first of them and hears of the fills of all.
    closed: Vec<InstrumentId>,
    /// Off while missed bars are caught up: they fill waiting orders but place none.
    trading: bool,
    /// Shares whose bar came too late to trade on, while the strategy chooses between several.
    late: BTreeSet<InstrumentId>,
    /// The bar being decided on is a whole session.
    after_session: bool,
    /// A time in the session that ended the newest bar of each instrument.
    opened: BTreeMap<InstrumentId, i64>,
    signals: Vec<Signal>,
    executions: Vec<ExecutionEvent>,
    basket: bool,
    /// What the finished bars say about the trading of each symbol, for the size of an order.
    sizes: BTreeMap<InstrumentId, OrderSize>,
    /// Which volume limits an order, as in a backtest on the same bars.
    limited_by: LimitedBy,
    /// Symbols whose orders are known to have no volume to judge them by.
    unsized_orders: BTreeSet<InstrumentId>,
    /// Shown to a basket while it may not trade: without money it decides nothing, so a rebalance
    /// stays due until its orders can be sent. The same while it is paused.
    no_money: PortfolioLedger,
    /// When set (`--propose`), stage orders in this approval queue instead of submitting them.
    propose_queue: Option<std::path::PathBuf>,
    /// Configured starting cash per currency for read-only staging views under `--propose`.
    staging_cash: StartingCash,
    /// The currencies of the symbols, each of which the strategy needs cash in to size an order.
    staging_currencies: BTreeSet<Currency>,
    /// The account with cash from `staging_cash` in the currencies it lacks, so that sizing under
    /// `--propose` never sees zero equity while `paper.db` stays untouched. Made anew by
    /// [`RunBroker::refresh_staging`] before the strategy looks at it.
    staging_ledger: Option<PortfolioLedger>,
    /// Clock reading captured just before strategy callbacks so staged proposals anchor expiry
    /// to wall time (or the deterministic test clock) instead of a stale bar close.
    staged_at_ns: Option<i64>,
    /// The order that waits for an approval because of the last intent, with the strategy's id if it is known.
    staged: Option<String>,
    /// The strategy went on from what an earlier start saved, so it knows the orders of that one by their ids.
    resumed: bool,
}

/// The id that the strategy gave, while it warmed up, to an order that an earlier start stored.
fn replayed<'a>(ids: &'a BTreeMap<String, String>, stored: &str) -> Option<&'a str> {
    let id = ids.get(stored).or_else(|| ids.get(first_attempt(stored)));
    id.map(String::as_str)
}

enum PlaceError {
    Rejected(anyhow::Error),
    Queue(EngineError),
}

impl From<anyhow::Error> for PlaceError {
    fn from(err: anyhow::Error) -> Self {
        Self::Rejected(err)
    }
}

impl From<EngineError> for PlaceError {
    fn from(err: EngineError) -> Self {
        Self::Rejected(err.into())
    }
}

/// The instrument of each waiting order.
fn ordered(paper: &PaperBackplane) -> Result<BTreeMap<String, InstrumentId>, EngineError> {
    let orders = paper.open_orders()?.into_iter();
    Ok(orders.map(|o| (o.client_order_id, o.instrument)).collect())
}

/// An execution the strategy has yet to hear of.
struct Untold {
    /// The id of the order in the account.
    stored_id: String,
    /// With the id that the strategy gave the order.
    event: ExecutionEvent,
}

impl Untold {
    fn new(event: &ExecutionEvent, own_id: &str) -> Self {
        Self {
            stored_id: event.client_order_id().to_string(),
            event: with_id(event, own_id),
        }
    }
}

fn with_id(event: &ExecutionEvent, id: &str) -> ExecutionEvent {
    let mut event = event.clone();
    match &mut event {
        ExecutionEvent::Filled(Fill {
            client_order_id, ..
        })
        | ExecutionEvent::Accepted {
            client_order_id, ..
        }
        | ExecutionEvent::Cancelled { client_order_id }
        | ExecutionEvent::Rejected {
            client_order_id, ..
        } => *client_order_id = id.to_string(),
    }
    event
}

fn renamed(intent: &OrderIntent, id: String) -> OrderIntent {
    let mut intent = intent.clone();
    match &mut intent {
        OrderIntent::Submit {
            client_order_id, ..
        }
        | OrderIntent::Cancel {
            client_order_id, ..
        }
        | OrderIntent::Amend {
            client_order_id, ..
        } => *client_order_id = id,
    }
    intent
}

impl RunBroker {
    fn new(
        paper: PaperBackplane,
        risk: LiveRisk,
        fallback: Currency,
        prefix: String,
        (name, pauses): (&str, Pauses),
        basket: bool,
    ) -> Self {
        Self {
            paper,
            risk,
            risk_notes: Vec::new(),
            held: false,
            changed: BTreeSet::new(),
            fallback,
            charges: PriceList::default(),
            prefix,
            name: name.trim().into(),
            pauses,
            paused: None,
            last_pause: None,
            told_cancelled: BTreeSet::new(),
            unjudged: None,
            prices: BTreeMap::new(),
            quotes: BTreeMap::new(),
            sessions: BTreeMap::new(),
            holidays: ExtraDays::default(),
            holiday_open: BTreeSet::new(),
            untold: BTreeMap::new(),
            told_fills: BTreeMap::new(),
            replayed_ids: BTreeMap::new(),
            closed: Vec::new(),
            trading: false,
            late: BTreeSet::new(),
            after_session: false,
            opened: BTreeMap::new(),
            signals: Vec::new(),
            executions: Vec::new(),
            basket,
            sizes: BTreeMap::new(),
            limited_by: LimitedBy::Day,
            unsized_orders: BTreeSet::new(),
            no_money: PortfolioLedger::default(),
            propose_queue: None,
            staging_cash: StartingCash::default(),
            staging_currencies: BTreeSet::new(),
            staging_ledger: None,
            staged_at_ns: None,
            staged: None,
            resumed: false,
        }
    }

    /// Note what happened, and keep the strategy's own part of it for the strategy. `about` has the
    /// instrument of each order.
    fn record(&mut self, about: &BTreeMap<String, InstrumentId>, events: Vec<ExecutionEvent>) {
        for event in events {
            if matches!(event, ExecutionEvent::Cancelled { .. }) {
                self.told_cancelled.insert(event.client_order_id().into());
            }
            if let Some(id) = replayed(&self.replayed_ids, event.client_order_id())
                .or_else(|| waiting::strategy_order_id(event.client_order_id()))
                && let Some(about) = about.get(event.client_order_id())
            {
                let untold = Untold::new(&event, id);
                self.untold.entry(about.clone()).or_default().push(untold);
            }
            self.executions.push(event);
        }
    }

    /// Whether a price of `instrument`, which it names, is in the unit the share is booked in. If not,
    /// the user is told once.
    fn check_currency(&mut self, instrument: &InstrumentId) -> Result<bool, EngineError> {
        let Some(why) = self.paper.currency_conflict(instrument)? else {
            return Ok(true);
        };
        if self.changed.insert(why.clone()) {
            self.risk_notes.push(format!("warning: {why}"));
        }
        Ok(false)
    }

    /// Take in the newest price of `instrument`. One in another unit than the share is booked in
    /// counts as none: it would value the whole account wrong.
    fn take_price(&mut self, instrument: InstrumentId, price: Price) -> Result<(), EngineError> {
        if self.check_currency(&instrument)? {
            set_price(&mut self.prices, instrument, price);
        } else {
            self.prices.remove(&instrument);
        }
        Ok(())
    }

    /// Read the limits again.
    fn read_limits(&mut self) {
        self.risk_notes.extend(self.risk.refresh());
    }

    /// Whether nobody knows if the strategy is paused. Purchases wait then, as while the limits are not known.
    fn pause_unknown(&self) -> bool {
        self.paused.as_deref().is_some_and(|why| why != PAUSED)
    }

    /// Read again whether the strategy is paused. While it is, its waiting purchases end. It hears of those that the
    /// command ended, also after a pause that is over already.
    fn read_pause(&mut self) -> Result<(), EngineError> {
        let (paused, last) = self.pauses.look(&self.name);
        let now = paused.or(self.unjudged.clone());
        if now != self.paused {
            self.risk_notes.push(match &now {
                Some(why) if why == PAUSED => format!(
                    "warning: `{}` is paused. {}. `stockwise resume` lets it go on",
                    self.name,
                    pause::meaning(self.basket)
                ),
                Some(why) => format!("warning: nothing is bought: {why}"),
                None => format!("note: `{}` can buy again", self.name),
            });
            self.paused = now;
        }
        if self.paused.as_deref() == Some(PAUSED) {
            self.end_purchases()?;
        }
        // The command saves the pause first, then ends the orders and notes them last.
        if last.is_some() && last != self.last_pause {
            self.hear_cancelled()?;
            self.last_pause = last;
        }
        Ok(())
    }

    /// Cancel the purchases that wait although the strategy is paused.
    fn end_purchases(&mut self) -> Result<(), EngineError> {
        let own = |id: &str| pause::is_purchase_of(&self.name, id);
        let open = self.paper.open_orders()?;
        if !open.iter().any(|order| own(&order.client_order_id)) {
            return Ok(());
        }
        let about = ordered(&self.paper)?;
        let ended = self.paper.cancel_opening_buys(own)?;
        if let Err(why) = self.pauses.note_ended(&self.name, &ended) {
            self.risk_notes.push(format!(
                "warning: `compare` will not know of the purchases that the pause ended: {why:#}"
            ));
        }
        for order in ended {
            let text = pause::order_text(&order);
            let client_order_id = order.client_order_id;
            self.record(&about, vec![ExecutionEvent::Cancelled { client_order_id }]);
            self.risk_notes
                .push(format!("note: {text} was cancelled, because {PAUSED}"));
        }
        Ok(())
    }

    /// Tell the strategy which of its orders of this start were cancelled by another program, each once.
    fn hear_cancelled(&mut self) -> Result<(), EngineError> {
        for (stored, instrument, _) in self.paper.orders_after(0)? {
            let own = stored.starts_with(&format!("{}-", self.prefix));
            let Some(id) = waiting::strategy_order_id(&stored).filter(|_| own) else {
                continue;
            };
            if self.told_cancelled.contains(&stored) {
                continue;
            }
            let outcome = self.paper.outcome(&stored)?;
            if let Some(ended @ ExecutionEvent::Cancelled { .. }) = outcome.last() {
                let told = Untold::new(ended, id);
                self.untold.entry(instrument).or_default().push(told);
                self.told_cancelled.insert(stored);
            }
        }
        Ok(())
    }

    /// The limits for waiting orders at their next price. `None` while the prices they missed have
    /// yet to be shown, which come before any newer one.
    fn waiting_limits(&mut self) -> Result<Option<ForWaiting>, EngineError> {
        self.read_pause()?;
        self.read_limits();
        let mut limits = self.risk.for_waiting();
        limits.exits_only |= self.pause_unknown();
        if self.held && !limits.exits_only {
            return Ok(None);
        }
        self.held |= limits.exits_only;
        Ok(Some(limits))
    }

    /// Show a price to the waiting orders.
    fn price(&mut self, event: &MarketEvent, now_ns: i64) -> Result<(), EngineError> {
        let price = match event {
            MarketEvent::Bar(bar) => NewPrice::whole(bar.clone(), self.limited_by),
            _ => event.clone().into(),
        };
        self.meet(vec![price], &self.prices.clone(), now_ns)?;
        let last = match event {
            MarketEvent::Bar(bar) => bar.close,
            MarketEvent::Tick(tick) => tick.last,
            MarketEvent::BookSnapshot(_) => return Ok(()),
        };
        self.paper
            .set_quote_time(event.instrument().clone(), event.ts_ns());
        self.take_price(event.instrument().clone(), last)
    }

    /// Show quotes of the same moment to the waiting orders, one of each instrument.
    fn quote(&mut self, ticks: &[Tick], frame: TimeFrame, now_ns: i64) -> Result<(), EngineError> {
        let price = |tick: &Tick| NewPrice {
            event: MarketEvent::Tick(tick.clone()),
            opened_ns: self.bar_open(&tick.instrument, frame, now_ns),
            whole: None,
        };
        let prices = ticks.iter().map(price).collect();
        self.meet(prices, &self.prices.clone(), now_ns)?;
        for tick in ticks {
            self.paper
                .set_quote_time(tick.instrument.clone(), tick.ts_ns);
            self.take_price(tick.instrument.clone(), tick.last)?;
        }
        Ok(())
    }

    /// When the bar that runs at `now_ns` opened. For a week it is the session: all orders of a week fill
    /// at its first open.
    fn bar_open(&self, instrument: &InstrumentId, frame: TimeFrame, now_ns: i64) -> Option<i64> {
        if frame.is_intraday() {
            let hours = Hours::of(instrument).filter(|_| frame.is_built());
            let part = hours.and_then(|hours| hours.part(now_ns, frame.span_ns()));
            let minute = now_ns.div_euclid(MINUTE_NS) * MINUTE_NS;
            return Some(part.map_or(minute, |(open, _)| open));
        }
        let (open_ns, _) = self.sessions.get(instrument)?.next_for(
            instrument,
            now_ns,
            &self.holidays,
            &self.holiday_open,
        )?;
        (open_ns <= now_ns).then_some(open_ns)
    }

    /// Show `prices` to the waiting orders. `marks` are the prices of the other holdings.
    fn meet(
        &mut self,
        prices: Vec<NewPrice>,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        let Some(limits) = self.waiting_limits()? else {
            return Ok(());
        };
        let about = ordered(&self.paper)?;
        let events = waiting::on_prices(&mut self.paper, prices, limits, marks, now_ns)?;
        self.record(&about, events);
        Ok(())
    }

    /// The instruments whose first quotes, among `arrived`, are not shown yet: their buys share the cash
    /// with one that still lacks a price, and which gets how much is decided by the order in which they
    /// were placed.
    fn held_up(
        &self,
        arrived: &BTreeMap<InstrumentId, Vec<Tick>>,
        unchecked: &BTreeSet<InstrumentId>,
        now_ns: i64,
    ) -> Result<BTreeSet<InstrumentId>, EngineError> {
        // Of each currency, the instruments with a price and whether another lacks one.
        let mut buys: BTreeMap<Currency, (BTreeSet<InstrumentId>, bool)> = BTreeMap::new();
        for order in self.paper.open_orders()? {
            let id = order.instrument;
            let one_shot = is_one_shot(order.order_type, order.tif);
            let priced = order.by_volume.is_some_and(|by| by.priced.is_some());
            if order.side != Side::Buy || !one_shot || priced || order.placed_ns > now_ns {
                continue;
            }
            let (priced, lacking) = buys.entry(id.infer_currency(self.fallback)).or_default();
            let ticks = arrived.get(&id).filter(|_| !unchecked.contains(&id));
            let mut ticks = ticks.into_iter().flatten();
            if ticks.any(|t| t.ts_ns >= order.placed_ns && in_session(t)) {
                priced.insert(id);
            } else {
                let session = self.sessions.get(&id).unwrap_or(&Session::ALWAYS);
                *lacking |= session.contains_for(&id, now_ns, &self.holidays, &self.holiday_open);
            }
        }
        let held = buys.into_values().filter(|(_, lacking)| *lacking);
        Ok(held.flat_map(|(priced, _)| priced).collect())
    }

    /// Fill waiting orders from bars that run side by side, before the close of any counts.
    fn show_opens(&mut self, bars: &[&Bar]) -> Result<(), EngineError> {
        let mut sorted = bars.to_vec();
        sorted.sort_by_key(|bar| bar.open_ts_ns);
        let mut marks = self.prices.clone();
        for together in sorted.chunk_by(|a, b| a.open_ts_ns == b.open_ts_ns) {
            for bar in together {
                set_price(&mut marks, bar.instrument.clone(), bar.open);
            }
            let whole = |bar: &&Bar| NewPrice::whole((*bar).clone(), self.limited_by);
            let prices = together.iter().map(whole).collect();
            let ended_ns = together.iter().map(|b| b.close_ts_ns).max().unwrap_or(0);
            self.meet(prices, &marks, ended_ns)?;
        }
        // Until it ends, a bar counts at its open, or at a newer quote.
        for bar in bars {
            let quoted = self.quotes.get(&bar.instrument);
            let newer = quoted.filter(|q| q.ts_ns >= bar.open_ts_ns);
            let (id, price) =
                newer.map_or((&bar.instrument, bar.open), |q| (&q.instrument, q.last));
            let id = id.clone();
            self.take_price(id, price)?;
        }
        Ok(())
    }

    /// Take in the closes of bars that end together, so that what the strategy sees does not depend
    /// on their order.
    fn show_closes(&mut self, bars: &[&Bar]) -> Result<(), EngineError> {
        for bar in bars {
            self.take_price(bar.instrument.clone(), bar.close)?;
        }
        self.closed = bars.iter().map(|b| b.instrument.clone()).collect();
        Ok(())
    }

    /// Take in a finished bar for the size of later orders.
    fn learn_size(&mut self, bar: &Bar) {
        let size = self.sizes.entry(bar.instrument.clone()).or_default();
        size.learn(bar);
    }

    /// The charges of the next order in `instrument`, with the same rules for its size as a backtest has.
    fn costs(&mut self, instrument: &InstrumentId) -> CostModel {
        let size = self.sizes.get(instrument).filter(|size| size.is_known());
        if size.is_none() && self.unsized_orders.insert(instrument.clone()) {
            self.risk_notes.push(format!(
                "note: it is not known how much of {instrument} is traded, so the size of its orders is not checked: \
                 they fill whole, at the fixed slippage"
            ));
        }
        CostModel {
            size: size.map(|size| size.clone().limited(self.limited_by)),
            ..self.charges.for_instrument(instrument)
        }
    }

    /// Count finished minutes for the orders that have their price and wait for the volume.
    fn count_volume(&mut self, minutes: Vec<Bar>, now_ns: i64) -> Result<(), EngineError> {
        let Some(limits) = self.waiting_limits()? else {
            return Ok(());
        };
        let about = ordered(&self.paper)?;
        let events = {
            let minutes = minutes.into_iter().map(NewPrice::from).collect();
            waiting::on_volume(&mut self.paper, minutes, limits, &self.prices, now_ns)?
        };
        self.record(&about, events);
        Ok(())
    }

    /// The stored id of the strategy's order `id`, which an earlier run may have placed.
    fn stored_id(&self, id: &str) -> Result<String, EngineError> {
        let own = format!("{}-{id}", self.prefix);
        let open = self.paper.open_orders()?;
        if open.iter().any(|o| o.client_order_id == own) {
            return Ok(own);
        }
        let earlier = open
            .into_iter()
            .rfind(|o| waiting::strategy_order_id(&o.client_order_id) == Some(id));
        Ok(earlier.map_or(own, |o| o.client_order_id))
    }

    /// Earliest price that may fill an order decided on the bar that closed at `decided_ns`.
    fn tradable_from(&self, instrument: &InstrumentId, decided_ns: i64) -> i64 {
        let session = self.sessions.get(instrument).unwrap_or(&Session::ALWAYS);
        let next = if instrument.is_crypto_pair() {
            decided_ns
        } else if let Some(open_ns) = self.opened.get(instrument).filter(|_| self.after_session) {
            // Not by the bar's length: before a half day Yahoo gives a full one the short length too,
            // and then the closing quote would look like a price from after the decision.
            next_local_day(instrument, *open_ns).max(decided_ns)
        } else if !session.contains_for(
            instrument,
            decided_ns + 1,
            &self.holidays,
            &self.holiday_open,
        ) {
            decided_ns + AFTER_CLOSE_NS
        } else {
            decided_ns
        };
        // When the bar came late, the prices before the current quote are gone.
        self.quotes
            .get(instrument)
            .map_or(next, |quote| next.max(quote.ts_ns))
    }

    #[cfg(test)]
    fn place(&mut self, intent: &OrderIntent, decided_ns: i64) -> Result<ExecutionEvent> {
        match self.place_inner(intent, decided_ns) {
            Ok(event) => Ok(event),
            Err(PlaceError::Queue(e)) => Err(e.into()),
            Err(PlaceError::Rejected(e)) => Err(e),
        }
    }

    fn place_inner(
        &mut self,
        intent: &OrderIntent,
        decided_ns: i64,
    ) -> std::result::Result<ExecutionEvent, PlaceError> {
        // A strategy may name a share as its file does. The name of its price says what it is quoted in.
        let priced = self.prices.get_key_value(intent.instrument());
        let instrument = &priced.map_or_else(|| intent.instrument().clone(), |(id, _)| id.clone());
        self.read_pause()?;
        self.read_limits();
        let unknown = self.risk.unknown();
        let positions = self.paper.positions()?;
        let mut marks = self.prices.clone();
        let mut currency = instrument.infer_currency(self.fallback);
        let intent = match intent {
            OrderIntent::Submit {
                client_order_id,
                side,
                qty,
                ..
            } => {
                if let Some(why) = self.paused.as_ref().filter(|_| self.basket) {
                    return Err(PlaceError::Rejected(anyhow::anyhow!("{why}")));
                }
                // Before anything is saved for the order, such as cash in the new currency.
                if let Some(why) = self.paper.currency_conflict(instrument)? {
                    return Err(PlaceError::Rejected(anyhow::anyhow!(why)));
                }
                ensure_bookable(instrument, *side, *qty, &positions)
                    .map_err(|e| PlaceError::Rejected(e.into()))?;
                currency = instrument.booking_currency(*side, *qty, &positions, self.fallback);
                if paper::only_reduces(&self.paper, instrument, *side, *qty)? {
                    paper::mark_at_cost(&positions, currency, &mut marks);
                } else if let Some(why) = self.paused.as_ref().filter(|_| *side == Side::Buy) {
                    return Err(PlaceError::Rejected(anyhow::anyhow!("{why}")));
                } else if let Some(why) = unknown {
                    return Err(PlaceError::Rejected(anyhow::anyhow!(why)));
                } else if self.propose_queue.is_none() {
                    self.paper.begin_currency(currency)?;
                }
                let mut intent = renamed(intent, format!("{}-{client_order_id}", self.prefix));
                if let OrderIntent::Submit { instrument: id, .. } = &mut intent {
                    *id = instrument.clone();
                }
                intent
            }
            OrderIntent::Cancel {
                client_order_id, ..
            } => return Ok(self.paper.cancel_order(&self.stored_id(client_order_id)?)?),
            OrderIntent::Amend {
                client_order_id, ..
            } => {
                if let Some(why) = unknown {
                    return Err(PlaceError::Rejected(anyhow::anyhow!(why)));
                }
                renamed(intent, self.stored_id(client_order_id)?)
            }
        };
        let reference = *self
            .prices
            .get(instrument)
            .ok_or_else(|| EngineError::MissingReferencePrice(instrument.clone()))?;
        // By the day of the decision, as in a backtest. The order may count from the next day on.
        let costs = self.costs(instrument).at(decided_ns);
        if let Some(queue_path) = &self.propose_queue {
            let (answer, waiting) = self
                .stage_proposal(
                    queue_path, &intent, instrument, reference, currency, &costs, &marks,
                    decided_ns,
                )
                .map_err(PlaceError::Queue)?;
            self.staged = Some(self.known_id(&waiting).to_string());
            return Ok(answer);
        }
        self.paper.set_allow_short(false);
        let answer = self.paper.submit_for_next_price(
            &intent,
            reference,
            currency,
            &costs,
            &self.risk.gate(),
            &marks,
            self.tradable_from(instrument, decided_ns),
        );
        self.paper.set_allow_short(true);
        Ok(answer?)
    }

    /// The strategy's id of the order `stored`. One of an earlier start that it does not know keeps its own, because
    /// the strategy counts its orders anew and would take it for another one.
    fn known_id<'a>(&'a self, stored: &'a str) -> &'a str {
        let own = stored
            .strip_prefix(self.prefix.as_str())
            .is_some_and(|rest| rest.starts_with('-'));
        let counted = || waiting::strategy_order_id(stored).filter(|_| own || self.resumed);
        replayed(&self.replayed_ids, stored)
            .or_else(counted)
            .unwrap_or(stored)
    }

    /// Take the account as it is now into the strategy's view of it. An approved order fills while
    /// `run` goes on.
    fn refresh_staging(&mut self) {
        let account = self.paper.ledger();
        let mut missing = self.staging_currencies.iter();
        let lacks = missing.any(|code| !account.cash.contains_key(code));
        self.staging_ledger = (self.propose_queue.is_some() && lacks).then(|| {
            let mut view = account.clone();
            for currency in &self.staging_currencies {
                if !view.cash.contains_key(currency) {
                    view.set_cash(self.staging_cash.of(*currency));
                }
            }
            view
        });
    }

    fn staging_ledger_for(&self, currency: Currency) -> PortfolioLedger {
        let mut ledger = self.paper.ledger().clone();
        if !ledger.cash.contains_key(&currency) {
            ledger.set_cash(self.staging_cash.of(currency));
        }
        ledger
    }

    /// The answer, and the id in the account of the order that waits now: this one, or an earlier one.
    #[allow(clippy::too_many_arguments)]
    fn stage_proposal(
        &self,
        queue_path: &std::path::Path,
        intent: &OrderIntent,
        instrument: &InstrumentId,
        reference: Price,
        currency: Currency,
        costs: &CostModel,
        marks: &BTreeMap<InstrumentId, Price>,
        decided_ns: i64,
    ) -> std::result::Result<(ExecutionEvent, String), EngineError> {
        let OrderIntent::Submit {
            client_order_id,
            side,
            qty,
            order_type,
            ..
        } = intent
        else {
            return Err(EngineError::InvalidParameter {
                name: "intent",
                detail: "only submit intents can be staged in the approval queue".into(),
            });
        };
        let is_market = matches!(order_type, stockwise_types::OrderType::Market);
        let estimate = costs
            .estimate_order(*side, reference, *qty, currency, is_market)
            .ok_or_else(|| EngineError::MissingReferencePrice(instrument.clone()))?;
        let open_orders = self.paper.open_orders()?;
        let mut working_signed_qty = Decimal::ZERO;
        let mut same_side_signed_qty = Decimal::ZERO;
        for order in open_orders.iter().filter(|o| o.instrument == *instrument) {
            let signed = order
                .side
                .sign()
                .checked_mul(order.qty.as_decimal())
                .ok_or(EngineError::Overflow("working signed exposure"))?;
            working_signed_qty = working_signed_qty
                .checked_add(signed)
                .ok_or(EngineError::Overflow("working signed exposure"))?;
            if order.side == *side {
                same_side_signed_qty = same_side_signed_qty
                    .checked_add(signed)
                    .ok_or(EngineError::Overflow("working signed exposure"))?;
            }
        }
        let known = BTreeSet::from([self.name.clone()]);
        let approved = open_orders.iter().find(|order| {
            order.instrument == *instrument
                && order.side == *side
                && std::mem::discriminant(&order.order_type) == std::mem::discriminant(order_type)
                && waiting::strategy_of(&order.client_order_id, &known) == Some(self.name.as_str())
        });
        if let Some(order) = approved {
            let answer = ExecutionEvent::Rejected {
                client_order_id: client_order_id.clone(),
                reason: format!(
                    "already approved as {}, which waits for its price",
                    order.client_order_id
                ),
            };
            return Ok((answer, order.client_order_id.clone()));
        }
        let ledger_view = self.staging_ledger_for(currency);
        let mut gate = stockwise_engine::RiskGate::new(self.risk.gate());
        let risk_verdict = match gate.check_order_with_working(
            intent,
            Some(reference),
            Decimal::ONE,
            currency,
            &ledger_view,
            marks,
            working_signed_qty,
            same_side_signed_qty,
            decided_ns,
        ) {
            Ok(()) => stockwise_engine::RiskVerdict::Allowed,
            Err(reason) => stockwise_engine::RiskVerdict::Rejected {
                reason: reason.to_string(),
            },
        };
        let mut queue = stockwise_engine::ProposalQueue::open(queue_path)?;
        let rationale = format!("{} signal on finished bar", self.name);
        let anchor_ns = decided_ns.max(self.staged_at_ns.unwrap_or(decided_ns));
        let proposal = stockwise_engine::NewProposal {
            strategy: self.name.clone(),
            instrument: instrument.clone(),
            side: *side,
            qty: qty.as_decimal(),
            reference_price: reference.as_decimal(),
            currency,
            order_type: *order_type,
            cost_model: estimate.model,
            charges: estimate.charges,
            fees: estimate.fees,
            exit_fees: estimate.exit_fees,
            breakeven_price: estimate.breakeven_price,
            risk_verdict,
            rationale,
            created_ns: anchor_ns,
            expires_ns: anchor_ns.saturating_add(stockwise_engine::DEFAULT_TTL_NS),
        };
        let outcome = queue.stage_as(proposal, Some(client_order_id.clone()))?;
        let (proposal, duplicate) = match outcome {
            stockwise_engine::StageOutcome::Staged(p) => (p, false),
            stockwise_engine::StageOutcome::Duplicate(p) => (p, true),
        };
        let status_note = if duplicate {
            format!(
                "duplicate pending proposal {} ({} {} {} @ {} {}, risk: {})",
                proposal.id,
                proposal.side_str(),
                proposal.qty,
                proposal.instrument,
                proposal.reference_price,
                proposal.currency.code(),
                proposal.risk_verdict.summary(),
            )
        } else {
            format!(
                "staged for approval as {} ({} {} {} @ {} {}, est. fees {} {}, risk: {})",
                proposal.id,
                proposal.side_str(),
                proposal.qty,
                proposal.instrument,
                proposal.reference_price,
                proposal.currency.code(),
                proposal.fees,
                proposal.currency.code(),
                proposal.risk_verdict.summary(),
            )
        };
        let answer = ExecutionEvent::Rejected {
            client_order_id: client_order_id.clone(),
            reason: status_note,
        };
        Ok((answer, proposal.client_order_id()))
    }
}

impl Broker for RunBroker {
    fn on_market(
        &mut self,
        event: &MarketEvent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.price(event, now_ns)?;
        self.refresh_staging();
        if let MarketEvent::Bar(bar) = event {
            // The day whose close was decided on: the last one of a week.
            let day_ns = if is_long(bar) {
                bar.close_ts_ns
            } else {
                bar.open_ts_ns
            };
            self.opened.insert(bar.instrument.clone(), day_ns);
            self.learn_size(bar);
        }
        let mut about = std::mem::take(&mut self.closed);
        about.push(event.instrument().clone());
        let mut told = Vec::new();
        for id in &about {
            for untold in self.untold.remove(id).into_iter().flatten() {
                if matches!(untold.event, ExecutionEvent::Filled(_)) {
                    *self.told_fills.entry(untold.stored_id).or_default() += 1;
                }
                told.push(untold.event);
            }
        }
        Ok(told)
    }

    /// A failure is reported as a refusal, because nothing was stored: the run goes on.
    fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.staged = None;
        let id = intent.client_order_id();
        if !self.trading || self.late.contains(intent.instrument()) {
            self.signals.push((intent.clone(), None, None));
            return Ok(not_placed(intent));
        }
        let answer = match self.place_inner(intent, now_ns) {
            Ok(event) => event,
            Err(PlaceError::Queue(e)) => return Err(e),
            Err(PlaceError::Rejected(e)) => ExecutionEvent::Rejected {
                client_order_id: format!("{}-{id}", self.prefix),
                reason: format!("{e:#}"),
            },
        };
        if matches!(intent, OrderIntent::Submit { .. })
            && matches!(
                answer,
                ExecutionEvent::Accepted { .. } | ExecutionEvent::Filled(_)
            )
            && let Err(e) = self
                .paper
                .record_order_signal(answer.client_order_id(), now_ns)
        {
            // The order is already committed; failing here would make the runner retry the bar
            // and risk submitting a duplicate order. On restart warm-up falls back to next-bar
            // matching when no signal timestamp is recorded.
            self.risk_notes.push(format!(
                "warning: could not record the signal time for {}: {e}",
                answer.client_order_id()
            ));
        }
        let told = with_id(&answer, id);
        self.signals
            .push((intent.clone(), Some(answer.clone()), None));
        self.executions.push(answer);
        Ok(vec![told])
    }

    fn staged(&self) -> Option<&str> {
        self.staged.as_deref()
    }

    fn ledger(&self) -> &PortfolioLedger {
        if self.basket && (!self.trading || self.paused.is_some()) {
            return &self.no_money;
        }
        self.staging_ledger
            .as_ref()
            .unwrap_or_else(|| self.paper.ledger())
    }

    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price> {
        &self.prices
    }

    fn waiting_orders(&self) -> Result<Vec<OpenOrder>, EngineError> {
        self.paper.open_orders()
    }
}

/// Set a price under the name it came with, which says what the feed quotes the share in now.
fn set_price(prices: &mut BTreeMap<InstrumentId, Price>, id: InstrumentId, price: Price) {
    prices.remove(&id);
    prices.insert(id, price);
}

/// Answer to an order that is not sent, so the strategy does not wait for it.
fn not_placed(intent: &OrderIntent) -> Vec<ExecutionEvent> {
    match intent {
        OrderIntent::Submit {
            client_order_id, ..
        } => vec![ExecutionEvent::Cancelled {
            client_order_id: client_order_id.clone(),
        }],
        _ => Vec::new(),
    }
}

/// Broker for the bars before the start. It places nothing. The account's real fills are booked on
/// the bars they fell in, so after a restart a trailing stop knows its high since the entry.
#[derive(Default)]
struct WarmUp {
    ledger: PortfolioLedger,
    prices: BTreeMap<InstrumentId, Price>,
    fills: BTreeMap<InstrumentId, VecDeque<Fill>>,
    /// Close timestamps remaining in warm-up history per instrument.
    bar_closes: BTreeMap<InstrumentId, VecDeque<i64>>,
    /// Resting orders from the account when warming up a continuous `run`.
    open_orders: Vec<OpenOrder>,
    /// Persisted mapping from stored account order id to its originating signal-bar close time.
    order_signals: BTreeMap<String, i64>,
    /// The orders of the approval queue, those that wait for an approval and those that were approved, by their id
    /// in the account. Each was proposed between the close of its signal bar and the next one.
    proposed_ns: BTreeMap<String, i64>,
    /// Those that wait for one, which a continuous `run` can still see approved.
    proposals: Vec<Proposal>,
    /// The strategy's id of the last order, when such a proposal is its own.
    staged: Option<String>,
    /// Name of the strategy being warmed up, used to recognize its own historical fills.
    strategy_name: String,
    known_strategies: BTreeSet<String>,
    /// True for continuous `run` (no `restore()` follows warm-up).
    remap_pending: bool,
    /// Maps stored account order ids to the strategy order ids generated during warm-up.
    replayed_ids: BTreeMap<String, String>,
    /// Bar time of the last exit the strategy asked for and did not get, until the next fill.
    exits: BTreeMap<InstrumentId, i64>,
}

impl WarmUp {
    fn told_fill(&self, fill: &Fill) -> Option<ExecutionEvent> {
        let id = replayed(&self.replayed_ids, &fill.client_order_id)
            .or_else(|| waiting::strategy_order_id(&fill.client_order_id))?;
        Some(with_id(&ExecutionEvent::Filled(fill.clone()), id))
    }

    /// Read from the approval queue when the strategy's orders were proposed, and which of them still wait.
    fn know_proposals(
        &mut self,
        queue: Option<&std::path::Path>,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        let Some(path) = queue else { return Ok(()) };
        let Some(queue) = ProposalQueue::open_read_only(path)? else {
            return Ok(());
        };
        for proposal in queue.list_read_only(None, now_ns)? {
            if proposal.strategy != self.strategy_name.trim() {
                continue;
            }
            let waits = match proposal.status {
                ProposalStatus::Pending | ProposalStatus::Approving => true,
                ProposalStatus::Approved => false,
                _ => continue,
            };
            let sent = proposal.execution_order_id.clone();
            let id = sent.unwrap_or_else(|| proposal.client_order_id());
            self.proposed_ns.insert(id, proposal.created_ns);
            if waits {
                self.proposals.push(proposal);
            }
        }
        Ok(())
    }

    fn is_own_order(&self, stored_id: &str) -> bool {
        !self.strategy_name.is_empty()
            && waiting::strategy_of(stored_id, &self.known_strategies)
                == Some(self.strategy_name.as_str())
    }
}

impl Broker for WarmUp {
    fn on_market(
        &mut self,
        event: &MarketEvent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let id = event.instrument();
        if let Some(closes) = self.bar_closes.get_mut(id) {
            closes.pop_front();
        }
        let mut ready = Vec::new();
        if let Some(fills) = self.fills.get_mut(id) {
            while fills.front().is_some_and(|f| f.ts_ns <= now_ns)
                && let Some(fill) = fills.pop_front()
            {
                self.ledger
                    .apply_fill(&fill, fill.fee.currency, Decimal::ONE)?;
                self.exits.remove(id);
                ready.push(fill);
            }
        }
        let told: Vec<_> = ready
            .iter()
            .filter_map(|fill| self.told_fill(fill))
            .collect();
        if let MarketEvent::Bar(bar) = event {
            self.prices.insert(id.clone(), bar.close);
        }
        Ok(told)
    }

    fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.staged = None;
        if let OrderIntent::Submit {
            client_order_id,
            instrument,
            side,
            ..
        } = intent
        {
            let closes = self
                .ledger
                .position(instrument)
                .is_some_and(|p| p.closable_qty(*side) > Decimal::ZERO);
            if closes {
                self.exits.insert(instrument.clone(), now_ns);
            } else {
                let next_close = self
                    .bar_closes
                    .get(instrument)
                    .and_then(VecDeque::front)
                    .copied();
                let proposed_on_this_bar = |created_ns: i64| {
                    created_ns >= now_ns && next_close.is_none_or(|next_ns| created_ns < next_ns)
                };
                let matches_recorded_signal = |stored_id: &str| {
                    let signal = self.order_signals.get(stored_id);
                    let proposed = self.proposed_ns.get(stored_id);
                    signal
                        .map(|&signal_ns| signal_ns == now_ns)
                        .or_else(|| proposed.map(|&ns| proposed_on_this_bar(ns)))
                };
                let matched_fill = self.fills.get(instrument).and_then(|fills| {
                    fills.iter().find(|f| {
                        f.side == *side
                            && f.ts_ns > now_ns
                            && self.is_own_order(&f.client_order_id)
                            && !self.replayed_ids.contains_key(&f.client_order_id)
                            && matches_recorded_signal(&f.client_order_id).unwrap_or_else(|| {
                                next_close.map_or(self.remap_pending, |next_ns| f.ts_ns <= next_ns)
                            })
                    })
                });
                if let Some(fill) = matched_fill {
                    self.replayed_ids
                        .insert(fill.client_order_id.clone(), client_order_id.clone());
                    return Ok(vec![ExecutionEvent::Accepted {
                        client_order_id: client_order_id.clone(),
                        venue_order_id: fill.venue_order_id.clone(),
                    }]);
                }
                if self.remap_pending
                    && let Some(order) = self.open_orders.iter().find(|o| {
                        o.instrument == *instrument
                            && o.side == *side
                            && self.is_own_order(&o.client_order_id)
                            && !self.replayed_ids.contains_key(&o.client_order_id)
                            && matches_recorded_signal(&o.client_order_id)
                                .unwrap_or_else(|| next_close.is_none() && o.placed_ns >= now_ns)
                    })
                {
                    self.replayed_ids
                        .insert(order.client_order_id.clone(), client_order_id.clone());
                    return Ok(vec![ExecutionEvent::Accepted {
                        client_order_id: client_order_id.clone(),
                        venue_order_id: order.client_order_id.clone(),
                    }]);
                }
                let waiting = self.proposals.iter().find(|p| {
                    p.instrument == *instrument
                        && p.side == *side
                        && self.is_own_order(&p.client_order_id())
                        && proposed_on_this_bar(p.created_ns)
                });
                if let Some(proposal) = waiting {
                    // Another try to approve it changes the id.
                    let stored = first_attempt(&proposal.client_order_id()).to_string();
                    self.replayed_ids.insert(stored, client_order_id.clone());
                    self.staged = Some(client_order_id.clone());
                    return Ok(vec![ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: format!("{} waits for an approval", proposal.id),
                    }]);
                }
            }
        }
        Ok(not_placed(intent))
    }

    fn staged(&self) -> Option<&str> {
        self.staged.as_deref()
    }

    fn ledger(&self) -> &PortfolioLedger {
        &self.ledger
    }

    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price> {
        &self.prices
    }
}

/// One symbol the strategy runs on.
struct Track {
    id: InstrumentId,
    /// The rules only look at it.
    reference: bool,
    /// Open time of the newest bar the strategy has seen.
    last_open_ns: i64,
    /// End of the bar being asked for, and how often it was not there yet.
    wanted_ns: i64,
    misses: u32,
    /// Not asked for before: until then its close can still change.
    first_try_ns: i64,
    next_try_ns: i64,
    failing: bool,
    /// The user knows that this bar is late.
    told_late: bool,
}

/// Number of a track, when its bars were asked for, and the answer.
type Fetched = (usize, i64, Result<Vec<Bar>, VenueError>);

/// Quotes of the markets that are open.
struct Quotes {
    ids: BTreeSet<InstrumentId>,
    feed: LiveFeed,
    events: Receiver<MarketEvent>,
}

struct Runner<'a> {
    settings: Settings,
    strategy: Box<dyn Strategy>,
    broker: RunBroker,
    tracks: Vec<Track>,
    feed: Arc<dyn MarketFeed>,
    clock: &'a dyn Clock,
    /// When the loop last ran.
    awake_ns: i64,
    seq: u64,
    /// When each instrument's trading hours are looked up again.
    session_due_ns: BTreeMap<InstrumentId, i64>,
    quotes: Option<Quotes>,
    /// Quotes the orders have not met yet, oldest first.
    unsaved: BTreeMap<InstrumentId, Vec<Tick>>,
    /// Until when some of them wait for the first price of another share.
    together_until_ns: Option<i64>,
    without_quotes: BTreeSet<InstrumentId>,
    /// When the newest price of each share was made that splits were asked for with, or that came soon
    /// after such a one.
    split_priced_ns: BTreeMap<InstrumentId, i64>,
    /// When to ask again for a share that had no answer, and whether the user knows. Its prices wait.
    split_retry: BTreeMap<InstrumentId, (i64, bool)>,
    /// When to count the volume of a share again whose orders wait for it, and how often that was done.
    volume_due: BTreeMap<InstrumentId, (i64, u32)>,
    /// A share the strategy trades or looks at was split.
    split: bool,
    /// When the source last answered which dividends each held instrument has paid.
    dividends_asked_ns: BTreeMap<InstrumentId, i64>,
    /// When it did not answer that.
    dividends_failed_ns: BTreeMap<InstrumentId, i64>,
    /// Days of an instrument that the user knows were left out.
    left_out: BTreeSet<(InstrumentId, NaiveDate)>,
    /// Listed holidays already checked and treated as closed (no regular price found).
    holiday_closed: BTreeSet<(InstrumentId, NaiveDate)>,
    /// When to look again whether the market of a listed holiday opened after all.
    holiday_look_ns: BTreeMap<(InstrumentId, NaiveDate), i64>,
    /// Listed holidays of which the last look got no answer, and whether that was after their usual close.
    holiday_unanswered: BTreeMap<(InstrumentId, NaiveDate), bool>,
    /// Listed holidays already announced as closed (so each is printed once).
    holiday_noted: BTreeSet<(InstrumentId, NaiveDate)>,
    /// Strategy warnings and notes on odd bars already shown.
    warned: BTreeSet<String>,
    /// How much the strategy may lose since its best day.
    loss_limit: Option<LossLimit>,
    /// The closes that the money of the strategy was not looked at with yet, and the newest of them.
    closes: BTreeMap<InstrumentId, Price>,
    unvalued: Option<Close>,
    /// Whether the strategy placed the order with this id, as far as it was asked.
    own_orders: BTreeMap<String, bool>,
    /// What [`Strategy::left_out`] said last.
    kept_back: Vec<String>,
    /// Number of [`Strategy::earnings_blocks`] entries already logged.
    seen_earnings_blocks: usize,
    /// Set while a strategy with `max_positions` waits for the bars of all its shares.
    choosing: Option<Choosing>,
    report: &'a mut dyn FnMut(Report<'_>),
}

/// The end of a bar: [`TimeFrame::key`] of the bar, which all symbols share, and the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Close {
    key: i64,
    at_ns: i64,
}

/// Fill waiting orders, warm the strategy up on `history`, then trade each bar as it finishes
/// until `stop` resolves.
#[allow(clippy::too_many_arguments)]
async fn run(
    settings: Settings,
    risk: LiveRisk,
    mut strategy: Box<dyn Strategy>,
    account: PaperBackplane,
    history: Vec<Bar>,
    feed: Arc<dyn MarketFeed>,
    clock: &dyn Clock,
    stop: impl Future<Output = ()>,
    report: &mut dyn FnMut(Report<'_>),
) -> Result<Ended> {
    let track = |id: &InstrumentId, last_open_ns, reference| Track {
        id: id.clone(),
        reference,
        last_open_ns,
        wanted_ns: 0,
        misses: 0,
        first_try_ns: 0,
        next_try_ns: 0,
        failing: false,
        told_late: false,
    };
    let day_before = settings.started_ns - DAY_NS;
    let traded = settings.symbols.iter();
    let decided = |id| *settings.decided.get(id).unwrap_or(&day_before);
    let mut tracks: Vec<_> = traded.map(|id| track(id, decided(id), false)).collect();
    for (id, bars) in &settings.references {
        bars.iter().for_each(|bar| strategy.on_reference(bar));
        let last_open_ns = bars.last().map_or(day_before, |bar| bar.open_ts_ns);
        tracks.push(track(id, last_open_ns, true));
    }
    let prefix = order_prefix(settings.loaded_ns);
    strategy.set_order_prefix(&prefix);
    let own = (strategy.name(), settings.pauses.clone());
    let mut broker = RunBroker::new(
        account,
        risk,
        settings.fallback,
        prefix,
        own,
        settings.basket,
    );
    let loss_limit = strategy.loss_limit();
    broker.unjudged = loss_limit.and_then(|_| settings.best_days.problem());
    broker.charges = settings.charges;
    broker.limited_by = settings.frame.limited_by();
    broker.holidays = settings.holidays.clone();
    broker.propose_queue = settings.propose_queue.clone();
    broker.staging_cash = settings.starting_cash.clone();
    let mut runner = Runner {
        settings,
        strategy,
        broker,
        tracks,
        feed,
        clock,
        awake_ns: clock.now_ns(),
        seq: 0,
        session_due_ns: BTreeMap::new(),
        quotes: None,
        unsaved: BTreeMap::new(),
        together_until_ns: None,
        without_quotes: BTreeSet::new(),
        split_priced_ns: BTreeMap::new(),
        split_retry: BTreeMap::new(),
        volume_due: BTreeMap::new(),
        split: false,
        dividends_asked_ns: BTreeMap::new(),
        dividends_failed_ns: BTreeMap::new(),
        left_out: BTreeSet::new(),
        holiday_closed: BTreeSet::new(),
        holiday_look_ns: BTreeMap::new(),
        holiday_unanswered: BTreeMap::new(),
        holiday_noted: BTreeSet::new(),
        warned: BTreeSet::new(),
        loss_limit,
        closes: BTreeMap::new(),
        unvalued: None,
        own_orders: BTreeMap::new(),
        kept_back: Vec::new(),
        seen_earnings_blocks: 0,
        choosing: None,
        report,
    };
    let mut stop = pin!(stop);
    tokio::select! {
        () = &mut stop => return Ok(Ended::Stopped),
        started = runner.start(history) => started?,
    }
    if runner.split {
        // Nothing was decided on yet.
        let decided = BTreeMap::new();
        return Ok(Ended::Split { decided });
    }
    runner.awake_ns = runner.clock.now_ns();
    if runner.settings.once.is_some() {
        return tokio::select! {
            () = &mut stop => Ok(Ended::Stopped),
            ended = runner.decide_once() => ended,
        };
    }
    loop {
        // Bars are only read here, so stopping in the middle loses nothing.
        let mut fetched = tokio::select! {
            () = &mut stop => break,
            fetched = runner.fetch_due() => fetched,
        };
        runner.after_sleep().await?;
        runner.look_for_splits(&mut fetched).await?;
        runner.credit_due_dividends().await?;
        if runner.split {
            // The strategy starts again after this and takes these bars as past ones.
            runner.choose();
            let traded = runner.tracks.into_iter().filter(|t| !t.reference);
            let decided = traded.map(|t| (t.id, t.last_open_ns)).collect();
            return Ok(Ended::Split { decided });
        }
        runner.drain_quotes();
        runner.on_bars(fetched);
        tokio::select! {
            () = &mut stop => break,
            counted = runner.count_volume() => counted?,
        }
        runner.follow_quotes()?;
        let wait = Duration::from_nanos(runner.wait_ns().unsigned_abs());
        let quote = tokio::select! {
            () = &mut stop => break,
            event = next_quote(&mut runner.quotes) => Some(event),
            () = tokio::time::sleep(wait) => None,
        };
        runner.after_sleep().await?;
        if let Some(event) = quote {
            runner.on_quote(event);
        }
    }
    runner.stop_choosing();
    Ok(Ended::Stopped)
}

/// Whether a bar that opens at `open_ns` comes after the one that opened at `last_ns`. Daily bars of one
/// day can be stamped a little apart.
fn is_newer(frame: TimeFrame, id: &InstrumentId, open_ns: i64, last_ns: i64) -> bool {
    match frame {
        TimeFrame::D1 => open_ns > last_ns + 2 * HOUR_NS,
        _ => frame.key(id, open_ns) > frame.key(id, last_ns),
    }
}

/// Whether a quote is from the regular session. Others fill no order.
fn in_session(tick: &Tick) -> bool {
    tick.session == SessionState::Regular
}

async fn next_quote(quotes: &mut Option<Quotes>) -> MarketEvent {
    if let Some(quotes) = quotes
        && let Some(event) = quotes.events.recv().await
    {
        return event;
    }
    std::future::pending().await
}

/// Take a venue's last price out of `bars` while the closing auction can still move it. The loop asks
/// for that day again. Returns the bar when it stays.
fn drop_unsettled(bars: &mut Vec<Bar>, unofficial: Option<Bar>, now_ns: i64) -> Option<Bar> {
    let bar = unofficial?;
    if now_ns - bar.close_ts_ns >= LAST_PRICE_SETTLED_NS {
        return Some(bar);
    }
    bars.retain(|b| *b != bar);
    None
}

/// Bars in the order of time, those that run side by side in one group. As in a backtest, bars that
/// end together keep the order of the symbols. Around a half day the bars of one day can end hours
/// apart, and an order that fills at the open of one must not know the close of another.
fn side_by_side(mut due: Vec<(usize, bool, Bar)>) -> Vec<Vec<(usize, bool, Bar)>> {
    // A basket decides on the last one, so bars that may not trade come first.
    due.sort_by_key(|(i, trade, b)| (b.close_ts_ns, *trade, *i));
    let mut groups: Vec<Vec<(usize, bool, Bar)>> = Vec::new();
    for one in due {
        match groups.last_mut() {
            Some(group) if one.2.open_ts_ns < group[0].2.close_ts_ns => group.push(one),
            _ => groups.push(vec![one]),
        }
    }
    groups
}

/// `2026-12-22`, or `2026-12-22 15:01 UTC` for a minute.
fn bar_time(kind: SegmentKind, ts_ns: i64) -> String {
    let time = DateTime::from_timestamp_nanos(ts_ns);
    if kind == SegmentKind::Bars1m {
        time.format("%Y-%m-%d %H:%M UTC").to_string()
    } else {
        time.format("%Y-%m-%d").to_string()
    }
}

/// How a bar of `id` is called in a message: a day is that of its exchange.
fn bar_name(id: &InstrumentId, frame: TimeFrame, (open_ns, close_ns): (i64, i64)) -> String {
    match frame {
        TimeFrame::W1 => format!("week to {}", history::session_date(id, close_ns)),
        TimeFrame::D1 => history::session_date(id, open_ns),
        _ => bar_time(frame.base(), open_ns),
    }
}

/// `named` says whether to name the share: a basket decides on all of them with the last bar of the day.
fn describe((intent, answer, _): &Signal, named: bool) -> String {
    let what = match intent {
        OrderIntent::Submit {
            instrument,
            side,
            qty,
            order_type,
            ..
        } => {
            let share = if named {
                format!(" {instrument}")
            } else {
                String::new()
            };
            format!(
                "{} {}{share} {}",
                format!("{side:?}").to_uppercase(),
                qty.as_decimal(),
                orders::price_terms(*order_type)
            )
        }
        OrderIntent::Cancel {
            client_order_id, ..
        } => format!("cancel {client_order_id}"),
        OrderIntent::Amend {
            client_order_id, ..
        } => format!("amend {client_order_id}"),
    };
    let outcome = match answer {
        None => "not sent, the bar was already over when it came".to_string(),
        Some(ExecutionEvent::Accepted { .. }) => "waits for the next price".to_string(),
        Some(ExecutionEvent::Filled(fill)) => format!("filled at {}", fill.fill_price),
        Some(ExecutionEvent::Cancelled { .. }) => "cancelled".to_string(),
        Some(ExecutionEvent::Rejected { reason, .. }) if is_proposal_note(reason) => reason.clone(),
        Some(ExecutionEvent::Rejected { reason, .. }) => format!("refused: {reason}"),
    };
    format!("{what}, {outcome}")
}

impl Runner<'_> {
    fn note(&mut self, text: String) {
        (self.report)(Report::Note(text));
    }

    /// Show the strategy's warnings that are new.
    fn note_warnings(&mut self) {
        for warning in self.strategy.warnings() {
            if self.warned.insert(warning.clone()) {
                self.note(format!("warning: {warning}"));
            }
        }
        let before = std::mem::replace(&mut self.kept_back, self.strategy.left_out());
        let new = self.kept_back.iter().filter(|text| !before.contains(text));
        for text in new.cloned().collect::<Vec<_>>() {
            self.note(format!("note: {text}"));
        }
        let blocks = self.strategy.earnings_blocks();
        if blocks.len() < self.seen_earnings_blocks {
            self.seen_earnings_blocks = 0;
        }
        if blocks.len() > self.seen_earnings_blocks {
            for block in &blocks[self.seen_earnings_blocks..] {
                self.note(format!(
                    "note: {} on {}: {}",
                    block.instrument, block.date, block.reason
                ));
            }
            self.seen_earnings_blocks = blocks.len();
        }
    }

    /// Emit a single holiday closure note per `(instrument, date)`.
    fn note_holiday_closed(&mut self, id: &InstrumentId, day: NaiveDate, name: &str) {
        if self.holiday_noted.insert((id.canonical(), day)) {
            self.note(format!("note: {id} is closed on {day} ({name})"));
        }
    }

    /// Emit once per market when its built-in holiday list has ended by `now_ns`.
    fn note_list_ended(&mut self, now_ns: i64) {
        let ids: Vec<_> = self.tracks.iter().map(|t| t.id.clone()).collect();
        for note in list_ended_notes(&ids, now_ns) {
            if self.warned.insert(note.clone()) {
                self.note(format!("note: {note}"));
            }
        }
    }

    /// Say which days between two daily bars the strategy never sees.
    fn note_missing_days(&mut self, id: &InstrumentId, before_ns: i64, after_ns: i64) {
        for day in days_between(before_ns, after_ns) {
            if self.left_out.contains(&(id.canonical(), day)) {
                continue;
            }
            if let Some(name) = closed_holiday(id, day, &self.settings.holidays) {
                self.note_holiday_closed(id, day, &name);
                continue;
            }
            self.note(format!(
                "warning: no closing price for {id} on {day}: its market did not open that day, or the venue does \
                 not have the price. The strategy goes on without that day; a later start of `run` asks for it again"
            ));
        }
    }

    fn report_executions(&mut self) {
        for note in std::mem::take(&mut self.broker.risk_notes) {
            self.note(note);
        }
        for note in self.broker.paper.take_size_notes() {
            self.note(format!("note: {note}"));
        }
        for event in std::mem::take(&mut self.broker.executions) {
            (self.report)(Report::Execution(&event));
        }
    }

    async fn start(&mut self, history: Vec<Bar>) -> Result<()> {
        // A strategy may size its first order by the cash in its symbol's currency.
        if self.broker.propose_queue.is_none() {
            for id in &self.settings.symbols {
                let currency = id.infer_currency(self.settings.fallback);
                self.broker.paper.begin_currency(currency)?;
            }
        }
        self.catch_up().await?;
        if self.broker.propose_queue.is_some() {
            let symbols = self.settings.symbols.iter();
            self.broker.staging_currencies = symbols
                .map(|id| id.infer_currency(self.settings.fallback))
                .collect();
            self.broker.refresh_staging();
        }
        if !self.settings.current && self.saved_before_a_split(&history)? {
            self.split = true;
            return Ok(());
        }
        self.refresh_sessions().await;
        let now_ns = self.clock.now_ns();
        self.note_list_ended(now_ns);
        if self.broker.paper.clock_in_doubt() {
            self.note(format!("warning: {}", waiting::CLOCK_IN_DOUBT));
        }
        let mut dates = BTreeMap::new();
        for id in paper::priced_instruments(&self.broker.paper)? {
            // Without a price the engine refuses orders that add risk in that currency.
            match waiting::fetch_dated_quote(&*self.feed, &id, now_ns).await {
                Ok((tick, date)) => {
                    dates.insert(id, date);
                    self.broker.take_price(tick.instrument, tick.last)?;
                }
                Err(e) => {
                    let held = self.broker.paper.ledger().position(&id);
                    let cost = held.and_then(waiting::average_cost);
                    match cost.filter(|_| ensure_supported(&id).is_err()) {
                        Some(cost) => {
                            self.note(format!("warning: no quote for {id}, valuing it at cost"));
                            self.broker.prices.insert(id, cost);
                        }
                        None => self.note(format!("warning: no quote for {id}: {e}")),
                    }
                }
            }
        }
        self.broker.paper.set_quote_dates(&dates);
        self.warm_up(history, now_ns)
    }

    /// Whether `history` goes back to before a split that the account is corrected for. Its bars can then be
    /// of old shares: without a connection the saved ones stand in.
    fn saved_before_a_split(&self, history: &[Bar]) -> Result<bool, EngineError> {
        for id in &self.settings.symbols {
            let own = history.iter().filter(|bar| bar.instrument == *id);
            let first_ns = own.map(|bar| bar.open_ts_ns).min();
            let split = self.broker.paper.last_split(id)?;
            if split.is_some_and(|(ex_ns, _)| first_ns.is_some_and(|first| first < ex_ns)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Follow the settings file. When the computer slept, or the file could not be read, waiting orders meet the prices of that time before any newer one.
    async fn after_sleep(&mut self) -> Result<()> {
        let now_ns = self.clock.now_ns();
        let paused_ns = now_ns - std::mem::replace(&mut self.awake_ns, now_ns);
        self.broker.read_pause()?;
        self.broker.read_limits();
        let known = self.broker.risk.unknown().is_none() && !self.broker.pause_unknown();
        let known_again = self.broker.held && known;
        if paused_ns > SLEPT_NS || known_again {
            self.catch_up().await?;
        }
        self.report_executions();
        Ok(())
    }

    /// Fill what waiting orders missed while nobody was watching.
    async fn catch_up(&mut self) -> Result<()> {
        let now_ns = self.clock.now_ns();
        let mut notes = Vec::new();
        // Before a price that came meanwhile fills a purchase.
        self.broker.read_pause()?;
        let about = ordered(&self.broker.paper)?;
        let RunBroker {
            paper,
            risk,
            risk_notes,
            held,
            name,
            pauses,
            paused,
            unjudged,
            ..
        } = &mut self.broker;
        let limits = |_: &mut Vec<String>| {
            risk_notes.extend(risk.refresh());
            let mut limits = risk.for_waiting();
            // Again, after the prices were asked for. The purchases of a pause that began meanwhile wait until the
            // next look cancels them, and those of an earlier one are gone.
            let now = pauses.look(name).0.or(unjudged.clone());
            limits.exits_only |=
                now.is_some_and(|why| why != PAUSED || paused.as_ref() != Some(&why));
            *held = limits.exits_only;
            limits
        };
        let known = paper.last_splits()?;
        let events = waiting::catch_up(&*self.feed, paper, limits, now_ns, &mut notes).await?;
        // The prices here are of old shares until the next one comes.
        for (id, last) in paper.last_splits()? {
            if known.get(&id) != Some(&last) {
                self.broker.prices.remove(&id);
            }
        }
        for note in notes {
            self.note(format!("warning: {note}"));
        }
        self.broker.record(&about, events);
        self.report_executions();
        Ok(())
    }

    /// Show the strategy every bar up to now without placing an order.
    fn warm_up(&mut self, mut history: Vec<Bar>, now_ns: i64) -> Result<()> {
        // A bar that ended while the history was loading is still to be decided on.
        history.retain(|b| match self.settings.decided.get(&b.instrument) {
            Some(open_ns) => b.open_ts_ns <= *open_ns,
            None => {
                self.settings
                    .frame
                    .decidable_ns_with(b, &self.settings.holidays)
                    <= self.settings.started_ns
            }
        });
        history.sort_by_key(|b| (b.close_ts_ns, b.instrument.canonical()));
        let strategy_name = self.strategy.name().to_string();
        let mut broker = WarmUp {
            known_strategies: std::iter::once(strategy_name.clone()).collect(),
            strategy_name,
            remap_pending: self.settings.once.is_none(),
            ..WarmUp::default()
        };
        // A basket only fills its indicators here. Without money its first rebalance stays due.
        if !self.settings.basket {
            for id in &self.settings.symbols {
                let currency = id.infer_currency(self.settings.fallback);
                // As the account began, so that a restart does not depend on a setting of today.
                let began = self.broker.paper.began_with(currency)?;
                let cash = began.filter(|cash| cash.amount > Decimal::ZERO);
                let default = Money::new(StartingCash::DEFAULT, currency);
                broker.ledger.set_cash(cash.unwrap_or(default));
            }
            // In the shares that trade now, as the bars are.
            for fill in self.broker.paper.ledger().fills.iter().cloned() {
                if self.settings.symbols.contains(&fill.instrument) {
                    let queue = broker.fills.entry(fill.instrument.clone()).or_default();
                    queue.push_back(fill);
                }
            }
            if broker.remap_pending {
                broker.open_orders = self.broker.paper.open_orders()?;
                broker.order_signals = self.broker.paper.order_signals()?;
                broker.know_proposals(self.broker.propose_queue.as_deref(), now_ns)?;
            }
        }
        // The queue holds the fills now, including those of the catch-up just before.
        self.broker.untold.clear();
        let clock = SimulatedClock::new(history.first().map_or(0, |b| b.close_ts_ns));
        let bars = history.len();
        let last = history
            .last()
            .map(|b| (b.instrument.clone(), (b.open_ts_ns, b.close_ts_ns)));
        let mut gaps = Vec::new();
        let history: Vec<_> = history.into_iter().map(MarketEvent::Bar).collect();
        for event in &history {
            broker
                .bar_closes
                .entry(event.instrument().clone())
                .or_default()
                .push_back(event.ts_ns());
        }
        let ends = ends_of_time(&history);
        for (event, last) in history.into_iter().zip(ends) {
            let MarketEvent::Bar(bar) = &event else {
                continue;
            };
            clock.advance_to(bar.close_ts_ns)?;
            if let Some(track) = self.tracks.iter_mut().find(|t| t.id == bar.instrument) {
                if self.settings.frame == TimeFrame::D1 && bar.open_ts_ns > now_ns - 7 * DAY_NS {
                    gaps.push((track.id.clone(), track.last_open_ns, bar.open_ts_ns));
                }
                track.last_open_ns = bar.open_ts_ns;
            }
            self.broker.learn_size(bar);
            let (strategy, end_ns) = (self.strategy.as_mut(), bar.close_ts_ns);
            step(strategy, &mut broker, &event, &clock, &mut self.seq)?;
            if last {
                end_bars(strategy, &mut broker, end_ns, &clock, &mut self.seq)?;
            }
        }
        // Fills since the last bar are told with the next one.
        if broker.remap_pending {
            self.broker.replayed_ids = broker.replayed_ids;
        }
        for (id, fills) in &broker.fills {
            let untold = fills.iter().filter_map(|fill| {
                let own = replayed(&self.broker.replayed_ids, &fill.client_order_id)
                    .or_else(|| waiting::strategy_order_id(&fill.client_order_id))?;
                Some(Untold::new(&ExecutionEvent::Filled(fill.clone()), own))
            });
            let untold: Vec<_> = untold.collect();
            if !untold.is_empty() {
                self.broker.untold.insert(id.clone(), untold);
            }
        }
        for (id, price) in broker.prices {
            self.broker.prices.entry(id).or_insert(price);
        }

        let names: Vec<String> = self
            .settings
            .symbols
            .iter()
            .map(ToString::to_string)
            .collect();
        let frame = self.settings.frame;
        let last = last.map_or("none".to_string(), |(id, bar)| bar_name(&id, frame, bar));
        let running = format!(
            "running `{}` on the paper account: {}, {} bars (Ctrl+C to stop)\n\
             warmed up on {bars} finished bars, the last one {last}; they placed no orders, so {}. \
             The first bar to trade on ends {}",
            self.strategy.name(),
            names.join(", "),
            frame.adjective(),
            if self.settings.basket && frame == TimeFrame::W1 {
                "the basket is brought to its target weights at the end of the next week in which all its symbols \
                 trade, also when that is in the middle of a period and after every restart"
            } else if self.settings.basket {
                "the basket is brought to its target weights on the next day that all its symbols trade, \
                 also when that is in the middle of a period and after every restart"
            } else {
                "a position the strategy would already hold is not opened"
            },
            self.next_bar_end(now_ns),
        );
        if self.settings.once.is_some() {
            // Told by the start that decided on the day after them.
            gaps.clear();
        } else {
            self.note(running);
            let indian = |t: &Track| t.id.is_indian_market();
            if !frame.is_intraday() && self.tracks.iter().any(indian) {
                self.note(INDIA_WAITS.to_string());
            }
        }
        for (id, before_ns, after_ns) in gaps {
            self.note_missing_days(&id, before_ns, after_ns);
        }
        if self.settings.basket {
            // All it can say so far is that nothing was decided, which is by design.
            self.warned.extend(self.strategy.warnings());
        }
        // Those of the past are no news.
        self.kept_back = self.strategy.left_out();
        self.seen_earnings_blocks = self.strategy.earnings_blocks().len();
        self.note_warnings();
        let open = self.broker.paper.open_orders()?;
        for (id, asked_ns) in broker.exits {
            let held = self.broker.paper.ledger().position(&id);
            let held = held.map_or(Decimal::ZERO, |p| p.net_qty());
            let side = if held > Decimal::ZERO {
                Side::Sell
            } else {
                Side::Buy
            };
            let leaving = open.iter().any(|o| o.instrument == id && o.side == side);
            if !held.is_zero() && !leaving {
                self.note(format!(
                    "warning: the strategy would have closed {id} on {}, before this start, and the account still \
                     holds {held}. `run` does not trade on past bars; close it yourself or wait for the next signal",
                    bar_name(&id, frame, (asked_ns, asked_ns))
                ));
            }
        }
        Ok(())
    }

    /// When the next bar of any symbol ends.
    fn next_bar_end(&self, now_ns: i64) -> String {
        let frame = self.settings.frame;
        let kind = frame.base();
        let ends = self.settings.symbols.iter().filter_map(|id| {
            let session = self.session(id);
            let (holidays, open_override) = (&self.settings.holidays, &self.broker.holiday_open);
            if frame.is_built() {
                // The first end that comes after now, to the minute.
                let step = if kind == SegmentKind::Bars1m {
                    MINUTE_NS
                } else {
                    HOUR_NS / 2
                };
                let begin = now_ns.div_euclid(step) * step;
                let later = (1..=10 * DAY_NS / step).map(|n| begin + n * step);
                let ended = later
                    .filter_map(|ts| session.newest_for(id, frame, ts, holidays, open_override));
                let mut last = ended.map(|bar| session.final_ns(id, frame, bar));
                return last.find(|ts| *ts > now_ns);
            }
            if kind == SegmentKind::Bars1m
                && session.contains_for(id, now_ns, holidays, open_override)
            {
                return Some((now_ns.div_euclid(MINUTE_NS) + 1) * MINUTE_NS);
            }
            let (open, end) = session.next_for(id, now_ns, holidays, open_override)?;
            if kind == SegmentKind::Bars1m {
                return Some(open + MINUTE_NS);
            }
            // One that has just ended can still be waited for.
            let wait_ns = session.final_ns(id, frame, (open, end)) - end;
            let (_, end) = session.next_for(id, now_ns - wait_ns, holidays, open_override)?;
            Some(end + wait_ns)
        });
        ends.min()
            .map_or("when its market opens".to_string(), |ts| {
                format!("at {}", bar_time(SegmentKind::Bars1m, ts))
            })
    }

    /// Look up trading hours: at the start, and again as each session opens, because the length
    /// of the day's session is only known then.
    async fn refresh_sessions(&mut self) {
        let now_ns = self.clock.now_ns();
        let mut ids: BTreeSet<_> = self.tracks.iter().map(|t| t.id.clone()).collect();
        ids.extend(paper::priced_instruments(&self.broker.paper).unwrap_or_default());
        ids.retain(|id| self.session_due_ns.get(id).is_none_or(|due| *due <= now_ns));
        let always = |id: &InstrumentId| id.is_crypto_pair() || ensure_supported(id).is_err();
        let asked = ids.iter().filter(|id| !always(id)).count();
        // Later on this is part of the day and not worth a line.
        let mut loading = self
            .session_due_ns
            .is_empty()
            .then(|| history::Loading::new("trading hours", asked));
        for id in ids {
            if always(&id) {
                self.session_due_ns.insert(id.clone(), i64::MAX);
                self.broker.sessions.insert(id, Session::ALWAYS);
                continue;
            }
            let from = now_ns - 10 * DAY_NS;
            let place = loading.as_mut().and_then(|loading| loading.next(&id));
            let daily = self.feed.fetch_history(&id, "1d", from, now_ns).await;
            drop(place);
            let known = self.broker.sessions.contains_key(&id);
            let due = match daily.ok().and_then(|d| Session::from_daily(&id, &d)) {
                Some(session) => {
                    let session = session.usual(&id, &self.settings.holidays);
                    self.broker.sessions.insert(id.clone(), session);
                    let (holidays, open_override) =
                        (&self.settings.holidays, &self.broker.holiday_open);
                    let running_or_next = session.next_for(&id, now_ns, holidays, open_override);
                    let opens = running_or_next.and_then(|(open, end)| {
                        if open > now_ns {
                            return Some(open);
                        }
                        session
                            .next_for(&id, end, holidays, open_override)
                            .map(|(open, _)| open)
                    });
                    opens.unwrap_or(now_ns + DAY_NS)
                }
                None => {
                    // `run --once` asks again until it knows them, and says so itself.
                    if !known && self.settings.once.is_none() {
                        self.note(format!(
                            "warning: the trading hours of {id} are not known yet, so it is asked for prices all the time"
                        ));
                    }
                    now_ns + 10 * MINUTE_NS
                }
            };
            self.session_due_ns.insert(id, due);
        }
    }

    fn session(&self, id: &InstrumentId) -> Session {
        *self.broker.sessions.get(id).unwrap_or(&Session::ALWAYS)
    }

    /// See whether the market opened on a listed holiday since `track`'s last bar, because a regular price always
    /// wins over the list. It asks for a quote until free prices, which can be late, would show the open, and
    /// for the bar after the close. Without an answer it asks again later, and only an answer closes the day.
    /// Without a last bar, for a share that is only held or ordered, it looks for a quote of today alone.
    async fn probe_holiday(&mut self, id: InstrumentId, last_open_ns: Option<i64>, now_ns: i64) {
        let session = self.session(&id);
        if session.weekends || id.is_crypto_pair() {
            return;
        }
        let canon = id.canonical();
        let last_date = local_date(&id, last_open_ns.unwrap_or(0));
        if closed_holiday(&id, last_date, &self.settings.holidays).is_some() {
            // The bar itself is the proof, also one that was there at the start.
            self.broker.holiday_open.insert((canon.clone(), last_date));
        }
        let today_day = session.local(now_ns).div_euclid(DAY_NS);
        let last_day =
            last_open_ns.map_or(today_day - 1, |ns| session.local(ns).div_euclid(DAY_NS));
        let start_day = (last_day + 1).max(today_day - 7);
        for day in start_day..=today_day {
            let Some(date) = NaiveDate::from_epoch_days(i32::try_from(day).unwrap_or_default())
            else {
                continue;
            };
            let key = (canon.clone(), date);
            if self.broker.holiday_open.contains(&key) || self.holiday_closed.contains(&key) {
                continue;
            }
            let Some(name) = closed_holiday(&id, date, &self.settings.holidays) else {
                continue;
            };
            let (open_h, end_h) = session.regular_on_day(date, day);
            let final_h = session.final_ns(&id, TimeFrame::D1, (open_h, end_h));
            let look_ns = self.holiday_look_ns.get(&key).copied();
            if now_ns < open_h || look_ns.is_some_and(|look_ns| now_ns < look_ns) {
                continue;
            }
            if last_open_ns.is_none() && now_ns >= final_h {
                continue;
            }
            let again_ns = now_ns + HOLIDAY_LOOK_NS;
            self.holiday_look_ns.insert(key.clone(), again_ns);
            self.holiday_unanswered
                .insert(key.clone(), now_ns >= final_h);
            if now_ns < final_h {
                if let Ok(tick) = self.feed.fetch_quote(&id).await {
                    self.holiday_unanswered.remove(&key);
                    if in_session(&tick) && local_date(&id, tick.ts_ns) == date {
                        self.broker.holiday_open.insert(key);
                    } else if now_ns >= open_h + HOLIDAY_SURE_NS {
                        self.holiday_look_ns.insert(key, final_h);
                        self.note_holiday_closed(&id, date, &name);
                    }
                }
                continue;
            }
            let mut from = if self.settings.frame.is_intraday() {
                open_h - DAY_NS
            } else {
                last_open_ns.unwrap_or(open_h - DAY_NS) + 1
            };
            if id.is_indian_market() {
                from -= IDLE_CONTEXT_NS;
            }
            let answer = self.feed.fetch_history(&id, "1d", from, now_ns).await;
            let Ok(mut history) = answer else {
                continue;
            };
            // Also one that can still change: it shows that there was trading.
            history.bars.extend(history.unofficial.take());
            leave_out_idle(
                &id,
                SegmentKind::Bars1d,
                &[],
                &history.odd,
                &mut history.bars,
            );
            let dates = || history.bars.iter().map(|b| local_date(&id, b.open_ts_ns));
            if dates().any(|day| day == date) {
                self.holiday_unanswered.remove(&key);
                self.broker.holiday_open.insert(key);
                continue;
            }
            if !dates().any(|day| day > date) {
                let Ok(tick) = self.feed.fetch_quote(&id).await else {
                    continue;
                };
                if in_session(&tick) && local_date(&id, tick.ts_ns) == date {
                    self.holiday_unanswered.remove(&key);
                    self.broker.holiday_open.insert(key);
                    continue;
                }
                // The bar can come some minutes later, when the quote is one from after the close.
                let settled = self.holiday_noted.contains(&key) || self.settings.once.is_some();
                if !settled && now_ns < final_h + HOLIDAY_SURE_NS {
                    continue;
                }
            }
            self.holiday_unanswered.remove(&key);
            self.holiday_closed.insert(key);
            self.note_holiday_closed(&id, date, &name);
        }
    }

    /// Ask for the bars that should have finished. Venues can be some seconds late with one, and
    /// on an unlisted holiday there is none, so the pauses between attempts grow.
    async fn fetch_due(&mut self) -> Vec<Fetched> {
        self.refresh_sessions().await;
        self.note_list_ended(self.clock.now_ns());
        let frame = self.settings.frame;
        let (kind, minutes) = (frame.base(), frame.is_intraday());
        let mut out = Vec::new();
        for id in paper::priced_instruments(&self.broker.paper).unwrap_or_default() {
            if self.tracks.iter().all(|track| track.id != id) {
                self.probe_holiday(id, None, self.clock.now_ns()).await;
            }
        }
        for i in 0..self.tracks.len() {
            let now_ns = self.clock.now_ns();
            let session = self.session(&self.tracks[i].id);
            let (id, last_open_ns) = (self.tracks[i].id.clone(), self.tracks[i].last_open_ns);
            self.probe_holiday(id, Some(last_open_ns), now_ns).await;
            let track = &mut self.tracks[i];
            let Some((open_ns, end_ns)) = session.newest_for(
                &track.id,
                frame,
                now_ns,
                &self.settings.holidays,
                &self.broker.holiday_open,
            ) else {
                continue;
            };
            if !is_newer(frame, &track.id, open_ns, track.last_open_ns) {
                continue;
            }
            if track.wanted_ns != end_ns {
                track.wanted_ns = end_ns;
                track.misses = 0;
                track.told_late = false;
                track.first_try_ns = if minutes {
                    end_ns + 3 * SECOND_NS
                } else {
                    let settled_ns = session.final_ns(&track.id, frame, (open_ns, end_ns));
                    settled_ns.max(end_ns + MINUTE_NS)
                };
                track.next_try_ns = track.first_try_ns;
            }
            if now_ns < track.next_try_ns {
                continue;
            }
            let mut from = track.last_open_ns + 1;
            if !minutes && track.id.is_indian_market() {
                from -= IDLE_CONTEXT_NS;
            }
            let resolution = if minutes { "1m" } else { "1d" };
            let mut unofficial = None;
            let mut odd = Vec::new();
            let mut bars = self
                .feed
                .fetch_history(&track.id, resolution, from, now_ns)
                .await
                .map(|mut history| {
                    odd = history.odd;
                    // The closing auction can still move Yahoo's last price for a moment.
                    unofficial = history
                        .unofficial
                        .filter(|b| now_ns - b.close_ts_ns >= LAST_PRICE_SETTLED_NS);
                    history.bars.extend(unofficial.clone());
                    history.bars
                });
            if let Ok(bars) = &mut bars {
                // Of a bar that is built, all parts are needed.
                let last = if frame.is_built() {
                    i64::MIN
                } else {
                    series_key(kind, track.last_open_ns)
                };
                bars.sort_by_key(|b| b.open_ts_ns);
                leave_out_idle(&track.id, kind, &[], &odd, bars);
                odd.retain(|o| series_key(kind, o.open_ts_ns) > last);
                bars.retain(|b| {
                    let ended = if minutes {
                        b.close_ts_ns <= now_ns
                    } else {
                        hours::is_final_day(b, now_ns)
                    };
                    ended
                        && series_key(kind, b.open_ts_ns) > last
                        // Yahoo stamps the minute still forming with its last trade, and adds the
                        // closing price as a minute after the session.
                        && (!minutes
                            || (b.open_ts_ns % MINUTE_NS == 0
                                && session.contains_for(
                                    &track.id,
                                    b.open_ts_ns,
                                    &self.settings.holidays,
                                    &self.broker.holiday_open,
                                )))
                });
                let mut unofficial = unofficial.filter(|b| bars.last() == Some(b));
                if frame.is_built() {
                    let known = Known {
                        from: Some(from),
                        to: i64::MAX,
                        now: now_ns,
                    };
                    let built =
                        frame.build_with(std::mem::take(bars), known, &self.settings.holidays);
                    *bars = built.unwrap_or_default();
                    let last = frame.key(&track.id, track.last_open_ns);
                    bars.retain(|b| frame.key(&track.id, b.open_ts_ns) > last);
                    unofficial = unofficial.filter(|_| !bars.is_empty());
                }
                if let Some(bar) = unofficial {
                    self.note(format!("note: {}", unofficial_text(&bar)));
                }
            }
            for o in odd.iter().filter(|o| o.left_out && !minutes) {
                let track = &mut self.tracks[i];
                self.left_out.insert((track.id.canonical(), o.day));
                // The note below says why the bar that is waited for does not come.
                track.told_late |= track.wanted_ns - o.close_ts_ns < DAY_NS / 2;
            }
            // A bar that is left out is asked for, and left out, again and again.
            for text in stockwise_venues::history::odd_texts(&self.tracks[i].id, &odd) {
                if self.warned.insert(text.clone()) {
                    self.note(format!("note: {text}"));
                }
            }
            out.push((i, now_ns, bars));
        }
        out
    }

    /// End the buys of this strategy that were to fill in `bar` and did not, because a holding is in doubt. The
    /// strategy decides anew now: an old buy that fills later could miss the signal that sells it.
    fn end_held_up(&mut self, bar: &Bar) -> Result<()> {
        let name = self.strategy.name();
        let mut held_up = self.broker.paper.open_orders()?;
        held_up.retain(|order| {
            order.instrument == bar.instrument
                && order.side == Side::Buy
                && order.placed_ns < bar.open_ts_ns
                && is_one_shot(order.order_type, order.tif)
                && pause::is_purchase_of(name, &order.client_order_id)
        });
        if held_up.is_empty() {
            return Ok(());
        }
        let doubts = self.in_doubt(&bar.instrument)?;
        let Some(doubt) = doubts.first() else {
            return Ok(());
        };
        let about = ordered(&self.broker.paper)?;
        for order in held_up {
            let ended = self.broker.paper.cancel_order(&order.client_order_id)?;
            self.broker.record(&about, vec![ended]);
            self.note(format!(
                "warning: the last buy of {} ended without a fill, because it is not known whether {doubt} was split",
                order.instrument
            ));
        }
        self.report_executions();
        Ok(())
    }

    /// Holdings in the currency of `instrument` whose price does not count, because it is not known whether they were
    /// split. The account refuses every buy in that currency then.
    fn in_doubt(&self, instrument: &InstrumentId) -> Result<Vec<InstrumentId>> {
        let currency = instrument.infer_currency(self.settings.fallback);
        let (broker, now_ns) = (&self.broker, self.clock.now_ns());
        let doubts = broker.paper.doubts(&broker.prices, now_ns)?.into_iter();
        Ok(doubts
            .filter(|(_, own)| *own == currency)
            .map(|(id, _)| id)
            .collect())
    }

    fn on_bars(&mut self, fetched: Vec<Fetched>) {
        let frame = self.settings.frame;
        let first_pause = if frame.is_intraday() {
            5 * SECOND_NS
        } else {
            MINUTE_NS
        };
        // The last minute of a longer bar can be late, and the order for the next one waits for it.
        let longest_pause = if frame.is_intraday() && frame.is_built() {
            MINUTE_NS
        } else {
            HOUR_NS
        };
        let daily = frame == TimeFrame::D1;
        let mut due = Vec::new();
        for (i, asked_ns, result) in fetched {
            let track = &mut self.tracks[i];
            let pause = (first_pause << track.misses.min(12)).min(longest_pause);
            track.next_try_ns = asked_ns + pause;
            track.misses += 1;
            let id = track.id.clone();
            match result {
                Ok(bars) if track.reference => {
                    track.failing = false;
                    for bar in bars {
                        self.strategy.on_reference(&bar);
                        track.last_open_ns = bar.open_ts_ns;
                    }
                }
                Ok(bars) => {
                    track.failing = false;
                    let late = !frame.is_intraday()
                        && bars.is_empty()
                        && asked_ns - track.wanted_ns >= HOUR_NS;
                    if late && !std::mem::replace(&mut track.told_late, true) {
                        let day = bar_time(SegmentKind::Bars1d, track.wanted_ns - 1);
                        self.note(format!(
                            "warning: no closing price for {id} on {day} yet: its market did not open that day, or \
                             the venue is late. {}; it is asked for at least every hour",
                            if daily {
                                format!(
                                    "The strategy decides nothing on {id} until the next closing price comes"
                                )
                            } else {
                                "Without it the week counts as over on Saturday at 12:00 UTC".into()
                            }
                        ));
                    }
                    let newest = bars.len().saturating_sub(1);
                    for (n, bar) in bars.into_iter().enumerate() {
                        // A signal is only worth its order while its bar is the latest.
                        let in_time = match &self.settings.once {
                            Some(once) => once.in_time.contains(&id),
                            None => {
                                frame.decidable_ns_with(&bar, &self.settings.holidays)
                                    > self.settings.started_ns
                            }
                        };
                        let trade = n == newest && in_time;
                        due.push((i, trade, bar));
                    }
                }
                Err(e) => {
                    if !std::mem::replace(&mut track.failing, true) {
                        self.note(format!("warning: no new bars for {id}, trying again: {e}"));
                    }
                }
            }
        }
        self.wait_for_references(&mut due, first_pause);
        'all: for group in side_by_side(due) {
            // What was chosen from earlier bars is ordered before the prices of later ones are shown.
            let later = |c: &Choosing| group[0].2.open_ts_ns >= c.first_end_ns;
            if self.choosing.as_ref().is_some_and(later) {
                self.choose();
            }
            // So are the losses of the bars before: a purchase that they end must not fill first.
            let key = frame.key(&group[0].2.instrument, group[0].2.open_ts_ns);
            if self.unvalued.is_some_and(|before| before.key != key) {
                self.look_at_losses();
            }
            let bars: Vec<_> = group.iter().map(|(_, _, b)| b).collect();
            if let Err(e) = self.broker.show_opens(&bars) {
                self.note(format!("warning: the paper account is not available: {e}"));
                break;
            }
            let mut ended_ns = i64::MIN;
            for n in 0..group.len() {
                let (i, trade, bar) = group[n].clone();
                if bar.close_ts_ns != ended_ns {
                    ended_ns = bar.close_ts_ns;
                    let bars = group.iter().map(|(_, _, b)| b);
                    let ended: Vec<_> = bars.filter(|b| b.close_ts_ns == ended_ns).collect();
                    if let Err(e) = self.broker.show_closes(&ended) {
                        self.note(format!("warning: the paper account is not available: {e}"));
                        break 'all;
                    }
                }
                let open_ns = bar.open_ts_ns;
                let key = frame.key(&bar.instrument, open_ns);
                let (id, close) = (bar.instrument.clone(), bar.close);
                let at_ns = bar.close_ts_ns;
                if daily {
                    let id = bar.instrument.clone();
                    self.note_missing_days(&id, self.tracks[i].last_open_ns, open_ns);
                }
                if let Err(e) = self.end_held_up(&bar) {
                    self.note(format!(
                        "warning: the paper account is not available: {e:#}"
                    ));
                    break 'all;
                }
                if let Err(e) = self.on_bar(bar, trade) {
                    // Nothing was changed: this bar and the later ones are asked for again.
                    self.note(format!("warning: the paper account is not available: {e}"));
                    break 'all;
                }
                self.tracks[i].last_open_ns = open_ns;
                self.closes.insert(id, close);
                self.unvalued = Some(Close { key, at_ns });
            }
        }
        if self.settings.once.is_some() || !self.waits_for_others(first_pause) {
            self.choose();
        }
        // After the choice, so that a purchase chosen on these closes ends too.
        if self.losses_are_due() {
            self.look_at_losses();
        }
        // The orders just placed can trade at the current quote, if it is newer than their bar.
        self.show_quotes();
    }

    /// Whether every symbol has the close that the money of the strategy is to be looked at with. One that is an
    /// hour late is not waited for.
    fn losses_are_due(&self) -> bool {
        let Some(close) = self.unvalued else {
            return false;
        };
        let frame = self.settings.frame;
        let mut traded = self.tracks.iter().filter(|track| !track.reference);
        self.clock.now_ns() - close.at_ns >= HOUR_NS
            || traded.all(|track| frame.key(&track.id, track.last_open_ns) >= close.key)
    }

    /// Pause the strategy when it has lost too much since its best day, with the closes so far. Orders that were decided
    /// on at that close have not filled yet, so the purchases among them end.
    fn look_at_losses(&mut self) {
        let (Some(close), Some(limit)) = (self.unvalued.take(), self.loss_limit) else {
            return;
        };
        if let Err(e) = self.judge_losses(limit, close.at_ns) {
            let why = format!("it is not known how far the strategy is below its best day: {e:#}");
            self.broker.unjudged = Some(why);
        } else {
            self.broker.unjudged = None;
        }
        if let Err(e) = self.broker.read_pause() {
            self.note(format!("warning: the paper account is not available: {e}"));
        }
        self.report_executions();
    }

    fn judge_losses(&mut self, limit: LossLimit, at_ns: i64) -> Result<()> {
        let name = self.strategy.name().to_string();
        let mut prices = self.broker.prices.clone();
        // Only the closes of this moment: an older one can be of a share before its split.
        for (id, close) in std::mem::take(&mut self.closes) {
            // One in another unit than the share is booked in would value it wrong. Then it has no price here.
            if self.broker.check_currency(&id)? {
                set_price(&mut prices, id, close);
            }
        }
        let (ledger, paid) = (
            self.broker.paper.ledger(),
            self.broker.paper.recorded_dividends()?,
        );
        let dir = run_days::dir_beside(self.settings.best_days.path());
        let known = RefCell::new(std::mem::take(&mut self.own_orders));
        let own = |id: &str| {
            let mut known = known.borrow_mut();
            let own = known.get(id).copied();
            own.unwrap_or_else(|| {
                let own = run_days::is_order_of(&dir, &name, id);
                known.insert(id.into(), own);
                own
            })
        };
        let money = best_days::own_money(ledger, &paid, own, &prices);
        self.own_orders = known.into_inner();
        let (money, unpriced) = money?;
        for id in unpriced {
            let id = id.to_string();
            let text = format!(
                "warning: `{name}` holds {} and there is no price for it, so nobody checks whether it has lost more than \
                 `max_drawdown_pct`",
                id.trim_start_matches("AUTO:")
            );
            if self.warned.insert(text.clone()) {
                self.note(text);
            }
        }
        let pauses = self.settings.pauses.of(&name)?;
        let best_days = &self.settings.best_days;
        let Some(stopped) = best_days.see(&name, limit, &money, &pauses, at_ns)? else {
            return Ok(());
        };
        let day = |ns| {
            let id = self.settings.symbols.first();
            id.map_or_else(String::new, |id| local_date(id, ns).to_string())
        };
        let text = format!(
            "`{name}` is {}% below its best day, {}, and `max_drawdown_pct` is {}",
            stopped.lost_pct,
            day(stopped.best_at_ns),
            stopped.limit_pct
        );
        let (_, was_paused) =
            self.settings
                .pauses
                .pause_for(&name, self.clock.now_ns(), Some(text.clone()))?;
        if !was_paused {
            self.note(format!("warning: {text}"));
            let text =
                format!("{text}. It buys nothing until you let it go on with `stockwise resume`");
            notice::send(Notice::new(Kind::StrategyStopped, name, text));
        }
        Ok(())
    }

    /// Take the bars out of `due` whose decision needs a bar of another symbol that should be there and
    /// is not. They are asked for again after `pause`. A backtest knows every bar that ended in time, and
    /// venues can be late with one and not with the other.
    fn wait_for_references(&mut self, due: &mut Vec<(usize, bool, Bar)>, pause: i64) {
        let now_ns = self.clock.now_ns();
        let (frame, mut late) = (self.settings.frame, Vec::new());
        let patience = match frame {
            TimeFrame::M1 => REFERENCE_MINUTE_WAIT_NS,
            TimeFrame::D1 => REFERENCE_DAY_WAIT_NS,
            TimeFrame::W1 => REFERENCE_WEEK_WAIT_NS,
            _ => REFERENCE_PART_WAIT_NS,
        };
        let mut waits = |bar: &Bar| {
            let mut waits = false;
            for (n, track) in self.tracks.iter().enumerate().filter(|(_, t)| t.reference) {
                let newest = self.session(&track.id).newest_for(
                    &track.id,
                    frame,
                    bar.close_ts_ns + 1,
                    &self.settings.holidays,
                    &self.broker.holiday_open,
                );
                match newest {
                    Some((open_ns, end_ns))
                        if is_newer(frame, &track.id, open_ns, track.last_open_ns) =>
                    {
                        if now_ns - end_ns < patience {
                            waits = true;
                        } else {
                            late.push((n, end_ns));
                        }
                    }
                    _ => {}
                }
            }
            waits
        };
        let first = due.iter().filter(|(_, _, bar)| waits(bar));
        let first_ns = first.map(|(_, _, bar)| bar.close_ts_ns).min();
        if let Some(first_ns) = first_ns {
            // Later bars wait too, so that the strategy sees all in the order of time.
            due.retain(|(i, _, bar)| {
                let ready = bar.close_ts_ns < first_ns;
                if !ready {
                    self.tracks[*i].next_try_ns = now_ns + pause;
                }
                ready
            });
        }
        for (n, end_ns) in late {
            if !std::mem::replace(&mut self.tracks[n].told_late, true) {
                self.note(format!(
                    "warning: no bar of {} that ended {} yet: its market did not open, or the venue is late. The \
                     strategy decides with the bar before it",
                    self.tracks[n].id,
                    bar_time(SegmentKind::Bars1m, end_ns)
                ));
            }
        }
    }

    /// Whether a share that the strategy can choose has no bar yet of the time it chooses for. Then its venue is
    /// asked again after `pause` at the latest. A backtest has the bars of all shares, but a share can also have none
    /// because nothing was traded, so this ends after a while.
    fn waits_for_others(&mut self, pause: i64) -> bool {
        let Some(choosing) = &self.choosing else {
            return false;
        };
        let first_end_ns = choosing.first_end_ns;
        let (now_ns, frame) = (self.clock.now_ns(), self.settings.frame);
        // Exchanges with one currency can close a little apart.
        let (patience, apart_ns) = match frame {
            TimeFrame::M1 => (CHOOSE_MINUTE_WAIT_NS, 0),
            TimeFrame::D1 => (CHOOSE_DAY_WAIT_NS, CLOSES_APART_NS),
            TimeFrame::W1 => (CHOOSE_WEEK_WAIT_NS, CLOSES_APART_NS),
            _ => (CHOOSE_PART_WAIT_NS, 0),
        };
        let mut waits = false;
        for n in 0..self.tracks.len() {
            let track = &self.tracks[n];
            let session = self.session(&track.id);
            let newest = session.newest_for(
                &track.id,
                frame,
                first_end_ns + apart_ns + 1,
                &self.settings.holidays,
                &self.broker.holiday_open,
            );
            let Some((open_ns, end_ns)) = newest.filter(|(open_ns, _)| *open_ns < first_end_ns)
            else {
                continue;
            };
            if track.reference || !is_newer(frame, &track.id, open_ns, track.last_open_ns) {
                continue;
            }
            let track = &mut self.tracks[n];
            if now_ns - end_ns < patience {
                waits = true;
                let soon = track.first_try_ns.max(now_ns + pause);
                track.next_try_ns = track.next_try_ns.min(soon);
            } else if !std::mem::replace(&mut track.told_late, true) {
                let text = format!(
                    "warning: no bar of {} that ended {} yet: nothing was traded, or the venue is late. The strategy \
                     chooses between the other shares",
                    track.id,
                    bar_time(SegmentKind::Bars1m, end_ns)
                );
                self.note(text);
            }
        }
        waits
    }

    /// Show the strategy a bar and place its orders. With a choice to make, [`Self::choose`] reports it.
    fn on_bar(&mut self, bar: Bar, trade: bool) -> Result<(), EngineError> {
        // A basket weighs its symbols against each other, so a close in another unit would make it trade
        // the others. Without that close it waits for a day on which all of them have one.
        if self.settings.basket && !self.broker.check_currency(&bar.instrument)? {
            self.report_executions();
            return Ok(());
        }
        let frame = self.settings.frame;
        self.broker.trading = trade;
        self.broker.after_session = !frame.is_intraday()
            && (is_long(&bar) || bar.close_ts_ns - bar.open_ts_ns < 23 * HOUR_NS);
        let event = MarketEvent::Bar(bar.clone());
        self.broker.staged_at_ns = Some(self.clock.now_ns());
        let done = step(
            self.strategy.as_mut(),
            &mut self.broker,
            &event,
            self.clock,
            &mut self.seq,
        );
        self.report_executions();
        done?;
        let signals = self.take_signals();
        let decided = Decided {
            bar,
            signals,
            trade,
        };
        if self.settings.picks {
            let choosing = self.choosing.get_or_insert_with(|| Choosing {
                first_end_ns: decided.bar.close_ts_ns,
                seen: Vec::new(),
            });
            choosing.seen.push(decided);
        } else {
            self.tell_decided(&decided);
        }
        Ok(())
    }

    /// What the strategy asked for since the last call, each with its reason.
    fn take_signals(&mut self) -> Vec<Signal> {
        let mut signals = std::mem::take(&mut self.broker.signals);
        if !signals.is_empty() {
            let mut why: BTreeMap<String, Reason> = self.strategy.reasons().into_iter().collect();
            for (intent, _, reason) in &mut signals {
                *reason = why.remove(intent.client_order_id());
            }
        }
        signals
    }

    /// Let the strategy choose between the shares whose bars ran side by side, and report what it decided on
    /// each of them.
    fn choose(&mut self) {
        let Some(Choosing { mut seen, .. }) = self.choosing.take() else {
            return;
        };
        let now_ns = seen.iter().map(|d| d.bar.close_ts_ns).max().unwrap_or(0);
        let late = seen.iter().filter(|d| !d.trade);
        self.broker.late = late.map(|d| d.bar.instrument.clone()).collect();
        self.broker.trading = true;
        self.broker.after_session = !self.settings.frame.is_intraday();
        let (strategy, broker) = (self.strategy.as_mut(), &mut self.broker);
        broker.staged_at_ns = Some(self.clock.now_ns());
        broker.refresh_staging();
        if let Err(e) = end_bars(strategy, broker, now_ns, self.clock, &mut self.seq) {
            self.note(format!("warning: the paper account is not available: {e}"));
        }
        self.broker.late.clear();
        self.report_executions();
        for signal in self.take_signals() {
            let own = |d: &&mut Decided| d.bar.instrument == *signal.0.instrument();
            if let Some(decided) = seen.iter_mut().find(own) {
                decided.signals.push(signal);
            }
        }
        for decided in &seen {
            self.tell_decided(decided);
        }
    }

    /// `run` stops while the strategy waits to choose. It buys nothing any more, and the day stays open for
    /// `run --once`. What was sold on it is told like every other order.
    fn stop_choosing(&mut self) {
        let Some(choosing) = self.choosing.take() else {
            return;
        };
        let last = choosing.seen.iter().max_by_key(|d| d.bar.close_ts_ns);
        let named = last.map(|Decided { bar, .. }| {
            let times = (bar.open_ts_ns, bar.close_ts_ns);
            bar_name(&bar.instrument, self.settings.frame, times)
        });
        for decided in choosing.seen.iter().filter(|d| !d.signals.is_empty()) {
            self.tell_decided(decided);
        }
        let again = if self.settings.days.is_some() {
            ". `run --once` can still decide on it before the next open"
        } else {
            ""
        };
        self.note(format!(
            "warning: stopped while the strategy waited for the prices of all shares, so nothing was bought on the \
             signals of {}{again}",
            named.unwrap_or_default()
        ));
    }

    fn tell_decided(&mut self, decided: &Decided) {
        let Decided {
            bar,
            signals,
            trade,
        } = decided;
        self.note_day(&bar.instrument, bar.open_ts_ns);
        let closed_ns = bar.close_ts_ns;
        let head = format!(
            "{} {} close {}",
            bar_name(
                &bar.instrument,
                self.settings.frame,
                (bar.open_ts_ns, bar.close_ts_ns)
            ),
            bar.instrument,
            bar.close.as_decimal().round_dp(4).normalize()
        );
        self.write_reasons(signals);
        (self.report)(Report::Bar(bar, signals, *trade));
        for (intent, answer, _) in signals {
            if let Some(ExecutionEvent::Accepted { .. }) = answer
                && let Some(quote) = self.broker.quotes.get(intent.instrument())
                && quote.ts_ns > closed_ns
            {
                let id = intent.instrument().clone();
                self.unsaved
                    .entry(id)
                    .or_insert_with(|| vec![quote.clone()]);
            }
        }
        let said = if signals.is_empty() {
            let blocks = self.strategy.earnings_blocks();
            let start = if blocks.len() < self.seen_earnings_blocks {
                0
            } else {
                self.seen_earnings_blocks
            };
            let just_blocked = blocks[start..]
                .iter()
                .rev()
                .find(|b| b.instrument.canonical() == bar.instrument.canonical());
            if let Some(block) = just_blocked {
                self.strategy
                    .blocked_reason(&bar.instrument)
                    .unwrap_or_else(|| block.reason.clone())
            } else {
                "no signal".to_string()
            }
        } else {
            let named = self.settings.basket;
            let texts: Vec<_> = signals.iter().map(|s| describe(s, named)).collect();
            texts.join("; ")
        };
        (self.report)(Report::Decision(format!("{head}: {said}")));
        self.note_warnings();
    }

    /// Write down in the account why its orders were sent. No order depends on it.
    fn write_reasons(&mut self, signals: &[Signal]) {
        for signal in signals {
            let (
                OrderIntent::Submit { .. },
                Some(answer @ (ExecutionEvent::Filled(_) | ExecutionEvent::Accepted { .. })),
                Some(reason),
            ) = signal
            else {
                continue;
            };
            let id = answer.client_order_id();
            if let Err(e) = self.broker.paper.set_reason(id, &reason.text) {
                self.note(format!("warning: the reason of {id} was not saved: {e}"));
            }
        }
    }

    fn on_quote(&mut self, event: MarketEvent) {
        if let MarketEvent::Tick(tick) = event {
            let id = tick.instrument.clone();
            // Before the open nobody can say yet whether that is a split. The first price of the session is near.
            let known = self.broker.prices.get(&id);
            if !in_session(&tick) && known.is_some_and(|known| price_jumped(*known, tick.last)) {
                return;
            }
            self.unsaved.entry(id).or_default().push(tick);
            self.show_quotes();
        }
    }

    /// Show the quotes in `unsaved` to the waiting orders. The first ones of a session count at the same
    /// moment, as the opens do in a backtest.
    fn show_quotes(&mut self) {
        if self.unsaved.is_empty() {
            return;
        }
        if let Err(e) = self.show_arrived() {
            self.note(format!("warning: the paper account is not available: {e}"));
            for ticks in self.unsaved.values_mut() {
                ticks.drain(..ticks.len() - 1);
            }
        }
        self.report_executions();
    }

    fn show_arrived(&mut self) -> Result<(), EngineError> {
        let now_ns = self.clock.now_ns();
        // A price that may be of new shares counts as none until splits were asked for.
        let unchecked = |(id, ticks): &(&InstrumentId, &Vec<Tick>)| {
            let mut ticks = ticks.iter().filter(|t| in_session(t));
            ticks.any(|t| self.may_be_split(id, t.ts_ns))
        };
        let unchecked = self.unsaved.iter().filter(unchecked);
        let unchecked: BTreeSet<_> = unchecked.map(|(id, _)| id.clone()).collect();
        let mut held_up = self.broker.held_up(&self.unsaved, &unchecked, now_ns)?;
        if held_up.is_empty() {
            self.together_until_ns = None;
        } else if now_ns >= *self.together_until_ns.get_or_insert(now_ns + TOGETHER_NS) {
            self.together_until_ns = None;
            held_up.clear();
        }
        held_up.extend(unchecked);
        let frame = self.settings.frame;
        // The first of each together, then the second of each, and so on.
        loop {
            let ready = self.unsaved.iter().filter(|(id, _)| !held_up.contains(id));
            let ticks: Vec<_> = ready.map(|(_, ticks)| ticks[0].clone()).collect();
            if ticks.is_empty() {
                return Ok(());
            }
            self.broker.quote(&ticks, frame, now_ns)?;
            for tick in ticks {
                if let Some(ticks) = self.unsaved.get_mut(&tick.instrument) {
                    ticks.remove(0);
                }
                if in_session(&tick) {
                    self.price_checked(&tick.instrument, tick.ts_ns);
                }
                self.broker.quotes.insert(tick.instrument.clone(), tick);
            }
            self.unsaved.retain(|_, ticks| !ticks.is_empty());
        }
    }

    /// Handle the quotes that arrived before the bars about to be decided on.
    fn drain_quotes(&mut self) {
        while let Some(event) = self.quotes.as_mut().and_then(|q| q.events.try_recv().ok()) {
            self.on_quote(event);
        }
    }

    /// Whether a price made at `ts_ns` can be the first of new shares: it is the first of a session.
    fn may_be_split(&self, id: &InstrumentId, ts_ns: i64) -> bool {
        if id.is_crypto_pair() {
            return false;
        }
        let Some(checked_ns) = self.split_priced_ns.get(id) else {
            return true;
        };
        // One from just before the open says nothing about the session.
        let opened = self.broker.bar_open(id, TimeFrame::D1, ts_ns);
        ts_ns - checked_ns > NEW_SESSION_NS || opened.is_some_and(|open| *checked_ns < open)
    }

    fn price_checked(&mut self, id: &InstrumentId, ts_ns: i64) {
        let newest = self.split_priced_ns.entry(id.clone()).or_insert(ts_ns);
        *newest = ts_ns.max(*newest);
    }

    /// Ask for splits of the shares with the first price of a session, before anything uses that price.
    /// A bar whose share could not be looked up is taken out of `fetched` and asked for again.
    async fn look_for_splits(&mut self, fetched: &mut Vec<Fetched>) -> Result<()> {
        let mut priced: BTreeMap<InstrumentId, i64> = BTreeMap::new();
        let ticks = self.unsaved.values().flatten().filter(|t| in_session(t));
        let ticks = ticks.map(|t| (&t.instrument, t.ts_ns));
        let bars = fetched.iter().filter_map(|(_, _, bars)| bars.as_ref().ok());
        // The prices of a week are those of its last day, and a split can come in the middle.
        let priced_ns = |b: &Bar| {
            if is_long(b) {
                b.close_ts_ns
            } else {
                b.open_ts_ns
            }
        };
        let bars = bars.flatten().map(|b| (&b.instrument, priced_ns(b)));
        for (id, ts_ns) in ticks.chain(bars) {
            let newest = priced.entry(id.clone()).or_insert(ts_ns);
            *newest = ts_ns.max(*newest);
        }
        priced.retain(|id, ts_ns| self.may_be_split(id, *ts_ns));
        let now_ns = self.clock.now_ns();
        for (id, ts_ns) in priced {
            let retry = self.split_retry.get(&id).copied();
            if let Some((at_ns, _)) = retry.filter(|(at_ns, _)| now_ns < *at_ns) {
                self.ask_again(&id, at_ns, fetched);
                continue;
            }
            let followed = self.tracks.iter().any(|track| track.id == id);
            let loaded_ns = self.settings.loaded_ns;
            let mut check = self.broker.paper.split_check_of(&id)?;
            if followed {
                // The strategy has to hear of a split that is booked already, too.
                let check = check.get_or_insert_with(|| SplitCheck {
                    instrument: id.clone(),
                    since_ns: loaded_ns,
                    seen: None,
                    looked: None,
                });
                check.since_ns = check.since_ns.min(loaded_ns);
            }
            if let Some(check) = check {
                let mut notes = Vec::new();
                let newest = |_: &InstrumentId| Some(ts_ns);
                let found = splits::find(&*self.feed, &[check], newest, now_ns, &mut notes).await;
                if !found.unsure.is_empty() {
                    // No answer, or no price of a new share yet. Until then nothing sees its prices.
                    let told = retry.is_some_and(|(_, told)| told);
                    if let Some(why) = found.failure.filter(|_| retry.is_some() && !told) {
                        self.note(format!("warning: {why}. Its prices wait for that"));
                    }
                    let at_ns = now_ns + SPLIT_RETRY_NS;
                    self.ask_again(&id, at_ns, fetched);
                    self.split_retry
                        .insert(id, (at_ns, told || retry.is_some()));
                    continue;
                }
                self.split |= followed && found.splits.iter().any(|s| s.ex_ns > loaded_ns);
                if !found.splits.is_empty() {
                    // That of an old share.
                    self.broker.prices.remove(&id);
                }
                notes.extend(found.book(&mut self.broker.paper, now_ns)?);
                for note in notes {
                    self.note(format!("warning: {note}"));
                }
            }
            // What the day began with is not known yet, or was read at the start as the price of an old share.
            if self.broker.paper.needs_quote_date(&id)?
                && let Ok((tick, date)) = waiting::fetch_dated_quote(&*self.feed, &id, now_ns).await
            {
                // The price with its time: the one here can be of an old share.
                self.broker.paper.set_quote_date(id.clone(), date);
                self.broker.take_price(tick.instrument, tick.last)?;
            }
            self.split_retry.remove(&id);
            self.price_checked(&id, ts_ns);
        }
        if self.split {
            self.note("the strategy starts again on the prices of the new shares".into());
        }
        Ok(())
    }

    /// Check held or recently traded non-crypto positions for due ex-date dividends and credit them
    /// into the paper account. The source is asked a few times a day for each instrument, see [`dividends_due_ns`],
    /// and each `(instrument, ex_day)` is credited once ever.
    pub(super) async fn credit_due_dividends(&mut self) -> Result<()> {
        let now_ns = self.clock.now_ns();
        let from_ns = now_ns.saturating_sub(45 * 86_400 * 1_000_000_000);
        let candidates: Vec<(InstrumentId, Currency)> = {
            let ledger = self.broker.paper.ledger();
            ledger
                .positions
                .values()
                .filter(|pos| {
                    if pos.instrument.is_crypto_pair() || !self.feed.has_dividends(&pos.instrument)
                    {
                        return false;
                    }
                    if !pos.net_qty().is_zero() {
                        return true;
                    }
                    let canonical = pos.instrument.canonical();
                    ledger
                        .fills
                        .iter()
                        .any(|f| f.instrument.canonical() == canonical && f.ts_ns >= from_ns)
                })
                .map(|pos| (pos.instrument.clone(), pos.currency))
                .collect()
        };
        for (instrument, currency) in candidates {
            let due_ns = dividends_due_ns(&instrument, now_ns, &self.settings.holidays);
            let asked = self.dividends_asked_ns.get(&instrument);
            let failed = self.dividends_failed_ns.get(&instrument);
            if asked.is_some_and(|asked_ns| *asked_ns >= due_ns)
                || failed.is_some_and(|failed_ns| now_ns - failed_ns < DIVIDENDS_RETRY_NS)
            {
                continue;
            }
            let Ok((_, dividends)) = self
                .feed
                .fetch_history_between(&instrument, "1d", from_ns, now_ns)
                .await
            else {
                self.dividends_failed_ns.insert(instrument, now_ns);
                continue;
            };
            self.dividends_asked_ns.insert(instrument.clone(), now_ns);
            for dividend in &dividends {
                if let Some(paid) = self
                    .broker
                    .paper
                    .credit_dividend(dividend, currency, now_ns)?
                {
                    self.note(format!(
                        "dividend credited: {} {} on {} ({} x {})",
                        stockwise_engine::benchmark::display_money(paid.cash, paid.currency),
                        paid.currency.code(),
                        paid.instrument,
                        paid.qty.normalize(),
                        paid.amount.normalize()
                    ));
                }
            }
        }
        Ok(())
    }

    /// Keep the bars of `id` from the strategy, and ask for them again at `at_ns`.
    fn ask_again(&mut self, id: &InstrumentId, at_ns: i64, fetched: &mut Vec<Fetched>) {
        let tracks = &mut self.tracks;
        fetched.retain(|(i, _, bars)| {
            let held = tracks[*i].id == *id && bars.as_ref().is_ok_and(|bars| !bars.is_empty());
            if held {
                tracks[*i].next_try_ns = at_ns;
            }
            !held
        });
    }

    /// Book the orders that have their price as soon as enough was traded for them. The bar of the day settles
    /// the others.
    async fn count_volume(&mut self) -> Result<()> {
        let mut waits: BTreeMap<InstrumentId, i64> = BTreeMap::new();
        // Orders that no bar of this run settles: another one left them, in a share or with a limit that this
        // one does not follow.
        let mut left = BTreeSet::new();
        for order in self.broker.paper.open_orders()? {
            if let Some(ByVolume {
                limited_by,
                priced: Some((_, priced_ns)),
            }) = order.by_volume
            {
                let followed = |t: &Track| !t.reference && t.id == order.instrument;
                let own = limited_by == self.broker.limited_by && self.tracks.iter().any(followed);
                if !own {
                    left.insert(order.instrument.clone());
                } else if limited_by == LimitedBy::Bar {
                    continue;
                }
                let first = waits.entry(order.instrument).or_insert(priced_ns);
                *first = priced_ns.min(*first);
            }
        }
        self.volume_due.retain(|id, _| waits.contains_key(id));
        let mut look_back = false;
        let mut asked = 0;
        for (id, priced_ns) in waits {
            // The others are due as well and come in the next round.
            if asked == VOLUMES_AT_ONCE {
                break;
            }
            let now_ns = self.clock.now_ns();
            let minute_ns = priced_ns.div_euclid(MINUTE_NS) * MINUTE_NS;
            let first = (minute_ns + MINUTE_NS + VOLUME_SETTLED_NS, 0);
            let due = self.volume_due.entry(id.clone()).or_insert(first);
            // Until it is known whether it was split, nothing of its new session counts.
            if now_ns < due.0 || self.split_retry.contains_key(&id) {
                continue;
            }
            // Once a minute at first, and up to four times an hour for one that takes the whole day or week.
            *due = (
                now_ns + (MINUTE_NS << due.1.saturating_sub(2).min(4)),
                due.1 + 1,
            );
            if left.contains(&id) {
                look_back = true;
                continue;
            }
            let from_ns = match self.settings.frame {
                // Also the minutes that no answer had in time on an earlier day.
                TimeFrame::W1 => {
                    week_start(&id, session_day(&id, priced_ns)) * DAY_NS - 6 * HOUR_NS
                }
                frame => {
                    let opened_ns = self.broker.bar_open(&id, frame, priced_ns);
                    opened_ns.unwrap_or(minute_ns).min(minute_ns)
                }
            };
            asked += 1;
            let asking = self.feed.fetch_history(&id, "1m", from_ns, now_ns);
            let Ok(Ok(history)) = tokio::time::timeout(VOLUME_TIMEOUT, asking).await else {
                // The venue is slow, down, or was asked too often. Leave it alone for a while.
                let later_ns = self.clock.now_ns() + MINUTE_NS;
                for (due_ns, _) in self.volume_due.values_mut() {
                    *due_ns = later_ns.max(*due_ns);
                }
                break;
            };
            let mut minutes = history.bars;
            minutes.sort_by_key(|bar| bar.open_ts_ns);
            minutes.retain(|bar| {
                bar.open_ts_ns % MINUTE_NS == 0
                    && bar.close_ts_ns - bar.open_ts_ns < MINUTE_NS
                    && bar.close_ts_ns + VOLUME_SETTLED_NS <= now_ns
            });
            if !minutes.is_empty() {
                self.broker.count_volume(minutes, now_ns)?;
                self.report_executions();
            }
        }
        if look_back {
            self.catch_up().await?;
        }
        Ok(())
    }

    /// Follow every instrument that is held, ordered or traded while its market is open.
    fn follow_quotes(&mut self) -> Result<()> {
        let now_ns = self.clock.now_ns();
        let mut ids = paper::priced_instruments(&self.broker.paper)?;
        ids.extend(self.settings.symbols.iter().cloned());
        ids.retain(|id| {
            let session = self.session(id);
            let (holidays, open_override) = (&self.settings.holidays, &self.broker.holiday_open);
            // A minute early, so that the first price is not missed.
            ensure_supported(id).is_ok()
                && (session.contains_for(id, now_ns, holidays, open_override)
                    || session.contains_for(id, now_ns + MINUTE_NS, holidays, open_override))
        });
        if self.quotes.as_ref().is_none_or(|q| q.ids != ids) {
            self.quotes = None;
            if !ids.is_empty() {
                let list: Vec<_> = ids.iter().cloned().collect();
                let config = self.settings.live.clone();
                let (feed, events) = LiveFeed::start(&list, Arc::clone(&self.feed), config);
                self.quotes = Some(Quotes { ids, feed, events });
            }
        }
        let Some(quotes) = &self.quotes else {
            return Ok(());
        };
        let mut notes: Vec<_> = quotes
            .feed
            .take_warnings()
            .into_iter()
            .map(|w| format!("warning: {w}"))
            .collect();
        for state in quotes.feed.states() {
            match state.error {
                Some(e) if self.without_quotes.insert(state.instrument.clone()) => {
                    notes.push(format!("warning: no quotes for {}: {e}", state.instrument));
                }
                None if self.without_quotes.remove(&state.instrument) => {
                    notes.push(format!("quotes for {} are back", state.instrument));
                }
                _ => {}
            }
        }
        for note in notes {
            self.note(note);
        }
        Ok(())
    }

    /// Time until the next bar can be asked for.
    fn wait_ns(&self) -> i64 {
        let now_ns = self.clock.now_ns();
        let mut until = now_ns + MAX_SLEEP_NS;
        if self.settings.frame.is_intraday() {
            let minute = (now_ns - 3 * SECOND_NS).div_euclid(MINUTE_NS) + 1;
            until = until.min(minute * MINUTE_NS + 3 * SECOND_NS);
        }
        for track in self.tracks.iter().filter(|t| t.next_try_ns > now_ns) {
            until = until.min(track.next_try_ns);
        }
        // One that waits for the look for splits is not counted before that.
        let blocked = |id: &InstrumentId| self.split_retry.contains_key(id);
        for (_, (due_ns, _)) in self.volume_due.iter().filter(|(id, _)| !blocked(id)) {
            until = until.min(*due_ns);
        }
        (until - now_ns).max(SECOND_NS / 20)
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
