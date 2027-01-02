//! The log of finished backtests: what was tested and what came of it, without prices or trades. The more
//! somebody has tried, the better the best try looks by luck, so a new test counts the earlier ones.
//!
//! One JSON object per line, which is only ever added to. Deleting the file forgets the tests.

use crate::benchmark::{Assessment, index_name};
use crate::insights::HOLDING_TIE_PCT;
use crate::replay::{ReplayConfig, ReplayResult, return_moments};
use crate::sim::FillTiming;
use crate::stats::deflated_sharpe;
use crate::test_curves::{self, TestCurves};
use crate::toml_strategy::TomlStrategySpec;
use crate::volume::{DEFAULT_MAX_VOLUME_PCT, FillModel};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use stockwise_types::{InstrumentId, private_fs};

/// The number in each line. A line with a higher one is left alone.
const FORMAT: u32 = 1;

/// What the count cannot know.
pub const ONLY_THIS_LOG: &str = "Tests made elsewhere are not known.";

/// What to show for a share that has no saved backtest.
pub const NOT_TESTED: &str = "not tested";

/// The options of `stockwise backtest`, to write the command that repeats a test.
#[derive(Debug, Clone, Default)]
pub struct TestCommand {
    /// A built-in name or a strategy file.
    pub strategy: String,
    pub symbols: Vec<String>,
    /// None when no day says where the test began.
    pub from: Option<String>,
    pub to: String,
    pub resolution: String,
    /// The exchange whose files were asked for.
    pub source: Option<String>,
    pub own_prices: bool,
    pub fill_timing: FillTiming,
    pub fill_model: FillModel,
    /// Whether dividends were asked for.
    pub dividends: bool,
    pub size: Option<String>,
    /// The starting cash, when it has to be named.
    pub cash: Option<Decimal>,
    pub walkforward: bool,
    pub cpcv: bool,
    pub monte_carlo: Option<u32>,
}

impl TestCommand {
    /// The command as a person types it.
    #[must_use]
    pub fn text(&self) -> String {
        let mut words = vec![
            "stockwise".to_string(),
            "backtest".into(),
            self.strategy.clone(),
        ];
        words.extend(["--symbols".into(), self.symbols.join(",")]);
        if let Some(from) = &self.from {
            words.extend(["--from".into(), from.clone()]);
        }
        words.extend(["--to".into(), self.to.clone()]);
        words.extend(["--resolution".into(), self.resolution.clone()]);
        if let Some(source) = &self.source {
            words.extend(["--source".into(), source.clone()]);
        }
        if self.own_prices {
            words.push("--own-prices".into());
        }
        if self.fill_timing == FillTiming::SameClose {
            words.extend(["--fill".into(), "close".into()]);
        } else {
            match self.fill_model {
                FillModel::Fixed => words.extend(["--slippage".into(), "fixed".into()]),
                FillModel::SquareRoot {
                    max_volume_pct,
                    price_limits,
                } => {
                    if max_volume_pct != DEFAULT_MAX_VOLUME_PCT {
                        words.extend(["--max-volume".into(), format!("{max_volume_pct}%")]);
                    }
                    if !price_limits {
                        words.extend(["--price-limits".into(), "off".into()]);
                    }
                }
            }
        }
        if !self.dividends {
            words.extend(["--dividends".into(), "off".into()]);
        }
        if let Some(size) = &self.size {
            words.extend(["--size".into(), size.clone()]);
        }
        if let Some(cash) = &self.cash {
            words.extend(["--cash".into(), cash.normalize().to_string()]);
        }
        if self.walkforward {
            words.push("--walkforward".into());
        }
        if self.cpcv {
            words.push("--cpcv".into());
        }
        if let Some(runs) = self.monte_carlo {
            words.extend(["--monte-carlo".into(), runs.to_string()]);
        }
        let quoted: Vec<String> = words.iter().map(|w| shell_quote(w)).collect();
        quoted.join(" ")
    }
}

/// `word` as one word of a shell command.
#[must_use]
pub fn shell_quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./,:%".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// What only the caller of a test knows about it.
#[derive(Debug, Clone)]
pub struct TestedAs<'a> {
    /// Unix time in seconds.
    pub at: i64,
    /// `cli`, or `mcp` for an AI app.
    pub by: &'a str,
    pub symbols: &'a [InstrumentId],
    /// First and last day tested.
    pub period: (String, String),
    /// Bar size, such as `1d`.
    pub resolution: &'a str,
    /// Where the prices are from.
    pub source: &'a str,
    /// `None` for a rule that has no name to give to a command.
    pub command: Option<String>,
}

/// What came of a test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestResults {
    pub return_pct: f64,
    /// Return of buying and holding the same symbols. `None` when that could not buy any.
    pub hold_pct: Option<f64>,
    /// Sharpe ratio by the year. `None` when nothing was traded.
    pub sharpe: Option<f64>,
    /// Closed trades.
    pub trades: usize,
    /// The largest fall below an earlier high. `None` in older lines, which did not keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drawdown_pct: Option<f64>,
    /// How often the best of the nearby settings did no better than average on other prices, from 0 to 1. `None` when
    /// that was not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pbo: Option<f64>,
    /// Market index symbol over the same dates (e.g. `^SP500TR`, `^GSPC`, `^NSEI`).
    /// `None` in older lines or when no index applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    /// Return of the market index over the same dates.
    /// `None` in older lines or when no index applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_pct: Option<f64>,
}

