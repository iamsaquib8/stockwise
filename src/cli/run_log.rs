//! What each start of `run` leaves behind for `compare`: its settings, the bars it decided on and what
//! became of its orders. One owner-only file per start, one JSON object per line, in the folder
//! `run-history` beside the paper account. The account itself has the fills.

use crate::cli::error::bail_invalid;
use crate::cli::runtime::parse_ids;
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use stockwise_engine::{
    DEFAULT_ORDER_QTY, PortfolioLedger, PriceList, Reason, TomlStrategySpec, resolve_strategy_spec,
};
use stockwise_types::{InstrumentId, Qty, RiskLimits, Side, private_fs};
use stockwise_venues::TimeFrame;
use stockwise_venues::history::now_ns;

/// How often a run notes that it is still on, for one that ends without a word.
const BEAT: Duration = Duration::from_secs(600);

/// Everything needed to test the same thing again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Settings {
    pub(super) started_ns: i64,
    /// The strategy as typed.
    pub(super) strategy: String,
    /// Its name, which its order ids begin with.
    pub(super) name: String,
    /// The text of a strategy file, which can change later. `None` for a built-in strategy.
    pub(super) file: Option<String>,
    /// The effective parameters, to notice a version with other defaults.
    pub(super) params: String,
    pub(super) size: Option<String>,
    pub(super) symbols: Vec<String>,
    pub(super) resolution: String,
    pub(super) risk: RiskLimits,
    /// It was a start of `run --once`, which decides on the day that ended before it.
    #[serde(default)]
    pub(super) once: bool,
    /// The order of the last fill in the paper account then. Another account does not have it.
    #[serde(default)]
    pub(super) last_fill: Option<String>,
    /// Whose charges its orders paid. A file without it is from before there was a choice.
    #[serde(default)]
    pub(super) charges: PriceList,
    /// The `max_drawdown_pct` it kept to: that of the strategy or of the settings.
    #[serde(default)]
    pub(super) max_drawdown_pct: Option<Decimal>,
    /// The volume limited its orders, as in a backtest. A file without it is from before that.
    #[serde(default)]
    pub(super) by_volume: bool,
    /// Whether its orders waited while an Indian share was locked at its price limit, as in a backtest.
    #[serde(default)]
    pub(super) price_limits: bool,
    /// Symbols that changed after this start, for what the text in `file` names. That stays as it was.
    #[serde(skip)]
    pub(super) renamed: Vec<(InstrumentId, InstrumentId)>,
}

fn read_spec(strategy: &str, file: Option<&str>) -> Result<TomlStrategySpec> {
    Ok(match file {
        Some(text) => toml::from_str(text)?,
        None => resolve_strategy_spec(strategy, Qty::new(DEFAULT_ORDER_QTY))?,
    })
}

impl Settings {
    /// The settings of a run of `spec`, which was read from the text `file` of `strategy` and given `size`.
    pub(super) fn of(
        started_ns: i64,
        strategy: &str,
        file: Option<String>,
        size: Option<&str>,
        spec: &TomlStrategySpec,
        resolution: &str,
        risk: RiskLimits,
    ) -> Self {
        Self {
            started_ns,
            strategy: strategy.trim().into(),
            name: spec.name.trim().into(),
            file,
            params: spec.params_label(),
            size: size.map(|s| s.trim().into()),
            symbols: spec.symbols.iter().map(ToString::to_string).collect(),
            resolution: resolution.trim().to_ascii_lowercase(),
            risk,
            once: false,
            last_fill: None,
            charges: PriceList::default(),
            by_volume: true,
            price_limits: true,
            renamed: Vec::new(),
            max_drawdown_pct: spec.max_drawdown().unwrap_or_default(),
        }
    }

    /// Note whose charges its orders pay.
    pub(super) fn paying(mut self, charges: PriceList) -> Self {
        self.charges = charges;
        self
    }

    /// Note which account it trades in.
    pub(super) fn in_account(mut self, ledger: &PortfolioLedger) -> Self {
        let last = ledger.fills.last();
        self.last_fill = last.map(|fill| fill.client_order_id.clone());
        self
    }

