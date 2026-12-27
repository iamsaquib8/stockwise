//! What `stockwise run` says about itself, so that the MCP server can show it. Each running strategy
//! keeps one owner-only file in the `runs` folder beside the paper ledger, and removes it when it
//! stops.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use stockwise_types::private_fs;
use stockwise_venues::history::now_ns;

/// How often a run says that it is alive.
const BEAT: Duration = Duration::from_secs(10);
const SECOND_NS: i64 = 1_000_000_000;
/// After this long without a sign of life a run is shown as not answering.
const SILENT_NS: i64 = 45 * SECOND_NS;
/// After this long its file is removed: the program or the computer crashed.
const FORGET_NS: i64 = 24 * 3600 * SECOND_NS;
const MAX_TEXT: usize = 500;
const MAX_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Status {
    strategy: String,
    symbols: Vec<String>,
    resolution: String,
    started_ns: i64,
    alive_ns: i64,
    last_decision: Option<String>,
    last_order: Option<String>,
    last_warning: Option<String>,
}

/// Where the runs that use the ledger at `paper_db` keep their files.
#[must_use]
pub fn dir_beside(paper_db: &Path) -> PathBuf {
    paper_db.with_file_name("runs")
}

struct Inner {
    path: PathBuf,
    /// `None` once the run has stopped, so that a beat in progress cannot write the file again.
    status: Mutex<Option<Status>>,
}

impl Inner {
    fn change(&self, change: impl FnOnce(&mut Status)) {
        let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(status) = status.as_mut() else {
            return;
        };
        change(status);
        status.alive_ns = now_ns();
        // The run matters more than its file: a full disk must not stop it.
        let _ = save(&self.path, status);
    }
}

/// Readers never see half a file.
fn save(path: &Path, status: &Status) -> io::Result<()> {
    let draft = path.with_extension("new");
    private_fs::write(&draft, &serde_json::to_vec(status)?)?;
    std::fs::rename(&draft, path)
}

fn short(text: &str) -> Option<String> {
    Some(text.chars().take(MAX_TEXT).collect())
}

/// The file of one running strategy. Dropping it removes the file.
pub struct RunFile {
    inner: Arc<Inner>,
    beat: tokio::task::JoinHandle<()>,
}

impl RunFile {
    /// Write the file and keep it fresh. Must be called inside a Tokio runtime.
    pub fn start(
        dir: &Path,
        strategy: &str,
        symbols: Vec<String>,
        resolution: &str,
    ) -> io::Result<Self> {
        private_fs::create_dir_all(dir)?;
        let started_ns = now_ns();
        let status = Status {
            strategy: strategy.chars().take(MAX_TEXT).collect(),
            symbols,
            resolution: resolution.into(),
            started_ns,
            alive_ns: started_ns,
            last_decision: None,
            last_order: None,
            last_warning: None,
        };
        let path = dir.join(format!("{started_ns}-{}.json", std::process::id()));
        save(&path, &status)?;
        let inner = Arc::new(Inner {
            path,
            status: Mutex::new(Some(status)),
        });
        let beating = Arc::clone(&inner);
        let beat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(BEAT).await;
                beating.change(|_| {});
            }
        });
        Ok(Self { inner, beat })
    }

    /// What the strategy decided on its last bar.
    pub fn decision(&self, text: &str) {
        self.inner.change(|s| s.last_decision = short(text));
    }

    /// The last thing that happened to an order.
    pub fn order(&self, text: &str) {
        self.inner.change(|s| s.last_order = short(text));
    }

    /// The last thing the user was warned of.
    pub fn warning(&self, text: &str) {
        self.inner.change(|s| s.last_warning = short(text));
    }
}

impl Drop for RunFile {
    fn drop(&mut self) {
        self.beat.abort();
        let status = &self.inner.status;
        *status.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = std::fs::remove_file(&self.inner.path);
    }
}

fn read(path: &Path) -> Option<Status> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Every running strategy, the oldest first. It changes only when something happened, not with
/// every sign of life.
pub(crate) fn list(dir: &Path) -> Value {
    let now = now_ns();
    let mut found: Vec<Status> = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(status) = read(&path) else {
            continue;
        };
        if now - status.alive_ns > FORGET_NS {
            let _ = std::fs::remove_file(&path);
        } else {
            found.push(status);
        }
    }
    found.sort_by_key(|s| s.started_ns);
    let time = |ns: i64| {
        let secs = ns / SECOND_NS;
        let of_day = secs.rem_euclid(86_400);
        let day = stockwise_venues::history::day_of(ns);
        let (h, m, s) = (of_day / 3_600, of_day / 60 % 60, of_day % 60);
        format!("{day}T{h:02}:{m:02}:{s:02}Z")
    };
    let runs: Vec<Value> = found
        .iter()
        .map(|s| {
            let silent = now - s.alive_ns > SILENT_NS;
            json!({
                "strategy": s.strategy,
                "symbols": s.symbols,
                "resolution": s.resolution,
                "account": "paper",
                "started_at": time(s.started_ns),
                "state": if silent { "not answering" } else { "running" },
                "last_seen_at": silent.then(|| time(s.alive_ns)),
                "last_decision": s.last_decision,
                "last_order": s.last_order,
                "last_warning": s.last_warning,
            })
        })
        .collect();
    json!({ "count": runs.len(), "runs": runs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_run_is_listed_while_it_lives_and_marked_when_it_goes_silent() {
        let dir = std::env::temp_dir().join(format!("stockwise-runs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(list(&dir)["count"], 0);

        let run = RunFile::start(&dir, "sma-cross", vec!["AUTO:AAPL".into()], "1d").unwrap();
        run.decision("no signal");
        let first = list(&dir);
        assert_eq!(first["runs"][0]["state"], "running");
        assert_eq!(first["runs"][0]["last_decision"], "no signal");
        run.inner.change(|_| {});
        assert_eq!(list(&dir), first, "a sign of life is not news");

        let path = run.inner.path.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let mut status = read(&path).unwrap();
        status.alive_ns -= 60 * SECOND_NS;
        save(&path, &status).unwrap();
        assert_eq!(list(&dir)["runs"][0]["state"], "not answering");

        std::fs::write(dir.join("junk.json"), "{").unwrap();
        assert_eq!(list(&dir)["count"], 1);
        status.alive_ns -= FORGET_NS;
        save(&path, &status).unwrap();
        assert_eq!(list(&dir)["count"], 0);
        assert!(!path.exists());

        run.warning("back");
        assert_eq!(list(&dir)["count"], 1);
        drop(run);
        assert_eq!(list(&dir)["count"], 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_sign_of_life_in_progress_does_not_bring_a_stopped_run_back() {
        let dir = std::env::temp_dir().join(format!("stockwise-stopped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run = RunFile::start(&dir, "sma-cross", vec!["AUTO:AAPL".into()], "1d").unwrap();
        // The beat has woken up on another thread, and the run stops before it writes.
        let beating = Arc::clone(&run.inner);
        drop(run);
        beating.change(|_| {});
        assert_eq!(list(&dir)["count"], 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