/// The market index return saved with a test.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SavedIndex {
    /// Index symbol, such as `^SP500TR`, `^GSPC` or `^NSEI`.
    pub symbol: String,
    /// Plain name from [`index_name`].
    pub name: String,
    pub return_pct: f64,
}

/// How a test compared with buying and holding the same symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VsHolding {
    Beat,
    Lost,
    Tied,
}

impl VsHolding {
    /// Compare a strategy's return with buying and holding, using [`HOLDING_TIE_PCT`].
    #[must_use]
    pub fn compare(return_pct: f64, hold_pct: f64) -> Self {
        let ahead = return_pct - hold_pct;
        if ahead.abs() < HOLDING_TIE_PCT {
            Self::Tied
        } else if ahead < 0.0 {
            Self::Lost
        } else {
            Self::Beat
        }
    }

    /// Plain wording for the comparison.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Beat => "beat holding",
            Self::Lost => "lost to holding",
            Self::Tied => "tied holding",
        }
    }
}

/// A saved test reduced to the numbers shown by the desk, the dashboard and `stockwise tested`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SavedTest {
    /// Name of the strategy.
    pub strategy: String,
    /// Unix time in seconds when the test was made.
    pub tested_at: i64,
    /// First and last day tested, `YYYY-MM-DD`.
    pub from: String,
    pub to: String,
    /// Bar size, such as `1d`.
    pub resolution: String,
    /// Number of unique symbols in the test. More than 1 means a basket.
    pub basket_size: usize,
    /// `true` when the test covered several shares.
    pub is_basket: bool,
    /// Return of the strategy in percent. `None` when results were not kept (e.g. Massive prices).
    pub return_pct: Option<f64>,
    /// Return of buying and holding the same symbols. `None` when not kept or nothing was bought.
    pub hold_pct: Option<f64>,
    /// Whether the strategy beat, lost to, or tied holding. `None` when either return is unknown.
    pub vs_holding: Option<VsHolding>,
    /// Return of the market index over the same dates.
    /// `None` in older entries, when not kept, or when no index applied.
    pub index: Option<SavedIndex>,
    /// The largest fall below an earlier high, when kept.
    pub drawdown_pct: Option<f64>,
    /// Sharpe ratio by the year, when kept and traded.
    pub sharpe: Option<f64>,
    /// Closed trades, when kept.
    pub trades: Option<usize>,
    /// Probability of overfitting from `--cpcv`, when checked and kept.
    pub pbo: Option<f64>,
}

impl SavedTest {
    /// Build a [`SavedTest`] view from a saved [`TestEntry`].
    #[must_use]
    pub fn from_entry(entry: &TestEntry) -> Self {
        let basket_size = entry.sorted_symbols().len();
        let results = entry.results.as_ref();
        let return_pct = results.map(|r| r.return_pct);
        let hold_pct = results.and_then(|r| r.hold_pct);
        let vs_holding = return_pct
            .zip(hold_pct)
            .map(|(own, hold)| VsHolding::compare(own, hold));
        Self {
            strategy: entry.strategy.clone(),
            tested_at: entry.tested_at,
            from: entry.from.clone(),
            to: entry.to.clone(),
            resolution: entry.resolution.clone(),
            basket_size,
            is_basket: basket_size > 1,
            return_pct,
            hold_pct,
            vs_holding,
            index: entry.index(),
            drawdown_pct: results.and_then(|r| r.drawdown_pct),
            sharpe: results.and_then(|r| r.sharpe),
            trades: results.map(|r| r.trades),
            pbo: results.and_then(|r| r.pbo),
        }
    }

    /// Plain note when this test covered several shares.
    #[must_use]
    pub fn basket_note(&self) -> Option<String> {
        self.is_basket
            .then(|| format!("one of a basket of {}", self.basket_size))
    }
}

/// One finished test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestEntry {
    format: u32,
    /// Unix time in seconds.
    pub tested_at: i64,
    /// `cli`, or `mcp` for an AI app.
    pub by: String,
    /// The name of the strategy, which is not part of its settings.
    pub strategy: String,
    /// The settings in effect and their hash, from [`TomlStrategySpec::test_settings`].
    pub settings: String,
    pub settings_hash: String,
    /// Size of each buy, as in a strategy file.
    pub size: String,
    /// The symbols under their canonical names.
    pub symbols: Vec<String>,
    /// First and last day tested, `YYYY-MM-DD`.
    pub from: String,
    pub to: String,
    /// Bar size, such as `1d`.
    pub resolution: String,
    /// Where the prices were from.
    pub source: String,
    /// Name of the charges.
    pub charges: String,
    /// When orders filled, the slippage, the volume limit and whether price limits counted.
    pub fill_timing: FillTiming,
    pub fill_model: FillModel,
    /// Whether dividends were counted.
    pub dividends: bool,
    pub currency: String,
    pub initial_cash: String,
    /// What came of it. `None` when nothing made from its prices is kept: such a test still counts.
    #[serde(default)]
    pub results: Option<TestResults>,
    /// The command that tests it again. `None` for a rule from a chat, which has no file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The version of StockWise that made the test.
    pub version: String,
}