    pub(super) fn ids(&self) -> Result<Vec<InstrumentId>> {
        parse_ids(&self.symbols)
    }

    /// The strategy as it was then.
    pub(super) fn spec(&self) -> Result<TomlStrategySpec> {
        let mut spec = read_spec(&self.strategy, self.file.as_deref())
            .with_context(|| format!("the saved strategy `{}` cannot be read", self.name))?;
        if let Some(size) = &self.size {
            spec = spec.with_size(size)?;
        }
        if spec.params_label() != self.params || spec.name.trim() != self.name {
            bail_invalid!(
                "`{}` ran with {}, and this version of StockWise reads its settings as {}, so the two cannot be compared",
                self.name,
                self.params,
                spec.params_label()
            );
        }
        let spec = self
            .of_today(spec)
            .with_max_drawdown(self.max_drawdown_pct)?
            .with_symbols(&self.ids()?);
        Ok(match TimeFrame::parse(&self.resolution) {
            Ok(frame) => spec.on_bars(frame.bar_size()),
            Err(_) => spec,
        })
    }

    /// `spec`, which is from that time, with the symbols that its shares have now.
    pub(super) fn of_today(&self, spec: TomlStrategySpec) -> TomlStrategySpec {
        let changes = self.renamed.iter();
        changes.fold(spec, |spec, (old, new)| spec.renamed(old, new))
    }

    /// Whether `other` is the same strategy with the same settings. The risk limits and the charges can differ.
    pub(super) fn same(&self, other: &Self) -> bool {
        let key = |s: &Self| {
            let source = s.file.clone().unwrap_or_else(|| s.name.clone());
            (
                source,
                s.params.clone(),
                s.size.clone(),
                s.resolution.clone(),
            )
        };
        let symbols = || Some(self.ids().ok()? == other.ids().ok()?);
        // The text of one can name a share by the symbol that it had, and that of the other by the new one.
        let changed = || self.renamed.iter().chain(&other.renamed);
        let as_now = |s: &Self| {
            // Written alike in both.
            let names = changed().map(|(_, new)| new.canonical());
            let spec = names.fold(s.spec().ok()?, |spec, id| spec.renamed(&id, &id));
            Some((spec, s.size.clone(), s.resolution.clone()))
        };
        let alike = || key(self) == key(other);
        let alike_now = || {
            changed().next().is_some() && as_now(self).is_some_and(|now| Some(now) == as_now(other))
        };
        symbols() == Some(true) && (alike() || alike_now())
    }
}

/// An order the strategy asked for on a bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Asked {
    /// Its id in the paper account.
    pub(super) id: String,
    pub(super) symbol: String,
    pub(super) side: Side,
    /// Why the strategy asked for it. Older versions did not note it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<Reason>,
}

/// A bar the strategy saw while `run` was on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Seen {
    pub(super) symbol: String,
    pub(super) open_ns: i64,
    pub(super) close_ns: i64,
    /// Whether it came in time to trade on it.
    pub(super) traded: bool,
    #[serde(default)]
    pub(super) orders: Vec<Asked>,
}

/// One line of the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "one line at a time, and `Start` is the first of each file"
)]
pub(super) enum Line {
    Start(Box<Settings>),
    Bar(Seen),
    /// An order filled, at least in part.
    Filled {
        id: String,
    },
    /// An order ended without filling whole; refused when there is a reason.
    Ended {
        id: String,
        reason: Option<String>,
    },
    On {
        at_ns: i64,
    },
    /// The strategy was started anew, on the prices after a split or because `run --once` could not go on.
    /// The bars of this file that ended later are its first ones.
    Anew {
        at_ns: i64,
    },
    Stop {
        at_ns: i64,
    },
}

/// Where the runs that use the account at `paper_db` keep their files.
pub(super) fn dir_beside(paper_db: &Path) -> PathBuf {
    paper_db.with_file_name("run-history")
}

