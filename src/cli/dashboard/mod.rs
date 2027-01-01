//! `stockwise dashboard`: a private, read-only page about the holdings in `stockwise.toml`.

mod facts;
mod limits;
mod page;
mod server;
mod share;
mod share_page;

pub(super) use server::open_file;

use super::broker::{self, Held};
use super::config::WorkspaceConfig;
use super::error::bail_invalid;
use super::statusbar::{self, Row};
use super::{OutputFormat, account, holdings, last_test, load_config, paper};
use anyhow::Result;
use facts::{Sources, View, view, wanted};
use share::{Asked, Past, Story};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use stockwise_engine::insights::{Insight, Kind};
use stockwise_types::InstrumentId;
use stockwise_venues::{History, KeylessRouter, MarketFeed, VenueError};
use tokio::sync::Mutex;

pub(super) const DEFAULT_PORT: u16 = 8788;
/// Prices younger than this are not asked for again, whoever asks.
const FRESH_SECS: i64 = 5;
/// Older prices of a share are asked for again after this long, and sooner when there was no answer.
const PAST_SECS: i64 = 3_600;
const PAST_RETRY_SECS: i64 = 60;
const NS_PER_SEC: i64 = 1_000_000_000;
/// How long the price source may take for the older prices of a share.
const PAST_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);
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
type Saved = Arc<dyn Fn(&[InstrumentId]) -> Vec<Row> + Send + Sync>;

#[derive(Default)]
struct Pasts {
    next_turn: u64,
    entries: BTreeMap<InstrumentId, PastEntry>,
}

#[derive(Clone, Default)]
struct PastEntry {
    asked_at: i64,
    latest_turn: u64,
    answered_turn: u64,
    past: Past,
    /// Why the latest refresh of cached `Past::Known` failed.
    refresh_error: Option<String>,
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
    paper: PathBuf,
    /// Where daily prices are saved. Only read, and not made when it is not there.
    vault: PathBuf,
    signals: PathBuf,
    /// Folder with imported trades, or why it cannot be found.
    trades: Result<PathBuf, String>,
    past: AskPast,
    /// What the price source said of the past of a share. Only here and never on disk.
    pasts: Mutex<Pasts>,
    /// The shares in the order in which this run first saw them. Addresses have the number, never the name.
    numbers: std::sync::Mutex<Vec<InstrumentId>>,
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
            paper: paper::db_path(),
            vault: stockwise_vault::Vault::default_dir(),
            signals: super::signals::log_path(),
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
            numbers: std::sync::Mutex::new(Vec::new()),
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
            let due = known.is_none_or(|entry| {
                let wait = match &entry.past {
                    // Asking ends after `PAST_PATIENCE`. After that the answer got lost.
                    Past::Asking | Past::Failed(_) => PAST_RETRY_SECS,
                    Past::Known(_) => PAST_SECS,
                };
                !(0..wait).contains(&(now - entry.asked_at))
            });
            let (past, past_error) = known
                .map(|entry| (entry.past.clone(), entry.refresh_error.clone()))
                .unwrap_or_default();
            if due {
                pasts.next_turn += 1;
                let turn = pasts.next_turn;
                let entry = pasts.entries.entry(id.clone()).or_default();
                // What is known stays until there is something newer.
                entry.asked_at = now;
                entry.latest_turn = turn;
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
        let entry = pasts.entries.entry(id).or_default();
        // A newer response already landed; do not overwrite it.
        if turn < entry.answered_turn {
            return;
        }
        match answer {
            Ok(history) => {
                entry.answered_turn = turn;
                entry.past = Past::Known(Box::new(history));
                entry.refresh_error = None;
                if turn == entry.latest_turn {
                    entry.asked_at = now;
                }
            }
            Err(err) => {
                // A newer request is already in flight; do not flash an older failure.
                if turn < entry.latest_turn {
                    return;
                }
                let reason = match err.downcast_ref() {
                    Some(VenueError::NotFound(_)) => "it does not know this share".into(),
                    _ => format!("{err:#}"),
                };
                entry.answered_turn = turn;
                match &entry.past {
                    // An older answer is better than none, and is asked for again sooner.
                    Past::Known(_) => {
                        entry.refresh_error = Some(reason);
                        entry.asked_at = now - PAST_SECS + PAST_RETRY_SECS;
                    }
                    _ => {
                        entry.past = Past::Failed(reason);
                        entry.asked_at = now;
                    }
                }
            }
        }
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
        view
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
mod tests;