impl TestEntry {
    /// The line for a test of `spec`.
    #[must_use]
    pub fn new(
        spec: &TomlStrategySpec,
        result: &ReplayResult,
        assessment: &Assessment,
        config: &ReplayConfig,
        tested: TestedAs<'_>,
    ) -> Self {
        let (settings, settings_hash) = spec.test_settings();
        let held = &assessment.buy_and_hold;
        let bought = held.symbol.split(',').count() > held.not_bought.len();
        let index = assessment.index.as_ref();
        Self {
            format: FORMAT,
            tested_at: tested.at,
            by: tested.by.into(),
            strategy: result.strategy.clone(),
            settings,
            settings_hash,
            size: spec.size_label(),
            symbols: tested.symbols.iter().map(share).collect(),
            from: tested.period.0,
            to: tested.period.1,
            resolution: tested.resolution.into(),
            source: tested.source.into(),
            charges: config.cost_model.names(),
            fill_timing: config.fill_timing,
            fill_model: config.fill_model,
            dividends: config.dividends.counted,
            currency: config.initial_cash.currency.code().into(),
            initial_cash: config.initial_cash.amount.normalize().to_string(),
            results: Some(TestResults {
                return_pct: result.total_return_pct,
                hold_pct: bought.then_some(held.total_return_pct),
                sharpe: result.sharpe,
                trades: result.trades,
                drawdown_pct: Some(result.max_drawdown_pct),
                pbo: None,
                index: index.map(|i| i.symbol.clone()),
                index_pct: index.map(|i| i.total_return_pct),
            }),
            command: tested.command,
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    /// The line without its results, for prices of which nothing is kept outside their own folder. The return of
    /// holding a share between two dates is the ratio of two prices.
    #[must_use]
    pub fn without_results(mut self) -> Self {
        self.results = None;
        self
    }

    /// The line with what a check for luck found.
    #[must_use]
    pub fn with_pbo(mut self, pbo: Option<f64>) -> Self {
        if let Some(results) = &mut self.results {
            results.pbo = pbo;
        }
        self
    }

    /// The market index and its return saved with this test.
    /// `None` in older lines, when results were not kept, or when no index applied.
    #[must_use]
    pub fn index(&self) -> Option<SavedIndex> {
        let results = self.results.as_ref()?;
        let symbol = results.index.as_ref()?;
        let return_pct = results.index_pct?;
        Some(SavedIndex {
            name: index_name(symbol).to_string(),
            symbol: symbol.clone(),
            return_pct,
        })
    }

    /// The name of the file with its curves. It is worked out from the line, so nothing in a line can name a file.
    #[must_use]
    pub fn key(&self) -> String {
        let parts = (
            (self.tested_at, &self.by, &self.strategy),
            (&self.settings_hash, &self.size, &self.symbols),
            (&self.from, &self.to, &self.resolution),
            (&self.charges, self.dividends, &self.initial_cash),
        );
        let text = serde_json::to_vec(&parts).unwrap_or_default();
        let hash = Sha256::digest(text);
        hash.iter().take(16).map(|b| format!("{b:02x}")).collect()
    }

    /// What makes two tests the same try: the rules, the size and the bars. Not the costs, which are no
    /// choice of a strategy, and not the name.
    fn try_key(&self) -> (&str, &str, &str) {
        (&self.settings_hash, &self.size, &self.resolution)
    }

    fn sorted_symbols(&self) -> Vec<&str> {
        let mut symbols: Vec<&str> = self.symbols.iter().map(String::as_str).collect();
        symbols.sort_unstable();
        symbols.dedup();
        symbols
    }

    /// Whether `other` was on the same symbols and shares a day with this.
    fn meets(&self, other: &Self) -> bool {
        self.sorted_symbols() == other.sorted_symbols()
            && self.from <= other.to
            && other.from <= self.to
    }
}

/// A share under one name, however it was typed.
#[must_use]
pub fn share(id: &InstrumentId) -> String {
    id.canonical().to_string()
}

/// How many different entries `entries` has, when the same settings again count once.
#[must_use]
pub fn different(entries: &[&TestEntry]) -> usize {
    let mut keys: Vec<_> = entries
        .iter()
        .map(|e| (e.try_key(), e.sorted_symbols()))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}

/// For each of `entries`, how many different settings were tried on its symbols in an overlapping time, its own
/// included.
#[must_use]
pub fn settings_tried(entries: &[TestEntry]) -> Vec<usize> {
    type Period<'a> = (&'a str, &'a str);
    // A grid adds hundreds of tests on the same days, so the days are compared and not the tests.
    let mut tried: BTreeMap<Vec<&str>, BTreeMap<Period<'_>, BTreeSet<_>>> = BTreeMap::new();
    for entry in entries {
        let periods = tried.entry(entry.sorted_symbols()).or_default();
        let tries = periods.entry((&entry.from, &entry.to)).or_default();
        tries.insert(entry.try_key());
    }
    let mut counts: BTreeMap<(&Vec<&str>, Period<'_>), usize> = BTreeMap::new();
    for (symbols, periods) in &tried {
        for period in periods.keys() {
            let meets = |other: &Period<'_>| period.0 <= other.1 && other.0 <= period.1;
            let meeting = periods.iter().filter(|(other, _)| meets(other));
            let all: BTreeSet<_> = meeting.flat_map(|(_, tries)| tries).collect();
            counts.insert((symbols, *period), all.len());
        }
    }
    entries
        .iter()
        .map(|entry| {
            let symbols = entry.sorted_symbols();
            counts
                .get(&(&symbols, (entry.from.as_str(), entry.to.as_str())))
                .copied()
                .unwrap_or(1)
        })
        .collect()
}

/// The tests in a log.
#[derive(Debug, Default)]
pub struct SavedTests {
    /// In the order they were made.
    pub entries: Vec<TestEntry>,
    /// Lines that are damaged or from a newer version.
    pub unreadable: usize,
}

/// The file with the finished tests.
#[derive(Debug, Clone)]
pub struct TestLog {
    path: PathBuf,
}

impl TestLog {
    /// The log beside the paper account `account`.
    #[must_use]
    pub fn beside(account: &Path) -> Self {
        Self {
            path: account.with_file_name("tested.jsonl"),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All tests. A missing file has none.
    pub fn read(&self) -> io::Result<SavedTests> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SavedTests::default()),
            Err(e) => return Err(e),
        };
        let mut saved = SavedTests::default();
        for line in bytes.split(|b| *b == b'\n') {
            if line.trim_ascii().is_empty() {
                continue;
            }
            match serde_json::from_slice::<TestEntry>(line) {
                Ok(entry) if entry.format <= FORMAT => saved.entries.push(entry),
                _ => saved.unreadable += 1,
            }
        }
        Ok(saved)
    }

    /// The folder with the curves of the tests.
    #[must_use]
    pub fn curves_dir(&self) -> PathBuf {
        self.path.with_file_name("tested-curves")
    }

    /// Keep the `curves` of `entry`, readable only by the owner.
    pub fn save_curves(&self, entry: &TestEntry, curves: &TestCurves) -> io::Result<()> {
        let folder = self.curves_dir();
        private_fs::create_dir_all(&folder)?;
        let key = entry.key();
        // Nobody may read one that is half written.
        let new = folder.join(format!("{key}.{}.tmp", std::process::id()));
        private_fs::write(&new, &serde_json::to_vec(curves)?)?;
        std::fs::rename(&new, folder.join(format!("{key}.json")))
    }

    /// The curves of `entry`. `None` when none are kept, or when they are damaged or from a newer version.
    #[must_use]
    pub fn curves(&self, entry: &TestEntry) -> Option<TestCurves> {
        let path = self.curves_dir().join(format!("{}.json", entry.key()));
        let curves: TestCurves = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let lines = [
            Some(&curves.strategy),
            curves.holding.as_ref(),
            curves.index.as_ref(),
        ];
        let whole = lines
            .iter()
            .flatten()
            .all(|line| line.pct.len() == curves.days.len());
        (curves.format <= test_curves::FORMAT && whole).then_some(curves)
    }

    /// Add `entries`. The file is created if needed, readable only by its owner.
    pub fn add(&self, entries: &[TestEntry]) -> io::Result<()> {
        if let Some(folder) = self.path.parent() {
            private_fs::create_dir_all(folder)?;
        }
        let mut text = Vec::new();
        // A line that was cut off must not take the next one with it.
        if cut_off(&self.path)? {
            text.push(b'\n');
        }
        for entry in entries {
            serde_json::to_writer(&mut text, entry)?;
            text.push(b'\n');
        }
        private_fs::append(&self.path, &text)
    }

    /// The newest saved test that includes `symbol` (and optionally matches `strategy`).
    /// Does not create the log file if it is missing.
    pub fn last_test_for(
        &self,
        symbol: &InstrumentId,
        strategy: Option<&str>,
    ) -> io::Result<Option<SavedTest>> {
        let saved = self.read()?;
        Ok(last_test_for(&saved.entries, symbol, strategy))
    }

    /// The newest saved test per strategy that includes `symbol`, newest first.
    /// Does not create the log file if it is missing.
    pub fn last_tests_by_strategy(&self, symbol: &InstrumentId) -> io::Result<Vec<SavedTest>> {
        let saved = self.read()?;
        Ok(last_tests_by_strategy(&saved.entries, symbol))
    }
}

/// The newest test in `entries` that includes `symbol` (and optionally matches `strategy`).
/// Ties in `tested_at` are broken by later position in `entries`.
#[must_use]
pub fn last_test_for(
    entries: &[TestEntry],
    symbol: &InstrumentId,
    strategy: Option<&str>,
) -> Option<SavedTest> {
    let target = share(symbol);
    let wanted = strategy.map(str::trim);
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.symbols.iter().any(|s| s == &target)
                && wanted.is_none_or(|name| e.strategy.trim() == name)
        })
        .max_by_key(|(pos, e)| (e.tested_at, *pos))
        .map(|(_, e)| SavedTest::from_entry(e))
}