/// The open file. `None` once writing failed.
struct Inner(Mutex<Option<File>>);

impl Inner {
    /// The run matters more than its file: a full disk must not stop it.
    fn add(&self, line: &Line) {
        let mut file = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(open) = file.as_mut() else { return };
        if let Err(e) = write_line(open, line) {
            eprintln!("warning: `compare` will not know the rest of this run: {e}");
            *file = None;
        }
    }
}

fn write_line(file: &mut File, line: &Line) -> io::Result<()> {
    let mut text = serde_json::to_vec(line)?;
    text.push(b'\n');
    file.write_all(&text)
}

/// The file of a run that is on. Dropping it notes the end.
pub(super) struct RunLog {
    inner: Arc<Inner>,
    beat: tokio::task::JoinHandle<()>,
}

impl RunLog {
    /// Must be called inside a Tokio runtime.
    pub(super) fn start(dir: &Path, settings: Settings) -> io::Result<Self> {
        private_fs::create_dir_all(dir)?;
        let name = format!("{}-{}.jsonl", settings.started_ns, std::process::id());
        let mut file = private_fs::create_new(&dir.join(name))?;
        write_line(&mut file, &Line::Start(Box::new(settings)))?;
        let inner = Arc::new(Inner(Mutex::new(Some(file))));
        let beating = Arc::clone(&inner);
        let beat = tokio::spawn(async move {
            loop {
                beating.add(&Line::On { at_ns: now_ns() });
                tokio::time::sleep(BEAT).await;
            }
        });
        Ok(Self { inner, beat })
    }

    pub(super) fn add(&self, line: &Line) {
        self.inner.add(line);
    }
}

