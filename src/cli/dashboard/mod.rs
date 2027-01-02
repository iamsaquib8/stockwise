//! `stockwise dashboard`: a private, read-only page about the holdings in `stockwise.toml`.

mod backtests;
mod backtests_page;
mod chart;
mod facts;
mod limits;
mod list;
mod list_page;
mod page;
mod screens;
mod screens_page;
mod server;
mod share;
mod share_page;
mod strategies;
mod strategies_page;

pub(super) use server::open_file;

use super::broker::{self, Held};
use super::config::WorkspaceConfig;
use super::error::bail_invalid;
use super::returns::{self, Report};
use super::statusbar::{self, Row};
use super::{OutputFormat, account, holdings, last_test, load_config, paper, tested};
use anyhow::Result;
use backtests::{Numbers, Opened, Shelf};
use facts::{Sources, View, view, wanted};
use list::{Earned, Later};
use rust_decimal::Decimal;
use share::{Asked, Past, Story};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use stockwise_engine::insights::{Insight, Kind, price, units};
use stockwise_engine::{PriceList, Proposal, TestLog};
use stockwise_types::{Currency, InstrumentId};
use stockwise_venues::{History, KeylessRouter, MarketFeed, VenueError, YahooFeed};
use strategies::{Desk, Studied};
use tokio::sync::Mutex;

pub(super) const DEFAULT_PORT: u16 = 8788;
/// Prices younger than this are not asked for again, whoever asks.
const FRESH_SECS: i64 = 5;
/// Older prices, and what the trades earned, are asked for again after this long, and sooner when there was no answer.
const PAST_SECS: i64 = 3_600;
const PAST_RETRY_SECS: i64 = 60;
const NS_PER_SEC: i64 = 1_000_000_000;
/// How long the price source may take for the older prices of a share, and for those of all traded shares.
const PAST_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);
const EARNED_PATIENCE: std::time::Duration = std::time::Duration::from_secs(300);
/// The files of `run` are read again after this long. There is one for each start.
const DESK_SECS: i64 = 20;
/// The broker is asked for the holdings at most this often.
const HELD_SECS: i64 = 60;