/// The newest test in `entries` for each strategy that includes `symbol`, newest first.
#[must_use]
pub fn last_tests_by_strategy(entries: &[TestEntry], symbol: &InstrumentId) -> Vec<SavedTest> {
    let target = share(symbol);
    let mut latest: BTreeMap<&str, (i64, usize, &TestEntry)> = BTreeMap::new();
    for (pos, entry) in entries.iter().enumerate() {
        if !entry.symbols.iter().any(|s| s == &target) {
            continue;
        }
        let key = entry.strategy.trim();
        let rank = (entry.tested_at, pos);
        match latest.get(key) {
            Some((at, old_pos, _)) if (*at, *old_pos) > rank => {}
            _ => {
                latest.insert(key, (entry.tested_at, pos, entry));
            }
        }
    }
    let mut ranked: Vec<_> = latest.into_values().collect();
    ranked.sort_by_key(|(at, pos, _)| std::cmp::Reverse((*at, *pos)));
    ranked
        .into_iter()
        .map(|(_, _, e)| SavedTest::from_entry(e))
        .collect()
}

/// Whether the file at `path` ends in the middle of a line.
fn cut_off(path: &Path) -> io::Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if file.seek(SeekFrom::End(0))? == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

/// How much was tested before a test, and what that leaves of its result.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TestedBefore {
    /// Other settings tested before on the same symbols and an overlapping period.
    pub settings: usize,
    /// Those and the ones tested now.
    pub tries: usize,
    /// The chance that the test, or the one with the highest Sharpe ratio of several, is better than the
    /// luckiest of `tries` without skill. `None` when it did not trade, or when the other tests cannot
    /// be measured against it.
    pub deflated_sharpe: Option<f64>,
    /// [`ONLY_THIS_LOG`].
    pub note: &'static str,
}