impl Drop for RunLog {
    fn drop(&mut self) {
        self.beat.abort();
        self.inner.add(&Line::Stop { at_ns: now_ns() });
        // A beat in progress must not write after the end.
        *self.inner.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// One start of `run`, read back.
#[derive(Debug, Clone)]
pub(super) struct Past {
    pub(super) settings: Settings,
    pub(super) bars: Vec<Seen>,
    pub(super) filled: BTreeSet<String>,
    pub(super) ended: BTreeMap<String, Option<String>>,
    /// When the strategy was started anew, after splits.
    pub(super) anew_ns: Vec<i64>,
    /// The latest time it is known to have been on.
    pub(super) last_ns: i64,
    /// When it stopped. `None` while it is on, and when it ended without a word.
    pub(super) stopped_ns: Option<i64>,
}

impl Past {
    /// `None` when `lines` do not begin with the settings.
    pub(super) fn of(lines: impl IntoIterator<Item = Line>) -> Option<Self> {
        let mut lines = lines.into_iter();
        let Some(Line::Start(settings)) = lines.next() else {
            return None;
        };
        let mut past = Self {
            last_ns: settings.started_ns,
            settings: *settings,
            bars: Vec::new(),
            filled: BTreeSet::new(),
            ended: BTreeMap::new(),
            anew_ns: Vec::new(),
            stopped_ns: None,
        };
        for line in lines {
            match line {
                Line::Start(_) => {}
                Line::Bar(bar) => {
                    past.last_ns = past.last_ns.max(bar.close_ns);
                    past.bars.push(bar);
                }
                Line::Filled { id } => {
                    past.filled.insert(id);
                }
                Line::Ended { id, reason } => {
                    past.ended.insert(id, reason);
                }
                Line::Anew { at_ns } => {
                    past.last_ns = past.last_ns.max(at_ns);
                    past.anew_ns.push(at_ns);
                }
                Line::On { at_ns } => past.last_ns = past.last_ns.max(at_ns),
                Line::Stop { at_ns } => {
                    past.last_ns = past.last_ns.max(at_ns);
                    past.stopped_ns = Some(at_ns);
                }
            }
        }
        Some(past)
    }

    /// Bars that ended from then on are those it decided on. `run --once` decides on a day that ended before
    /// it was started.
    pub(super) fn decides_since_ns(&self) -> i64 {
        let traded = self.bars.iter().filter(|b| b.traded);
        let before = traded.map(|b| b.close_ns - 1).min();
        before.map_or(self.settings.started_ns, |ns| {
            ns.min(self.settings.started_ns)
        })
    }

    /// Use the symbols of today for the shares that got a new one after this start.
    fn rename(&mut self, renames: &[Rename]) {
        let since = self.settings.started_ns;
        let later: Vec<_> = renames.iter().filter(|r| r.at_ns > since).collect();
        if later.is_empty() {
            return;
        }
        // Those that this run names, also by a rule that only looks at the share.
        let mut names = self.settings.ids().unwrap_or_default();
        let text = self.settings.file.as_deref();
        let mut spec = text.and_then(|text| toml::from_str::<TomlStrategySpec>(text).ok());
        for rename in &later {
            let after = (spec.clone()).map(|spec| spec.renamed(&rename.old, &rename.new));
            if names.contains(&rename.old) || after != spec {
                names.push(rename.new.clone());
                let pair = (rename.old.clone(), rename.new.clone());
                self.settings.renamed.push(pair);
            }
            spec = after;
        }
        let bars = self.bars.iter_mut().flat_map(|bar| {
            let asked = bar.orders.iter_mut().map(|o| &mut o.symbol);
            std::iter::once(&mut bar.symbol).chain(asked)
        });
        for symbol in self.settings.symbols.iter_mut().chain(bars) {
            for rename in &later {
                if symbol
                    .parse()
                    .is_ok_and(|id: InstrumentId| id == rename.old)
                {
                    *symbol = rename.new.to_string();
                }
            }
        }
    }

    /// Ids of the orders it asked for.
    pub(super) fn order_ids(&self) -> impl Iterator<Item = &str> {
        let orders = self.bars.iter().flat_map(|b| &b.orders);
        orders.map(|o| o.id.as_str())
    }
}

/// A share that has another symbol since `at_ns`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Rename {
    old: InstrumentId,
    new: InstrumentId,
    at_ns: i64,
}

/// One JSON object per line. The files of the runs stay as they were written.
fn renames_in(dir: &Path) -> PathBuf {
    dir.join("renames.log")
}

/// A line of `renames.log` that can still be taken back.
pub(super) struct Noted {
    file: File,
    before: u64,
}

impl Noted {
    /// The rename was not done after all. Only for the one who keeps other renames away.
    pub(super) fn take_back(self) -> io::Result<()> {
        self.file.set_len(self.before)?;
        self.file.sync_all()
    }
}

/// Note that `old` is called `new` from now on, so that earlier runs are found under the new symbol.
pub(super) fn note_rename(
    dir: &Path,
    old: &InstrumentId,
    new: &InstrumentId,
    at_ns: i64,
) -> Result<Noted> {
    let path = renames_in(dir);
    let (old, new) = (old.canonical(), new.canonical());
    let add = || -> io::Result<Noted> {
        private_fs::create_dir_all(dir)?;
        let mut file = match private_fs::create_new(&path) {
            // Windows shortens a file only for a program that may write anywhere in it.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                File::options().read(true).write(true).open(&path)?
            }
            created => created?,
        };
        let text = std::fs::read(&path)?;
        let before = file.seek(io::SeekFrom::End(0))?;
        let mut line = Vec::new();
        // The rest of a line that was cut off must not take this one with it.
        if text.last().is_some_and(|b| *b != b'\n') {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &Rename { old, new, at_ns })?;
        line.push(b'\n');
        file.write_all(&line)?;
        file.sync_all()?;
        Ok(Noted { file, before })
    };
    add().with_context(|| format!("cannot write {}", path.display()))
}

/// Whether [`note_rename`] was called for these two.
pub(super) fn was_renamed(dir: &Path, old: &InstrumentId, new: &InstrumentId) -> Result<bool> {
    let all = renames(dir)?;
    Ok(all.iter().any(|r| r.old == *old && r.new == *new))
}