type Fetched = Pin<Box<dyn Future<Output = Result<Vec<Row>>> + Send>>;
type Fetch = Arc<dyn Fn(WorkspaceConfig, Vec<InstrumentId>, i64) -> Fetched + Send + Sync>;
type Reading = Pin<Box<dyn Future<Output = Option<Held>> + Send>>;
type Read = Arc<dyn Fn(WorkspaceConfig, i64) -> Reading + Send + Sync>;
/// Asks whether imported shares were split, for the settings at this path.
type Look = Arc<dyn Fn(Option<PathBuf>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
type AskingPast = Pin<Box<dyn Future<Output = Result<History>> + Send>>;
/// Asks for the older daily prices of a share, up to this time in Unix seconds.
type AskPast = Arc<dyn Fn(InstrumentId, i64) -> AskingPast + Send + Sync>;
type AskingEarned = Pin<Box<dyn Future<Output = Result<Report>> + Send>>;
/// Works out what the trades in this folder earned, with the price list of the settings.
type AskEarned = Arc<dyn Fn(PathBuf, PriceList, i64) -> AskingEarned + Send + Sync>;
type Studying = Pin<Box<dyn Future<Output = Result<Studied>> + Send>>;
/// Works out the strategies of the paper account at the first path, with the prices saved at the second one.
type Study = Arc<dyn Fn(WorkspaceConfig, PathBuf, PathBuf, i64) -> Studying + Send + Sync>;
/// The paper strategies, or why they cannot be read.
type ReadDesk = Arc<Result<Desk, String>>;
type Saved = Arc<dyn Fn(&[InstrumentId]) -> Vec<Row> + Send + Sync>;

#[derive(Default)]
struct Pasts {
    next_turn: u64,
    entries: BTreeMap<InstrumentId, Answer<History>>,
}

/// Everything behind the page. It holds the last settings that could be read.
struct App {
    config: Option<PathBuf>,
    fetch: Fetch,
    /// Reads what the broker holds, if the settings say so.
    read: Read,
    look: Look,
    saved: Saved,
    /// Where `backtest` keeps its latest result.
    last_test: PathBuf,
    /// The list of all backtests, with their curves beside it.
    tested: TestLog,
    paper: PathBuf,
    /// Where daily prices are saved. Only read, and not made when it is not there.
    vault: PathBuf,
    signals: PathBuf,
    screens_db: PathBuf,
    /// Folder with imported trades, or why it cannot be found.
    trades: Result<PathBuf, String>,
    past: AskPast,
    /// What the price source said of the past of a share. Only here and never on disk.
    pasts: Mutex<Pasts>,
    earn: AskEarned,
    earned: Mutex<Answer<Report>>,
    study: Study,
    /// With the state of the account that the newest request was for.
    studied: Mutex<(Answer<Studied>, String)>,
    /// The paper strategies, and when they were read.
    desk: Mutex<Option<(i64, ReadDesk)>>,
    /// The paper strategies in the order in which this run first saw them. Addresses have the number, never the name.
    strategies: std::sync::Mutex<Vec<String>>,
    /// The shares in the order in which this run first saw them. Addresses have the number, never the name.
    numbers: std::sync::Mutex<Vec<InstrumentId>>,
    /// The same for the saved backtests.
    tests: Arc<std::sync::Mutex<Numbers>>,
    now: fn() -> i64,
    /// Never held while the network is asked.
    last: Mutex<Last>,
    /// Held while the network is asked, so that many tabs ask once.
    asking: Mutex<()>,
}

struct Last {
    cfg: WorkspaceConfig,
    config_error: Option<String>,
    /// What there is to say about splits of the holdings.
    splits: Vec<String>,
    ids: Vec<InstrumentId>,
    rows: Vec<Row>,
    asked_at: Option<i64>,
    /// What the broker holds, only here and never on disk, and when it was asked.
    held: Option<Held>,
    held_at: Option<i64>,
}

impl App {
    fn new(config: Option<PathBuf>, cfg: WorkspaceConfig) -> Self {
        Self {
            config,
            read: Arc::new(|cfg, now| Box::pin(async move { broker::holdings(&cfg, now).await })),
            fetch: Arc::new(|cfg, ids, now| {
                Box::pin(async move {
                    let router = || broker::router(&cfg);
                    let path = statusbar::cache_path(&ids);
                    Ok(statusbar::load_quietly(router, &ids, &path, now).await?.0)
                })
            }),
            look: Arc::new(|config| {
                Box::pin(async move {
                    // Reading the answers again says what is wrong.
                    if let Ok(cfg) = load_config(config.as_deref()) {
                        let _ = holdings::imported(&cfg, true).await;
                    }
                })
            }),
            saved: Arc::new(|ids| statusbar::saved(&statusbar::cache_path(ids))),
            last_test: last_test::path(),
            tested: tested::log(),
            paper: paper::db_path(),
            vault: stockwise_vault::Vault::default_dir(),
            signals: super::signals::log_path(),
            screens_db: super::screens::log_path(),
            trades: holdings::folder().map_err(|err| format!("{err:#}")),
            past: Arc::new(|id, now| {
                Box::pin(async move {
                    let feed = KeylessRouter::new()?;
                    let days = i64::from(share::YEARS) * 366 + share::LEAD_DAYS;
                    let (from, to) = (now - days * 86_400, now);
                    let ask = feed.fetch_history(&id, "1d", from * NS_PER_SEC, to * NS_PER_SEC);
                    Ok(tokio::time::timeout(PAST_PATIENCE, ask).await??)
                })
            }),
            pasts: Mutex::new(Pasts::default()),
            earn: Arc::new(|folder, charges, now| {
                Box::pin(async move {
                    let feed = YahooFeed::new()?;
                    let charges = returns::named_price_list(charges);
                    let report = returns::report_daily(&feed, &folder, now * NS_PER_SEC, charges);
                    tokio::time::timeout(EARNED_PATIENCE, report).await?
                })
            }),
            earned: Mutex::new(Answer::default()),
            study: Arc::new(|cfg, account, vault, now| {
                Box::pin(async move {
                    let feed = KeylessRouter::new()?;
                    let now_ns = now * NS_PER_SEC;
                    let study = strategies::study(&feed, &cfg, &account, &vault, now_ns);
                    tokio::time::timeout(EARNED_PATIENCE, study).await?
                })
            }),
            studied: Mutex::default(),
            desk: Mutex::new(None),
            strategies: std::sync::Mutex::new(Vec::new()),
            numbers: std::sync::Mutex::new(Vec::new()),
            tests: Arc::default(),
            now: || chrono::Utc::now().timestamp(),
            last: Mutex::new(Last {
                cfg,
                config_error: None,
                splits: Vec::new(),
                ids: Vec::new(),
                rows: Vec::new(),
                asked_at: None,
                held: None,
                held_at: None,
            }),
            asking: Mutex::new(()),
        }
    }

    /// From what is known already, so that the first page never waits for the network. Prices are
    /// asked for behind it: the script fetches them next, and without one a reload shows them.
    async fn at_once(self: Arc<Self>) -> View {
        let view = {
            let mut last = self.last.lock().await;
            let looked = last.asked_at.is_some();
            self.reload(&mut last, looked);
            self.view(&last, last.asked_at.is_none())
        };
        tokio::spawn(async move { self.refresh().await });
        view
    }

    /// Whether this run gave `number` to a share, which may be gone since.
    fn knows(&self, number: usize) -> bool {
        let numbers = self.numbers.lock().unwrap_or_else(|e| e.into_inner());
        (1..=numbers.len()).contains(&number)
    }

    async fn saved_screens(&self) -> screens::SavedScreens {
        let path = self.screens_db.clone();
        match tokio::task::spawn_blocking(move || screens::load(&path)).await {
            Ok(loaded) => loaded,
            Err(err) => screens::SavedScreens::Error(err.to_string()),
        }
    }

    /// The saved backtests with those that are `opened`, or why they cannot be read, and whether this run gave all of
    /// their numbers.
    async fn saved_tests(&self, opened: Opened) -> (Result<Shelf, String>, bool) {
        let (log, numbers) = (self.tested.clone(), Arc::clone(&self.tests));
        let read = tokio::task::spawn_blocking(move || {
            let mut numbers = numbers.lock().unwrap_or_else(|e| e.into_inner());
            let shelf = backtests::read(&log, &mut numbers, opened);
            let asked = [opened.first, opened.second];
            let known = asked.iter().flatten().all(|number| numbers.knows(*number));
            (shelf.map_err(|err| err.to_string()), known)
        });
        let read = read.await;
        read.unwrap_or_else(|err| (Err(err.to_string()), false))
    }

    /// Whether `backtest` adds new tests to the list.
    async fn saves_tests(&self) -> bool {
        self.last.lock().await.cfg.test_log
    }

    /// The page of a share in `view`, from what is known. What is not known yet is asked for behind it.
    async fn story(self: &Arc<Self>, asked: Asked, view: &View) -> Option<Story> {
        let id = view
            .shares
            .iter()
            .find(|s| s.number == asked.number)?
            .id
            .clone();
        let now = (self.now)();
        let (past, past_error) = {
            let mut pasts = self.pasts.lock().await;
            let known = pasts.entries.get(&id);
            let due = known.is_none_or(|entry| entry.is_due(now, PAST_PATIENCE));
            let (past, past_error) = known
                .map(|entry| (entry.known.clone(), entry.refresh_error.clone()))
                .unwrap_or_default();
            if due {
                pasts.next_turn += 1;
                let turn = pasts.next_turn;
                let entry = pasts.entries.entry(id.clone()).or_default();
                entry.start(now, turn);
                let (app, id) = (Arc::clone(self), id.clone());
                tokio::spawn(async move { app.ask_past(id, now, turn).await });
            }
            (past, past_error)
        };
        let (vault, signals, trades, paper) = (
            self.vault.clone(),
            self.signals.clone(),
            self.trades.clone(),
            self.paper.clone(),
        );
        let needs_saved = !matches!(&past, Past::Known(past) if !past.bars.is_empty());
        let share = id.clone();
        let from = tokio::task::spawn_blocking(move || share::Sources {
            saved: if needs_saved {
                share::saved_bars(&vault, &share)
            } else {
                Ok(Vec::new())
            },
            past,
            past_error,
            trades: trades.and_then(|folder| {
                holdings::chart_trades(&folder).map_err(|err| format!("{err:#}"))
            }),
            signals: share::saved_signals(&signals),
            notes: share::saved_notes(&paper),
        });
        let today = super::exchange_time::local_date(&id, now.saturating_mul(NS_PER_SEC));
        share::story(asked, &view.shares, from.await.ok()?, today)
    }

    async fn ask_past(&self, id: InstrumentId, now: i64, turn: u64) {
        let answer = (self.past)(id.clone(), now).await;
        let mut pasts = self.pasts.lock().await;
        pasts
            .entries
            .entry(id)
            .or_default()
            .settle(answer, now, turn);
    }

    /// What the imported trades earned, from what is known. It is worked out behind the page, like older prices.
    async fn earned(self: &Arc<Self>) -> Earned {
        let folder = match &self.trades {
            Ok(folder) => folder.clone(),
            Err(why) => return Earned::Later(Later::Failed(why.clone())),
        };
        // A damaged file is told by the report.
        if holdings::saved_trades(&folder).is_ok_and(|all| all.is_empty()) {
            return Earned::NoTrades;
        }
        let now = (self.now)();
        let mut earned = self.earned.lock().await;
        let told = match (&earned.known, &earned.refresh_error) {
            (Later::Known(report), Some(why)) => Earned::Older(Arc::clone(report), why.clone()),
            (known, _) => Earned::Later(known.clone()),
        };
        if earned.is_due(now, EARNED_PATIENCE) {
            let turn = earned.latest_turn + 1;
            earned.start(now, turn);
            let app = Arc::clone(self);
            tokio::spawn(async move {
                let charges = app.last.lock().await.cfg.charges;
                let answer = (app.earn)(folder, charges, now).await;
                app.earned.lock().await.settle(answer, now, turn);
            });
        }
        told
    }

    /// The paper strategies as they are on the disk, or why they cannot be read.
    async fn desk(&self) -> ReadDesk {
        let now = (self.now)();
        let mut kept = self.desk.lock().await;
        if let Some((at, desk)) = &*kept
            && (0..DESK_SECS).contains(&(now - at))
        {
            return Arc::clone(desk);
        }
        let account = self.paper.clone();
        let read = move || strategies::desk(&account, now.saturating_mul(NS_PER_SEC));
        let read = tokio::task::spawn_blocking(read).await;
        let mut desk = read.map_or_else(
            |err| Err(err.to_string()),
            |read| read.map_err(|err| format!("{err:#}")),
        );
        if let Ok(desk) = &mut desk {
            let mut names = self.strategies.lock().unwrap_or_else(|e| e.into_inner());
            for one in &mut desk.strategies {
                let at = names.iter().position(|name| *name == one.name);
                one.number = 1 + at.unwrap_or_else(|| {
                    names.push(one.name.clone());
                    names.len() - 1
                });
            }
        }
        let desk = Arc::new(desk);
        *kept = Some((now, Arc::clone(&desk)));
        desk
    }

    fn today(&self) -> chrono::NaiveDate {
        let now = chrono::DateTime::from_timestamp((self.now)(), 0);
        now.unwrap_or_default().date_naive()
    }

    /// Whether this run gave `number` to a strategy, which may be gone since.
    fn knows_strategy(&self, number: usize) -> bool {
        let names = self.strategies.lock().unwrap_or_else(|e| e.into_inner());
        (1..=names.len()).contains(&number)
    }

    /// What the strategies of `desk` did, from what is known, and why it is from before. It is worked out behind the
    /// page, again after an hour and after each start and trade.
    async fn studied(
        self: &Arc<Self>,
        desk: &Result<Desk, String>,
    ) -> (Later<Studied>, Option<String>) {
        let state = match desk {
            Ok(desk) if !desk.strategies.is_empty() => desk.state(),
            _ => return (Later::Failed("there is no strategy".into()), None),
        };
        let now = (self.now)();
        let mut studied = self.studied.lock().await;
        let (answer, of) = &mut *studied;
        let told = (answer.known.clone(), answer.refresh_error.clone());
        let changed = *of != state && !(0..PAST_RETRY_SECS).contains(&(now - answer.asked_at));
        if changed || answer.is_due(now, EARNED_PATIENCE) {
            let turn = answer.latest_turn + 1;
            answer.start(now, turn);
            *of = state;
            let app = Arc::clone(self);
            tokio::spawn(async move {
                let cfg = app.last.lock().await.cfg.clone();
                let (account, vault) = (app.paper.clone(), app.vault.clone());
                let found = (app.study)(cfg, account, vault, now).await;
                app.studied.lock().await.0.settle(found, now, turn);
            });
        }
        told
    }

    /// With current prices.
    async fn current(&self) -> View {
        self.refresh().await;
        let last = self.last.lock().await;
        self.view(&last, false)
    }

    async fn refresh(&self) {
        let _asking = self.asking.lock().await;
        (self.look)(self.config.clone()).await;
        let now = (self.now)();
        let (ids, cfg, read) = {
            let mut last = self.last.lock().await;
            self.reload(&mut last, true);
            let fresh = |t| (0..FRESH_SECS).contains(&(now - t));
            if last.asked_at.is_some_and(fresh) {
                return;
            }
            let known = |t| (0..HELD_SECS).contains(&(now - t));
            let read = last.cfg.broker_holdings && !last.held_at.is_some_and(known);
            (last.ids.clone(), last.cfg.clone(), read)
        };
        let held = async {
            match read {
                true => Some((self.read)(cfg.clone(), now).await),
                false => None,
            }
        };
        let (answer, held) = tokio::join!((self.fetch)(cfg.clone(), ids.clone(), now), held);
        let mut last = self.last.lock().await;
        if let Some(held) = held.filter(|_| last.cfg.broker_holdings) {
            last.held = held;
            last.held_at = Some(now);
        }
        // The settings changed meanwhile: these prices are for the old holdings.
        if last.ids != ids {
            return;
        }
        match answer {
            Ok(rows) => last.rows = rows,
            // Nothing answered: the numbers stay, marked as old.
            Err(_) => last.rows.iter_mut().for_each(|r| r.stale = true),
        }
        last.asked_at = Some(now);
    }

    /// Read the settings again. Holdings start from the newest price known for them.
    /// `looked` says whether somebody has asked for splits yet: before that, what is not known says nothing.
    fn reload(&self, last: &mut Last, looked: bool) {
        match load_config(self.config.as_deref()).and_then(|cfg| holdings::imported_so_far(&cfg)) {
            Ok(shown) => {
                last.splits = if looked {
                    shown.changes(None)
                } else {
                    shown.splits
                };
                last.cfg = shown.cfg;
                last.config_error = None;
            }
            Err(err) => last.config_error = Some(format!("{err:#}")),
        }
        if !last.cfg.broker_holdings {
            (last.held, last.held_at) = (None, None);
        }
        let ids = wanted(&last.cfg, limits::wanted(&self.paper));
        if ids != last.ids {
            let mut known = std::mem::take(&mut last.rows);
            known.extend((self.saved)(&ids));
            last.rows = ids
                .iter()
                .filter_map(|id| {
                    let id = id.to_string();
                    let own = known.iter().filter(|r| r.id == id && r.last.is_some());
                    own.max_by_key(|r| r.fetched_at).cloned()
                })
                .collect();
            last.ids = ids;
            last.asked_at = None;
        }
    }

    fn view(&self, last: &Last, loading: bool) -> View {
        let mut view = view(&Sources {
            cfg: &last.cfg,
            config_error: last.config_error.clone(),
            rows: &last.rows,
            held: last.held.as_ref(),
            test: last_test::read(&self.last_test),
            paper: limits::account(&self.paper, &last.cfg, &last.rows, (self.now)()),
            also: limits::wanted(&self.paper),
            loading,
            vault: Some(&self.vault),
            holdings_dir: self.trades.as_deref().ok(),
            now: (self.now)(),
        });
        let mut numbers = self.numbers.lock().unwrap_or_else(|e| e.into_inner());
        for share in &mut view.shares {
            let at = numbers.iter().position(|id| *id == share.id);
            share.number = 1 + at.unwrap_or_else(|| {
                numbers.push(share.id.clone());
                numbers.len() - 1
            });
        }
        drop(numbers);
        view.account = account::label();
        if let Some(own) = &view.account {
            let all = account::all().unwrap_or_default();
            let ids = all.iter().map(|a| a.id().to_string());
            view.other_accounts = ids.filter(|id| id != own).collect();
        }
        view.attention
            .extend(last.splits.iter().map(|said| Insight {
                id: format!("split:{}", said.split(':').next().unwrap_or_default()),
                kind: Kind::Look,
                fact: "The number of some shares changed, or can have changed.".into(),
                compare: String::new(),
                age: String::new(),
                detail: said.clone(),
            }));
        let queue_path = stockwise_engine::proposal_queue::path_beside(&self.paper);
        if let Ok(Some(queue)) = stockwise_engine::ProposalQueue::open_read_only(&queue_path) {
            let now_ns = (self.now)().saturating_mul(NS_PER_SEC);
            if let Ok(pending) =
                queue.list_read_only(Some(stockwise_engine::ProposalStatus::Pending), now_ns)
            {
                view.attention.extend(pending.iter().map(proposal));
            }
        }
        #[cfg(feature = "personal")]
        if let Ok(folder) = &self.trades {
            let today = holdings::trades::india((self.now)().saturating_mul(NS_PER_SEC));
            if let Some(note) = holdings::tax::fy_close_note(folder, today) {
                view.source_notes.push(note);
            }
        }
        view
    }
}

/// An order that waits for the user. Only the market price has its currency behind it: [`page::told`] marks the other
/// numbers, so that the reader can hide them. The break-even is one of them, because it tells the charges.
fn proposal(p: &Proposal) -> Insight {
    let code = p.currency.code();
    let amount = |amount| price(amount, p.currency);
    let c = &p.charges;
    Insight {
        id: format!("proposal:{}", p.id),
        kind: Kind::Look,
        fact: format!(
            "Pending proposal {}: {} {} of {} @ {} {code} ({})",
            p.id,
            p.side_str(),
            units(p.qty, p.instrument.is_crypto_pair()),
            p.instrument,
            p.reference_price,
            p.strategy,
        ),
        compare: p
            .breakeven_price
            .map_or_else(String::new, |b| format!("break-even {}", amount(b))),
        age: String::new(),
        detail: format!(
            "{} fees {} (brokerage {}, stt {}, exchange {}, sebi {}, gst {}, stamp {}, dp {}) | risk: {} | review with `stockwise order queue list`",
            p.cost_model,
            amount(p.fees),
            amount(c.brokerage),
            amount(c.stt),
            amount(c.exchange),
            amount(c.sebi),
            amount(c.gst),
            amount(c.stamp),
            amount(c.dp),
            with_currency(&p.risk_verdict.summary(), p.currency),
        ),
    }
}

/// The reason of the risk gate with its bare numbers, which are amounts, written as amounts.
fn with_currency(reason: &str, currency: Currency) -> String {
    let words = reason.split(' ').map(|word| {
        word.parse::<Decimal>().map_or_else(
            |_| word.to_string(),
            |amount| {
                let sign = if amount.is_sign_negative() { "−" } else { "" };
                format!("{sign}{}", price(amount, currency))
            },
        )
    });
    words.collect::<Vec<_>>().join(" ")
}

/// An answer that arrives behind the page, and the requests for it.
struct Answer<T> {
    asked_at: i64,
    /// The newest request. 0 when nothing was asked.
    latest_turn: u64,
    /// The newest request that was answered.
    answered_turn: u64,
    known: Later<T>,
    /// Why the latest refresh of what is known failed.
    refresh_error: Option<String>,
}

// By hand, because `T` itself needs no default.
impl<T> Default for Answer<T> {
    fn default() -> Self {
        Self {
            asked_at: 0,
            latest_turn: 0,
            answered_turn: 0,
            known: Later::Asking,
            refresh_error: None,
        }
    }
}

impl<T> Answer<T> {
    /// Whether to ask again. A request that takes longer than `patience` got lost.
    fn is_due(&self, now: i64, patience: std::time::Duration) -> bool {
        let patience = i64::try_from(patience.as_secs()).unwrap_or(PAST_SECS);
        let wait = match self.known {
            Later::Asking => patience.max(PAST_RETRY_SECS),
            Later::Failed(_) => PAST_RETRY_SECS,
            Later::Known(_) => PAST_SECS,
        };
        self.latest_turn == 0 || !(0..wait).contains(&(now - self.asked_at))
    }

    /// What is known stays until there is something newer.
    fn start(&mut self, now: i64, turn: u64) {
        self.asked_at = now;
        self.latest_turn = turn;
    }

    /// Keeps the answer to request `turn`, which was made at `now`.
    fn settle(&mut self, answer: Result<T>, now: i64, turn: u64) {
        // A newer response already landed; do not overwrite it.
        if turn < self.answered_turn {
            return;
        }
        match answer {
            Ok(known) => {
                self.answered_turn = turn;
                self.known = Later::Known(Arc::new(known));
                self.refresh_error = None;
                if turn == self.latest_turn {
                    self.asked_at = now;
                }
            }
            // A newer request is already in flight; do not flash an older failure.
            Err(_) if turn < self.latest_turn => {}
            Err(err) => {
                let reason = match err.downcast_ref() {
                    Some(VenueError::NotFound(_)) => "it does not know this share".into(),
                    _ => format!("{err:#}"),
                };
                self.answered_turn = turn;
                if matches!(self.known, Later::Known(_)) {
                    // An older answer is better than none, and is asked for again sooner.
                    self.refresh_error = Some(reason);
                    self.asked_at = now - PAST_SECS + PAST_RETRY_SECS;
                } else {
                    self.known = Later::Failed(reason);
                    self.asked_at = now;
                }
            }
        }
    }
}

pub(super) async fn run(
    config: Option<&Path>,
    cfg: WorkspaceConfig,
    port: u16,
    open: bool,
    format: OutputFormat,
) -> Result<()> {
    let app = App::new(config.map(Path::to_path_buf), cfg);
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&app.current().await)?);
            return Ok(());
        }
        OutputFormat::Csv => bail_invalid!("`dashboard` has no CSV output; use `--json`"),
        OutputFormat::Human => {}
    }
    let listener = server::listen(port).await?;
    // `--port 0` lets the system choose.
    let port = listener.local_addr()?.port();
    let key = server::new_key()?;
    let url = format!("http://127.0.0.1:{port}/k/{key}/");
    println!("Dashboard: {url}");
    println!("It only reads, and only this computer can open it. Press Ctrl+C to stop.");
    let door = account::shared(&format!("dashboard-open-{port}.html"));
    if open {
        match server::open_browser(&door, &url) {
            Ok(()) if cfg!(target_os = "linux") => {
                println!("If the browser shows an error, open the address above.");
            }
            Ok(()) => {}
            Err(err) => {
                eprintln!("warning: could not open the browser ({err:#}). Open the address above.");
            }
        }
    }
    let served = server::serve(listener, Arc::new(app), key, port).await;
    let _ = std::fs::remove_file(&door);
    served
}

#[cfg(test)]
mod made_up;
#[cfg(test)]
mod practice;
#[cfg(test)]
mod tests;
