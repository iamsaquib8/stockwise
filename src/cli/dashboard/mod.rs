//! `stockwise dashboard`: a private, read-only page about the holdings in `stockwise.toml`.

mod facts;
mod limits;
mod page;
mod server;

pub(super) use server::open_file;

use super::broker::{self, Held};
use super::config::WorkspaceConfig;
use super::error::bail_invalid;
use super::statusbar::{self, Row};
use super::{OutputFormat, account, holdings, last_test, load_config, paper};
use anyhow::Result;
use facts::{Sources, View, view, wanted};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use stockwise_engine::insights::{Insight, Kind};
use stockwise_types::InstrumentId;
use tokio::sync::Mutex;

pub(super) const DEFAULT_PORT: u16 = 8788;
/// Prices younger than this are not asked for again, whoever asks.
const FRESH_SECS: i64 = 5;
/// The broker is asked for the holdings at most this often.
const HELD_SECS: i64 = 60;

type Fetched = Pin<Box<dyn Future<Output = Result<Vec<Row>>> + Send>>;
type Fetch = Arc<dyn Fn(WorkspaceConfig, Vec<InstrumentId>, i64) -> Fetched + Send + Sync>;
type Reading = Pin<Box<dyn Future<Output = Option<Held>> + Send>>;
type Read = Arc<dyn Fn(WorkspaceConfig, i64) -> Reading + Send + Sync>;
/// Asks whether imported shares were split, for the settings at this path.
type Look = Arc<dyn Fn(Option<PathBuf>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
type Saved = Arc<dyn Fn(&[InstrumentId]) -> Vec<Row> + Send + Sync>;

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
            loading,
            now: (self.now)(),
        });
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
mod tests;
