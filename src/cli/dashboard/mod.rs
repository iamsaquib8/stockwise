//! `stockwise dashboard`: a private, read-only page about the holdings in `stockwise.toml`.

mod facts;
mod page;
mod server;

use super::config::WorkspaceConfig;
use super::error::bail_invalid;
use super::statusbar::{self, Row};
use super::{OutputFormat, last_test, load_config, paper};
use anyhow::{Context, Result};
use facts::{Sources, View, view, wanted};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use stockwise_types::{InstrumentId, private_fs};
use stockwise_venues::KeylessRouter;
use tokio::sync::Mutex;

pub(super) const DEFAULT_PORT: u16 = 8788;
/// Prices younger than this are not asked for again, whoever asks.
const FRESH_SECS: i64 = 5;

type Fetched = Pin<Box<dyn Future<Output = Result<Vec<Row>>> + Send>>;
type Fetch = Arc<dyn Fn(Vec<InstrumentId>, i64) -> Fetched + Send + Sync>;
type Saved = Arc<dyn Fn(&[InstrumentId]) -> Vec<Row> + Send + Sync>;

/// Everything behind the page. It holds the last settings that could be read.
struct App {
    config: Option<PathBuf>,
    fetch: Fetch,
    saved: Saved,
    /// Where `backtest` keeps its latest result.
    last_test: PathBuf,
    now: fn() -> i64,
    last: Mutex<Last>,
}

struct Last {
    cfg: WorkspaceConfig,
    config_error: Option<String>,
    ids: Vec<InstrumentId>,
    rows: Vec<Row>,
    asked_at: Option<i64>,
}

impl App {
    fn new(config: Option<PathBuf>, cfg: WorkspaceConfig) -> Self {
        Self {
            config,
            fetch: Arc::new(|ids, now| {
                Box::pin(async move {
                    let router =
                        || KeylessRouter::new().context("failed to initialize keyless feed router");
                    let path = statusbar::cache_path(&ids);
                    Ok(statusbar::load_quietly(router, &ids, &path, now).await?.0)
                })
            }),
            saved: Arc::new(|ids| statusbar::saved(&statusbar::cache_path(ids))),
            last_test: last_test::path(),
            now: || chrono::Utc::now().timestamp(),
            last: Mutex::new(Last {
                cfg,
                config_error: None,
                ids: Vec::new(),
                rows: Vec::new(),
                asked_at: None,
            }),
        }
    }

    /// From files alone, so that the first page never waits for the network.
    async fn at_once(&self) -> View {
        let mut last = self.last.lock().await;
        self.reload(&mut last);
        let loading = last.asked_at.is_none();
        self.view(&last, loading)
    }

    /// With current prices. Callers wait for one another, so many tabs ask once.
    async fn current(&self) -> View {
        let mut last = self.last.lock().await;
        self.reload(&mut last);
        let now = (self.now)();
        let fresh = last
            .asked_at
            .is_some_and(|t| (0..FRESH_SECS).contains(&(now - t)));
        if !fresh {
            match (self.fetch)(last.ids.clone(), now).await {
                Ok(rows) => last.rows = rows,
                // Nothing answered: the numbers stay, marked as old.
                Err(_) => last.rows.iter_mut().for_each(|r| r.stale = true),
            }
            last.asked_at = Some(now);
        }
        self.view(&last, false)
    }

    /// Read the settings again. New holdings start from the saved prices.
    fn reload(&self, last: &mut Last) {
        match load_config(self.config.as_deref()) {
            Ok(cfg) => {
                last.cfg = cfg;
                last.config_error = None;
            }
            Err(err) => last.config_error = Some(format!("{err:#}")),
        }
        let ids = wanted(&last.cfg);
        if ids != last.ids {
            last.rows = (self.saved)(&ids);
            last.ids = ids;
            last.asked_at = None;
        }
    }

    fn view(&self, last: &Last, loading: bool) -> View {
        view(&Sources {
            cfg: &last.cfg,
            config_error: last.config_error.clone(),
            rows: &last.rows,
            test: last_test::read(&self.last_test),
            loading,
            now: (self.now)(),
        })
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
    let folder = paper::db_path();
    let folder = folder.parent().unwrap_or(Path::new("."));
    private_fs::create_dir_all(folder)
        .with_context(|| format!("failed to create {}", folder.display()))?;
    let key = server::load_key(&folder.join("dashboard.key"))?;
    let listener = server::listen(port).await?;
    let url = format!("http://127.0.0.1:{port}/k/{key}/");
    println!("Dashboard: {url}");
    println!("It only reads, and only this computer can open it. Press Ctrl+C to stop.");
    if open {
        let door = folder.join("dashboard-open.html");
        if let Err(err) = server::open_browser(&door, &url) {
            eprintln!("warning: could not open the browser ({err}). Open the address above.");
        }
    }
    server::serve(listener, Arc::new(app), key, port).await
}

#[cfg(test)]
mod tests;