/// Count the tests in `saved` that belong to the ones made `now`, whose `returns` are for each period.
/// `yearly` turns a Sharpe ratio of one period into one by the year.
#[must_use]
pub fn tested_before(
    saved: &[TestEntry],
    now: &[TestEntry],
    returns: &[Vec<f64>],
    yearly: f64,
) -> TestedBefore {
    let mut others: BTreeMap<_, &TestEntry> = BTreeMap::new();
    for entry in saved {
        let again = now.iter().any(|n| n.try_key() == entry.try_key());
        if !again && now.first().is_some_and(|n| n.meets(entry)) {
            // The newest test of the same settings counts.
            others.insert(entry.try_key(), entry);
        }
    }
    let tries = now.len() + others.len();
    TestedBefore {
        settings: others.len(),
        tries,
        deflated_sharpe: deflated(others.values().copied(), now, returns, yearly, tries),
        note: ONLY_THIS_LOG,
    }
}

fn deflated<'a>(
    others: impl Iterator<Item = &'a TestEntry>,
    now: &[TestEntry],
    returns: &[Vec<f64>],
    yearly: f64,
    tries: usize,
) -> Option<f64> {
    // The yearly figures of one-minute bars are on a scale of their own.
    let minutes = |entry: &TestEntry| entry.resolution == "1m";
    let scale = now.first().map(minutes)?;
    let moments: Vec<_> = returns.iter().map(|r| return_moments(r)).collect();
    let best = moments
        .iter()
        .zip(returns)
        .filter_map(|(m, r)| m.as_ref().map(|m| (m, r.len())))
        .reduce(|best, one| {
            if one.0.sharpe > best.0.sharpe {
                one
            } else {
                best
            }
        })?;
    // A test that never traded still counts as a try.
    let mut ratios: Vec<f64> = moments
        .iter()
        .map(|m| m.as_ref().map_or(0.0, |m| m.sharpe))
        .collect();
    ratios.extend(
        others
            .filter(|entry| minutes(entry) == scale)
            .filter_map(|entry| Some(entry.results.as_ref()?.sharpe.unwrap_or(0.0) / yearly)),
    );
    // Without a second ratio the luckiest of several tries is not known.
    if tries > 1 && ratios.len() < 2 {
        return None;
    }
    let mean = ratios.iter().sum::<f64>() / ratios.len() as f64;
    let spread = (ratios.iter().map(|s| (s - mean).powi(2)).sum::<f64>()
        / (ratios.len().max(2) - 1) as f64)
        .sqrt();
    let (m, periods) = best;
    deflated_sharpe(m.sharpe, spread, tries, periods, m.skew, m.kurt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_curves::TestCurve;
    use crate::validation::best_of;
    use chrono::NaiveDate;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-test-log-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn log(&self) -> TestLog {
            TestLog::beside(&self.0.join("paper.db"))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry(settings: &str) -> TestEntry {
        TestEntry {
            format: FORMAT,
            tested_at: 1_798_000_000,
            by: "cli".into(),
            strategy: "quick".into(),
            settings: settings.into(),
            settings_hash: settings.into(),
            size: "1".into(),
            symbols: vec!["AAPL".into(), "MSFT".into()],
            from: "2024-01-02".into(),
            to: "2024-12-31".into(),
            resolution: "1d".into(),
            source: "yahoo".into(),
            charges: "us-zero".into(),
            fill_timing: FillTiming::default(),
            fill_model: FillModel::default(),
            dividends: true,
            currency: "USD".into(),
            initial_cash: "100000".into(),
            results: Some(TestResults {
                return_pct: 1.5,
                hold_pct: None,
                sharpe: Some(0.5),
                trades: 3,
                drawdown_pct: None,
                pbo: None,
                index: None,
                index_pct: None,
            }),
            command: Some("stockwise backtest quick.toml".into()),
            version: "0.9.0".into(),
        }
    }

    fn returns(drift: f64) -> Vec<f64> {
        let noise = |i: i32| f64::from(i * i * 7 % 23 - 11) / 1_000.0;
        (0..250).map(|i| drift + noise(i)).collect()
    }

    fn count(saved: &[TestEntry]) -> TestedBefore {
        tested_before(saved, &[entry("now")], &[returns(0.001)], 252_f64.sqrt())
    }

    #[test]
    fn tests_come_back_in_the_order_they_were_made() {
        let folder = Folder::new("back");
        let log = folder.log();
        assert!(log.read().unwrap().entries.is_empty());
        assert!(!log.path().exists(), "looking made a file");
        log.add(&[entry("a"), entry("b")]).unwrap();
        log.add(&[entry("c")]).unwrap();
        let saved = log.read().unwrap();
        assert_eq!(saved.entries, [entry("a"), entry("b"), entry("c")]);
        assert_eq!(saved.unreadable, 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(log.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
    }

    #[test]
    fn a_damaged_or_newer_line_costs_only_itself() {
        let folder = Folder::new("damaged");
        let log = folder.log();
        log.add(&[entry("a")]).unwrap();
        let mut newer = entry("newer");
        newer.format = FORMAT + 1;
        log.add(&[newer]).unwrap();
        // The computer went off in the middle of a line.
        private_fs::append(log.path(), b"{\"format\":1,\"tested_at\":17\xff").unwrap();
        log.add(&[entry("b")]).unwrap();
        let saved = log.read().unwrap();
        assert_eq!(saved.entries, [entry("a"), entry("b")]);
        assert_eq!(saved.unreadable, 2);
    }

    fn curves(days: usize) -> TestCurves {
        let first: NaiveDate = "2024-01-02".parse().unwrap();
        let line = TestCurve {
            name: "quick".into(),
            return_pct: 1.5,
            fall_pct: 2.5,
            pct: vec![Some(1.0); days],
        };
        TestCurves {
            format: test_curves::FORMAT,
            days: first.iter_days().take(days).collect(),
            holding: None,
            index: None,
            strategy: line,
            years: Vec::new(),
            invested_pct: 50.0,
            no_trades: None,
            notes: Vec::new(),
        }
    }

    #[test]
    fn a_test_finds_its_own_curves_and_no_others() {
        let folder = Folder::new("curves");
        let log = folder.log();
        assert_eq!(log.curves(&entry("a")), None);
        assert!(!folder.0.exists(), "looking made a folder");
        log.save_curves(&entry("a"), &curves(3)).unwrap();
        assert_eq!(log.curves(&entry("a")), Some(curves(3)));
        assert_eq!(log.curves(&entry("b")), None);
        let mut later = entry("a");
        later.tested_at += 1;
        assert_eq!(log.curves(&later), None);
        // What a line says cannot lead out of the folder.
        let mut odd = entry("../../a");
        odd.strategy = "/etc/passwd".into();
        assert!(odd.key().len() == 32 && odd.key().bytes().all(|b| b.is_ascii_hexdigit()));
        // Damaged ones and those of a newer version are not there.
        let mut short = curves(3);
        short.days.pop();
        let mut newer = curves(3);
        newer.format += 1;
        for wrong in [short, newer] {
            log.save_curves(&entry("b"), &wrong).unwrap();
            assert_eq!(log.curves(&entry("b")), None);
        }
        let files: Vec<_> = std::fs::read_dir(log.curves_dir()).unwrap().collect();
        assert_eq!(files.len(), 2, "nothing half written is left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = log.curves_dir().join(format!("{}.json", entry("a").key()));
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
    }

    #[test]
    fn settings_tried_on_the_same_symbols_and_days_are_counted_for_each_test() {
        let mut other_days = entry("c");
        (other_days.from, other_days.to) = ("2025-01-01".into(), "2025-06-30".into());
        let mut both = entry("d");
        both.to = "2025-03-31".into();
        let mut other_symbol = entry("e");
        other_symbol.symbols = vec!["JNJ".into()];
        let mut turned = entry("b");
        turned.symbols.reverse();
        let all = [
            entry("a"),
            entry("a"),
            turned,
            other_days,
            both,
            other_symbol,
        ];
        assert_eq!(settings_tried(&all), [3, 3, 3, 2, 4, 1]);
        assert!(settings_tried(&[]).is_empty());
    }

    #[test]
    fn the_same_settings_again_count_once_and_not_against_themselves() {
        assert_eq!(count(&[]).settings, 0);
        assert_eq!(count(&[entry("now"), entry("now")]).tries, 1);
        let other = [entry("a"), entry("a"), entry("b"), entry("now")];
        assert_eq!(count(&other).settings, 2);
        assert_eq!(count(&other).tries, 3);
        // A new name or other costs do not make it another try. A new size or bar size does.
        let mut same = entry("now");
        same.strategy = "renamed".into();
        same.fill_model = FillModel::Fixed;
        same.dividends = false;
        assert_eq!(count(&[same]).settings, 0);
        // Nor does it whether orders fill at a price limit: that is how the test fills, and no rule of the strategy.
        let mut limits = entry("now");
        limits.fill_model = limits.fill_model.with_price_limits(false);
        assert_eq!(count(&[limits]).settings, 0);
        let mut size = entry("now");
        size.size = "2".into();
        let mut bars = entry("now");
        bars.resolution = "1w".into();
        assert_eq!(count(&[size, bars]).settings, 2);
    }

    #[test]
    fn only_the_same_symbols_and_an_overlapping_period_count() {
        let with = |change: fn(&mut TestEntry)| {
            let mut other = entry("a");
            change(&mut other);
            count(&[other]).settings
        };
        assert_eq!(with(|e| e.symbols.reverse()), 1);
        assert_eq!(with(|e| e.symbols.truncate(1)), 0);
        assert_eq!(with(|e| e.symbols.push("JNJ".into())), 0);
        assert_eq!(with(|e| e.to = "2024-01-02".into()), 1);
        assert_eq!(with(|e| e.from = "2024-12-31".into()), 1);
        assert_eq!(with(|e| e.to = "2024-01-01".into()), 0);
        assert_eq!(with(|e| e.from = "2025-01-01".into()), 0);
    }

    #[test]
    fn earlier_tests_weigh_as_much_as_strategies_compared_in_one_command() {
        let yearly = 252_f64.sqrt();
        let all = [
            returns(0.001),
            returns(0.0004),
            returns(-0.0005),
            vec![0.0; 250],
        ];
        let together = best_of(&all).unwrap().deflated_sharpe.unwrap();
        let saved: Vec<TestEntry> = ["a", "b", "never traded"]
            .iter()
            .zip(&all[1..])
            .map(|(name, returns)| {
                let mut entry = entry(name);
                let sharpe = return_moments(returns).map(|m| m.sharpe * yearly);
                entry.results.as_mut().unwrap().sharpe = sharpe;
                entry
            })
            .collect();
        let before = count(&saved);
        assert_eq!(before.tries, 4);
        assert!((before.deflated_sharpe.unwrap() - together).abs() < 1e-12);
        assert!(together < count(&[]).deflated_sharpe.unwrap());
        // Two strategies now and two before are four tries as well.
        let now = [entry("now"), entry("a")];
        let two = tested_before(&saved, &now, &all[..2], yearly);
        assert_eq!((two.settings, two.tries), (2, 4));
        assert!((two.deflated_sharpe.unwrap() - together).abs() < 1e-12);
    }

    #[test]
    fn a_figure_that_cannot_be_worked_out_is_left_out() {
        // The yearly ratio of one-minute bars has another scale, so it says nothing about the spread.
        let mut minutes = entry("a");
        minutes.resolution = "1m".into();
        let before = count(&[minutes]);
        assert_eq!((before.settings, before.deflated_sharpe), (1, None));
        // Nor does a test whose results were not kept. It is a try all the same.
        let before = count(&[entry("a").without_results()]);
        assert_eq!(
            (before.settings, before.tries, before.deflated_sharpe),
            (1, 2, None)
        );
        let known = [entry("a"), entry("b")];
        let more = [entry("a"), entry("b"), entry("c").without_results()];
        let [two, three] = [&known[..], &more].map(|saved| count(saved).deflated_sharpe.unwrap());
        assert!(three < two, "{three} {two}");
        let idle = tested_before(&[entry("a")], &[entry("now")], &[vec![0.0; 250]], 1.0);
        assert_eq!((idle.settings, idle.deflated_sharpe), (1, None));
    }

    #[test]
    fn the_command_names_how_orders_filled_when_that_is_not_the_usual_way() {
        let command = |fill_model: FillModel, fill_timing| {
            let command = TestCommand {
                fill_model,
                fill_timing,
                dividends: true,
                ..TestCommand::default()
            };
            let text = command.text();
            text.split_once(" --resolution '' ")
                .map_or("", |(_, rest)| rest)
                .to_string()
        };
        let usual = FillModel::default();
        let next = FillTiming::NextOpen;
        assert_eq!(command(usual, next), "");
        let off = usual.with_price_limits(false);
        assert_eq!(command(off, next), "--price-limits off");
        let less = FillModel::from_options(None, Some("5%"), next).unwrap();
        assert_eq!(
            command(less.with_price_limits(false), next),
            "--max-volume 5% --price-limits off"
        );
        assert_eq!(command(FillModel::Fixed, next), "--slippage fixed");
        // Fills at the close never look at limits.
        assert_eq!(command(off, FillTiming::SameClose), "--fill close");
    }

    #[test]
    fn a_name_cannot_break_out_of_the_command() {
        let command = TestCommand {
            strategy: "my $(rm x)'s.toml".into(),
            symbols: vec!["AAPL".into()],
            from: Some("2024-01-02".into()),
            to: "2024-12-31".into(),
            resolution: "1h".into(),
            dividends: true,
            size: Some("5%".into()),
            cash: Some(Decimal::from(50_000)),
            ..TestCommand::default()
        };
        assert_eq!(
            command.text(),
            "stockwise backtest 'my $(rm x)'\\''s.toml' --symbols AAPL --from 2024-01-02 \
             --to 2024-12-31 --resolution 1h --size 5% --cash 50000"
        );
    }

    #[test]
    fn old_lines_without_index_read_with_index_unknown_and_new_lines_keep_it() {
        let old = serde_json::json!({
            "format": 1, "tested_at": 1_798_000_000, "by": "cli", "strategy": "sma-cross",
            "settings": "sma_cross fast=5 slow=20", "settings_hash": "old", "size": "1",
            "symbols": ["AUTO:AAPL"], "from": "2024-01-02", "to": "2024-12-31",
            "resolution": "1d", "source": "yahoo", "charges": "us-zero",
            "fill_timing": "next-open", "fill_model": {"name": "fixed"}, "dividends": true,
            "currency": "USD", "initial_cash": "100000", "version": "0.9.0",
            "results": {"return_pct": 5.0, "hold_pct": 9.0, "sharpe": 0.4, "trades": 2}
        });
        let parsed: TestEntry = serde_json::from_value(old).unwrap();
        assert_eq!(parsed.index(), None);
        let view = SavedTest::from_entry(&parsed);
        assert_eq!(view.index, None);
        assert_eq!(view.vs_holding, Some(VsHolding::Lost));
        assert!(!view.is_basket);
        assert_eq!(view.basket_note(), None);

        let mut with_index = entry("with-index");
        let results = with_index.results.as_mut().unwrap();
        results.index = Some("^SP500TR".into());
        results.index_pct = Some(14.2);
        let json = serde_json::to_string(&with_index).unwrap();
        let back: TestEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.index(),
            Some(SavedIndex {
                symbol: "^SP500TR".into(),
                name: "S&P 500 with dividends".into(),
                return_pct: 14.2,
            })
        );
        // Without results (e.g. Massive prices), index is dropped too.
        assert_eq!(back.without_results().index(), None);
    }

    #[test]
    fn lookup_returns_newest_test_for_share_by_strategy_and_marks_baskets() {
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let msft: InstrumentId = "MSFT".parse().unwrap();
        let nvda: InstrumentId = "NVDA".parse().unwrap();

        let folder = Folder::new("lookup");
        let log = folder.log();
        assert_eq!(log.last_test_for(&aapl, None).unwrap(), None);
        assert!(log.last_tests_by_strategy(&aapl).unwrap().is_empty());
        assert!(!folder.0.exists(), "looking made a file");

        let mut t1 = entry("s1");
        t1.strategy = "sma-cross".into();
        t1.tested_at = 100;
        t1.symbols = vec![share(&aapl)];
        t1.from = "2023-01-01".into();
        t1.to = "2023-12-31".into();
        t1.results.as_mut().unwrap().return_pct = 8.0;
        t1.results.as_mut().unwrap().hold_pct = Some(12.0);
        t1.results.as_mut().unwrap().index = Some("^GSPC".into());
        t1.results.as_mut().unwrap().index_pct = Some(10.0);

        let mut t2 = entry("s2");
        t2.strategy = "sma-cross".into();
        t2.tested_at = 200;
        t2.symbols = vec![share(&aapl), share(&msft)];
        t2.from = "2024-01-01".into();
        t2.to = "2024-12-31".into();
        t2.results.as_mut().unwrap().return_pct = 15.0;
        t2.results.as_mut().unwrap().hold_pct = Some(10.0);

        let mut t3 = entry("s3");
        t3.strategy = "breakout".into();
        t3.tested_at = 150;
        t3.symbols = vec![share(&aapl)];
        t3.results.as_mut().unwrap().return_pct = 10.0;
        t3.results.as_mut().unwrap().hold_pct = Some(10.02);

        log.add(&[t1, t2, t3]).unwrap();

        // Unknown share has no test.
        assert_eq!(log.last_test_for(&nvda, None).unwrap(), None);

        // Newest across all strategies is t2 (basket of 2).
        let newest = log.last_test_for(&aapl, None).unwrap().unwrap();
        assert_eq!(newest.strategy, "sma-cross");
        assert_eq!(newest.tested_at, 200);
        assert_eq!(
            (newest.from.as_str(), newest.to.as_str()),
            ("2024-01-01", "2024-12-31")
        );
        assert!(newest.is_basket);
        assert_eq!(newest.basket_size, 2);
        assert_eq!(
            newest.basket_note().as_deref(),
            Some("one of a basket of 2")
        );
        assert_eq!(newest.vs_holding, Some(VsHolding::Beat));
        assert_eq!(newest.index, None);

        // Filtering by strategy returns t3 (tied holding).
        let breakout = log.last_test_for(&aapl, Some("breakout")).unwrap().unwrap();
        assert_eq!(breakout.tested_at, 150);
        assert!(!breakout.is_basket);
        assert_eq!(breakout.vs_holding, Some(VsHolding::Tied));

        // By strategy list is newest first, one per strategy.
        let by_strategy = log.last_tests_by_strategy(&aapl).unwrap();
        assert_eq!(by_strategy.len(), 2);
        assert_eq!(by_strategy[0].strategy, "sma-cross");
        assert_eq!(by_strategy[1].strategy, "breakout");
        assert_eq!(VsHolding::compare(5.0, 9.0).label(), "lost to holding");
        assert_eq!(VsHolding::compare(12.0, 9.0).label(), "beat holding");
        assert_eq!(VsHolding::compare(9.0, 9.02).label(), "tied holding");
    }

    #[test]
    fn duplicate_symbols_in_one_test_do_not_make_it_a_basket() {
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let mut dup = entry("dup");
        dup.symbols = vec![share(&aapl), share(&aapl)];
        let view = SavedTest::from_entry(&dup);
        assert!(!view.is_basket);
        assert_eq!(view.basket_size, 1);
    }
}