fn renames(dir: &Path) -> Result<Vec<Rename>> {
    let path = renames_in(dir);
    match std::fs::read(&path) {
        Ok(text) => {
            let lines = text.split(|b| *b == b'\n');
            Ok(lines
                .filter_map(|line| serde_json::from_slice(line).ok())
                .collect())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// The name of the strategy that was started at `started_ns`, by the notes in `dir`. `None` when they are gone.
pub(super) fn strategy_at(dir: &Path, started_ns: &str) -> Option<String> {
    let of_start = format!("{started_ns}-");
    let entries = std::fs::read_dir(dir).ok()?.flatten();
    let mut paths = entries.map(|entry| entry.path()).filter(|path| {
        let name = path.file_name().and_then(|name| name.to_str());
        name.is_some_and(|name| name.starts_with(&of_start) && name.ends_with(".jsonl"))
    });
    let mut first = String::new();
    BufReader::new(File::open(paths.next()?).ok()?)
        .read_line(&mut first)
        .ok()?;
    match serde_json::from_str(&first).ok()? {
        Line::Start(settings) => Some(settings.name),
        _ => None,
    }
}

/// Every start in `dir`, the oldest first. A line that cannot be read, such as one cut off by a crash, is
/// skipped. Shares have the symbols of today, see [`note_rename`].
pub(super) fn read_all(dir: &Path) -> Result<Vec<Past>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    let mut all = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        private_fs::tighten(&path);
        let text =
            std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let lines = text.split(|b| *b == b'\n');
        all.extend(Past::of(
            lines.filter_map(|line| serde_json::from_slice(line).ok()),
        ));
    }
    all.sort_by_key(|p| p.settings.started_ns);
    let renames = renames(dir)?;
    for past in &mut all {
        past.rename(&renames);
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::config::WorkspaceConfig;
    use stockwise_engine::{ReasonKind, resolve_strategy_source};

    /// What `run` saves when `meanwhile` happens while it loads the prices.
    fn settings_after(strategy: &str, size: Option<&str>, meanwhile: impl FnOnce()) -> Settings {
        let one = Qty::new(DEFAULT_ORDER_QTY);
        let (mut spec, file) = resolve_strategy_source(strategy, one).unwrap();
        meanwhile();
        if let Some(size) = size {
            spec = spec.with_size(size).unwrap();
        }
        let spec = spec.with_symbols(&parse_ids(&["AAPL".into(), "RELIANCE.NS".into()]).unwrap());
        let risk = WorkspaceConfig::default().risk;
        Settings::of(5, strategy, file, size, &spec, "1d", risk)
    }

    fn settings(strategy: &str, size: Option<&str>) -> Settings {
        settings_after(strategy, size, || {})
    }

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sw-run-log-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn a_run_is_read_back_with_its_settings_and_its_end() {
        let dir = dir("back");
        assert!(read_all(&dir).unwrap().is_empty());
        let kept = settings("sma-cross", Some("25%"));
        let log = RunLog::start(&dir, kept.clone()).unwrap();
        let bar = Seen {
            symbol: "AUTO:AAPL".into(),
            open_ns: 10,
            close_ns: 20,
            traded: true,
            orders: vec![Asked {
                id: "run-5-sma-cross-1".into(),
                symbol: "AUTO:AAPL".into(),
                side: Side::Buy,
                reason: Some(Reason::new(ReasonKind::Entry, "close > sma(20)")),
            }],
        };
        log.add(&Line::Bar(bar.clone()));
        let reason = Some("too large".to_string());
        log.add(&Line::Ended {
            id: "run-5-sma-cross-1".into(),
            reason: reason.clone(),
        });
        let on = read_all(&dir).unwrap().remove(0);
        assert_eq!(on.stopped_ns, None);
        drop(log);

        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A crash can cut the last line off.
        let mut text = std::fs::read_to_string(file.path()).unwrap();
        text.push_str("{\"bar\":{\"sym");
        std::fs::write(file.path(), text).unwrap();
        // A copy from elsewhere can be readable by others.
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file.path(), PermissionsExt::from_mode(0o644)).unwrap();
            || file.metadata().unwrap().permissions().mode() & 0o777
        };
        let past = read_all(&dir).unwrap().remove(0);
        #[cfg(unix)]
        assert_eq!(mode(), 0o600);
        assert_eq!((past.settings, past.bars), (kept, vec![bar]));
        assert_eq!(past.ended["run-5-sma-cross-1"], reason);
        assert!(past.stopped_ns.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_from_before_the_choice_of_charges_is_read_as_the_usual_ones() {
        let spec = resolve_strategy_spec("sma-cross", Qty::new(DEFAULT_ORDER_QTY)).unwrap();
        let risk = WorkspaceConfig::default().risk;
        let new = Settings::of(5, "sma-cross", None, None, &spec, "1d", risk);
        let new = new.paying(PriceList::Zerodha);
        let mut line = serde_json::to_value(Line::Start(Box::new(new.clone()))).unwrap();
        assert_eq!(line["start"]["charges"], "zerodha");
        assert_eq!(
            serde_json::from_value::<Line>(line.clone()).unwrap(),
            Line::Start(Box::new(new.clone()))
        );
        line["start"].as_object_mut().unwrap().remove("charges");
        let old = Line::Start(Box::new(new.paying(PriceList::Usual)));
        assert_eq!(serde_json::from_value::<Line>(line).unwrap(), old);
    }

    #[test]
    fn the_strategy_is_the_one_of_then_also_when_its_file_changed() {
        let dir = dir("file");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mine.toml");
        let text = |fast| {
            format!("name = \"mine\"\nkind = \"sma_cross\"\norder_qty = \"2\"\nfast = {fast}\n")
        };
        std::fs::write(&path, text(5)).unwrap();
        let typed = path.to_str().unwrap();
        let before = settings(typed, None);
        std::fs::write(&path, text(7)).unwrap();
        assert_eq!(before.spec().unwrap().fast, Some(5));
        assert!(!before.same(&settings(typed, None)));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(before.spec().unwrap().fast, Some(5));

        // Also when only the size changes while `run` still loads the prices.
        std::fs::write(&path, text(5)).unwrap();
        let changed = text(5).replace("\"2\"", "\"9\"");
        let kept = settings_after(typed, None, || std::fs::write(&path, changed).unwrap());
        assert_eq!(kept.file, Some(text(5)));
        assert_eq!(kept.spec().unwrap().order_qty.as_deref(), Some("2"));
        std::fs::remove_dir_all(&dir).unwrap();

        let built_in = settings("sma-cross", Some("25%"));
        assert_eq!(built_in.file, None);
        assert_eq!(built_in.spec().unwrap().size.as_deref(), Some("25%"));
        assert!(!built_in.same(&settings("sma-cross", None)));
        // A later version with other defaults must not pass for the same strategy.
        let other = Settings {
            params: "fast=9 slow=30".into(),
            ..built_in
        };
        let err = other.spec().unwrap_err().to_string();
        assert!(err.contains("cannot be compared"), "{err}");
    }

    #[tokio::test]
    async fn an_older_run_goes_by_the_symbol_that_its_share_has_now() {
        let dir = dir("renamed");
        let id = |symbol: &str| symbol.parse::<InstrumentId>().unwrap();
        for (started_ns, symbol) in [(10, "A.NS"), (25, "B.NS"), (40, "A.NS")] {
            let spec = resolve_strategy_spec("sma-cross", Qty::new(DEFAULT_ORDER_QTY)).unwrap();
            let spec = spec.with_symbols(&[id(symbol), id("KEPT.NS")]);
            let risk = WorkspaceConfig::default().risk;
            let settings = Settings::of(started_ns, "sma-cross", None, None, &spec, "1d", risk);
            let log = RunLog::start(&dir, settings).unwrap();
            log.add(&Line::Bar(Seen {
                symbol: id(symbol).to_string(),
                open_ns: 1,
                close_ns: 2,
                traded: true,
                orders: vec![Asked {
                    id: "run-1".into(),
                    symbol: id(symbol).to_string(),
                    side: Side::Buy,
                    reason: None,
                }],
            }));
        }
        // Renamed twice, and then another share got the first symbol.
        note_rename(&dir, &id("NSE:A"), &id("B.NS"), 20).unwrap();
        let mut log = File::options().append(true).open(renames_in(&dir));
        log.as_mut().unwrap().write_all(b"{\"old\":").unwrap();
        // The program was killed while it wrote that line.
        // One that was not done after all leaves nothing.
        let cut = std::fs::read(renames_in(&dir)).unwrap();
        let undone = note_rename(&dir, &id("A.NS"), &id("WRONG.NS"), 25).unwrap();
        undone.take_back().unwrap();
        assert_eq!(std::fs::read(renames_in(&dir)).unwrap(), cut);
        note_rename(&dir, &id("B.NS"), &id("C.NS"), 30).unwrap();
        let now: Vec<_> = read_all(&dir)
            .unwrap()
            .into_iter()
            .map(|past| {
                let bar = &past.bars[0];
                assert_eq!(bar.symbol, past.settings.symbols[0]);
                assert_eq!(bar.orders[0].symbol, bar.symbol);
                assert_eq!(past.settings.symbols[1], "AUTO:KEPT.NS");
                bar.symbol.clone()
            })
            .collect();
        assert_eq!(now, ["AUTO:C.NS", "AUTO:C.NS", "AUTO:A.NS"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The text of the strategy stays as it was then, and is read with the symbol of today.
    #[tokio::test]
    async fn the_weights_and_rules_of_an_older_run_follow_a_new_symbol() {
        let dir = dir("weights");
        let id = |symbol: &str| symbol.parse::<InstrumentId>().unwrap();
        let text = |first: &str| {
            format!(
                "name = 'mine'\nkind = 'rebalance'\nevery = 'week'\n\
                 hold_if = ['close of {first} > sma(3) of {first}', {{ any_of = ['close > 1', 'close of NSE:SEEN > 2'] }}]\n\
                 [weights]\n'{first}' = '40%'\n'KEPT.NS' = '20%'\n"
            )
        };
        let start = |started_ns, first: &str| {
            let spec: TomlStrategySpec = toml::from_str(&text(first)).unwrap();
            let spec = spec.with_symbols(&[id(first), id("KEPT.NS")]);
            let risk = WorkspaceConfig::default().risk;
            let file = Some(text(first));
            let settings = Settings::of(started_ns, "mine.toml", file, None, &spec, "1d", risk);
            drop(RunLog::start(&dir, settings).unwrap());
        };
        start(10, "NSE:OLD");
        note_rename(&dir, &id("OLD.NS"), &id("NEW.NS"), 20).unwrap();
        note_rename(&dir, &id("SEEN.NS"), &id("LATER.NS"), 21).unwrap();
        // The user has changed the strategy file as well.
        start(30, "NEW.NS");
        let past = read_all(&dir).unwrap();
        let settings: Vec<_> = past.iter().map(|p| &p.settings).collect();
        assert!(settings[0].file.as_ref().unwrap().contains("NSE:OLD"));
        let spec = settings[0].spec().unwrap();
        let looks_at = spec.reference_symbols().unwrap();
        spec.with_references(Vec::new()).build().unwrap();
        assert_eq!(looks_at, [id("NEW.NS"), id("LATER.NS")]);
        // The rule that looks at the other share names its old symbol in the new run, which was not renamed.
        assert!(!settings[0].same(settings[1]));
        assert_ne!(settings[0].spec().unwrap(), settings[1].spec().unwrap());
        std::fs::remove_dir_all(&dir).unwrap();

        start(10, "NSE:OLD");
        note_rename(&dir, &id("OLD.NS"), &id("NEW.NS"), 20).unwrap();
        start(30, "NEW.NS");
        let past = read_all(&dir).unwrap();
        assert!(past[0].settings.same(&past[1].settings));
        assert!(past[1].settings.same(&past[0].settings));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
