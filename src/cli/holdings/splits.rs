//! Imported shares after a split or a bonus issue. What is saved stays as the broker's file had it. Each time
//! the shares are shown they are corrected by the splits after the date of that file, so a newer file, which
//! has the new number already, is never corrected twice. Nothing is guessed: a split without a clear ratio, and
//! shares without a date, are named and left as they are.

use super::{Broker, Snapshot, folder, load, lot, note, snapshot_path};
use crate::cli::config::WorkspaceConfig;
use crate::cli::exchange_time::local_date;
use anyhow::{Context, Result};
use chrono::{Days, NaiveDate, NaiveTime};
use clap::ValueEnum;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;
use stockwise_bus::hours;
use stockwise_engine::returns::plain_name;
use stockwise_types::{InstrumentId, SplitRatio, private_fs};
use stockwise_venues::history::now_ns;
use stockwise_venues::{KeylessRouter, MarketFeed, VenueError};
use tokio::time::{Instant, error::Elapsed};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Longest a view waits for all answers, and for one. The next view asks for the rest.
const TIMEOUT: Duration = Duration::from_secs(10);
const ONE_TIMEOUT: Duration = Duration::from_secs(4);
/// How many shares are asked for at the same time.
const AT_ONCE: usize = 5;
/// How long after a split it is named for shares without a date, which can have the new number already.
const UNDATED_DAYS: u64 = 90;
/// New shares can arrive some days after the first session that trades them. A file from these days can have
/// the old number or the new one.
const CREDIT_DAYS: u64 = 4;

/// A split as it is kept in the cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Named {
    ex_ns: i64,
    /// New shares for how many old ones. `None` when the source names no clear ratio.
    ratio: Option<(i64, i64)>,
    /// There is a price of a new share. Until then every price is one of an old share.
    traded: bool,
}

/// What the price source said of one share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Answer {
    /// The first day that was asked for.
    from: NaiveDate,
    at_ns: i64,
    /// The oldest first.
    splits: Vec<Named>,
}

/// The answers of today and before, by the one name of each share. They can be asked for again at any time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Known(BTreeMap<String, Answer>);

fn key(id: &InstrumentId) -> String {
    id.canonical().to_string()
}

impl Known {
    /// Where the answers are kept.
    fn path() -> Option<PathBuf> {
        // A test must not write to the cache of the person who runs it.
        #[cfg(test)]
        return Some(crate::cli::account::shared("cache/holding-splits.json"));
        #[cfg(not(test))]
        stockwise_types::folders::cache_dir().map(|dir| dir.join("holding-splits.json"))
    }

    /// Those from before. A file that cannot be read is the same as none.
    fn saved(path: &Path) -> Self {
        let text = std::fs::read(path).ok();
        text.and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default()
    }

    /// Best effort: without the file they are asked for again.
    fn save(&self, path: &Path) {
        let new = path.with_extension(format!("{}.tmp", std::process::id()));
        let Ok(text) = serde_json::to_vec(self) else {
            return;
        };
        let saved = path
            .parent()
            .map_or(Ok(()), private_fs::create_dir_all)
            .and_then(|()| private_fs::write(&new, &text))
            .and_then(|()| std::fs::rename(&new, path));
        if saved.is_err() {
            let _ = std::fs::remove_file(&new);
        }
    }

    /// The answer about `id` from `from` on, unless there can be a newer one: a split shows with the first
    /// session of the new shares.
    fn fresh(&self, id: &InstrumentId, from: NaiveDate, now_ns: i64) -> Option<&Answer> {
        let answer = self.0.get(&key(id))?;
        let today = local_date(id, now_ns);
        let opened = hours::session_ns(id, i64::from(today.to_epoch_days()))
            .is_some_and(|session| (answer.at_ns..now_ns).contains(&session.start));
        let same_day = local_date(id, answer.at_ns) == today && answer.at_ns <= now_ns;
        let whole = answer.from <= from && answer.splits.iter().all(|s| s.traded);
        (same_day && !opened && whole).then_some(answer)
    }
}

/// Ask `feed` for the splits of `id` since `from`.
async fn ask(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    from: NaiveDate,
    now_ns: i64,
) -> Result<Answer, VenueError> {
    let midnight = from.and_time(NaiveTime::MIN).and_utc();
    let from_ns = midnight.timestamp_nanos_opt().unwrap_or(0) - DAY_NS;
    let history = feed.fetch_history(id, "1d", from_ns, now_ns).await?;
    let mut named = history.splits;
    named.retain(|s| s.ex_ns <= now_ns);
    named.sort_by_key(|s| s.ex_ns);
    let mut priced_ns = history.bars.last().map_or(i64::MIN, |b| b.open_ts_ns);
    if named.last().is_some_and(|s| s.ex_ns > priced_ns) {
        // On the first day there is no bar yet, and the last price can still be one of an old share.
        priced_ns = priced_ns.max(feed.fetch_quote(id).await?.ts_ns);
    }
    let splits = named.into_iter().map(|s| Named {
        ex_ns: s.ex_ns,
        ratio: s.ratio.map(|r| (r.new_shares(), r.old_shares())),
        traded: s.ex_ns <= priced_ns,
    });
    Ok(Answer {
        from,
        at_ns: now_ns,
        splits: splits.collect(),
    })
}

/// The shares whose splits matter, with the first day that does.
fn wanted(
    cfg: &WorkspaceConfig,
    imports: &[Snapshot],
    now_ns: i64,
) -> BTreeMap<InstrumentId, NaiveDate> {
    let mut wanted = BTreeMap::new();
    let mut add = |id: InstrumentId, as_of: Option<NaiveDate>| {
        // A coin is never split.
        if id.is_crypto_pair() {
            return;
        }
        let from = match as_of {
            Some(day) => day - Days::new(CREDIT_DAYS),
            None => local_date(&id, now_ns) - Days::new(UNDATED_DAYS),
        };
        let first = wanted.entry(id).or_insert(from);
        *first = from.min(*first);
    };
    for import in imports {
        for held in &import.holdings {
            if let Ok(id) = held.symbol.parse() {
                add(id, import.as_of);
            }
        }
    }
    for lot in &cfg.lots {
        add(lot.symbol.clone(), None);
    }
    wanted
}

/// One of the shares to ask for, no longer than [`ONE_TIMEOUT`] and not after `until`. The inner error is what the
/// price source said, and the outer one that there was no time.
async fn ask_in_time(
    feed: &dyn MarketFeed,
    share: Option<&(InstrumentId, NaiveDate)>,
    until: Instant,
    now_ns: i64,
) -> Option<Result<Result<Answer, VenueError>, Elapsed>> {
    let (id, from) = share?;
    let own = until.min(Instant::now() + ONE_TIMEOUT);
    Some(tokio::time::timeout_at(own, ask(feed, id, *from, now_ns)).await)
}

/// Add the answers about `shares` to what is `known`, a few at a time. Returns whether there are any, and why some
/// are missing.
async fn look(
    feed: &dyn MarketFeed,
    known: &mut Known,
    shares: &[(InstrumentId, NaiveDate)],
    now_ns: i64,
) -> (bool, Option<String>) {
    let until = Instant::now() + TIMEOUT;
    let (mut changed, mut failure) = (false, None);
    for some in shares.chunks(AT_ONCE) {
        let one = |n: usize| ask_in_time(feed, some.get(n), until, now_ns);
        let (a, b, c, d, e) = tokio::join!(one(0), one(1), one(2), one(3), one(4));
        let mut down = false;
        for ((id, _), asked) in some.iter().zip([a, b, c, d, e].into_iter().flatten()) {
            match asked {
                Ok(Ok(answer)) => {
                    known.0.insert(key(id), answer);
                    changed = true;
                }
                Ok(Err(why)) => {
                    failure.get_or_insert_with(|| why.to_string());
                    // Without a connection the others fail too.
                    down |= matches!(
                        why,
                        VenueError::Http(_) | VenueError::Disconnected(_) | VenueError::Timeout(_)
                    );
                }
                Err(_) => {
                    failure.get_or_insert_with(|| "the price source is slow".to_string());
                }
            }
        }
        if down || Instant::now() >= until {
            break;
        }
    }
    (changed, failure)
}

/// A split for the user: `2 for 1 on 2026-12-10`.
fn said(id: &InstrumentId, split: &Named) -> String {
    let on = local_date(id, split.ex_ns);
    match split.ratio {
        Some((new, old)) => format!("{new} for {old} on {on}"),
        None => format!("without a clear ratio on {on}"),
    }
}

fn number(value: Decimal) -> String {
    value.round_dp(4).normalize().to_string()
}

/// Quantity and average cost in the shares of today, and what the user has to know. `None` for shares that
/// stay as they are.
type Corrected = (Option<(Decimal, Decimal)>, Option<String>);

/// Correct `quantity` shares that cost `average` each, as the file of `broker` from `as_of` has them.
fn correct(
    id: &InstrumentId,
    broker: Broker,
    as_of: NaiveDate,
    (quantity, average): (Decimal, Decimal),
    splits: &[Named],
) -> Corrected {
    let (name, broker) = (plain_name(id), broker.name());
    let on = |split: &Named| local_date(id, split.ex_ns);
    let (before, later): (Vec<&Named>, Vec<&Named>) = splits.iter().partition(|s| on(s) <= as_of);
    if let Some(unclear) = later.iter().find(|s| s.ratio.is_none()) {
        return (
            None,
            Some(format!(
                "{name}: the number of shares changed {}, after your {broker} file of {as_of}, as after a \
                 demerger. Nothing was corrected; import a new file",
                said(id, unclear)
            )),
        );
    }
    let mut now = (quantity, average);
    let mut done = Vec::new();
    for split in later.iter().filter(|s| s.traded) {
        let ratio = split
            .ratio
            .and_then(|(new, old)| SplitRatio::try_new(new.into(), old.into()));
        let next = ratio.and_then(|r| Some((r.qty(now.0)?, r.price(now.1)?)));
        let Some(next) = next else {
            return (
                None,
                Some(format!(
                    "{name}: its split {} cannot be applied to {} shares; import a new file",
                    said(id, split),
                    number(quantity)
                )),
            );
        };
        now = next;
        done.push(said(id, split));
    }
    if !done.is_empty() {
        let fraction = if now.0.fract().is_zero() || !quantity.fract().is_zero() {
            ""
        } else {
            ". Your broker pays out the fraction, so its next file has fewer"
        };
        let coming: Vec<String> = later
            .iter()
            .filter(|s| !s.traded)
            .map(|s| said(id, s))
            .collect();
        let pending = if coming.is_empty() {
            String::new()
        } else {
            format!(
                ". Also split or bonus issue {}. Its new number shows once the new shares have a price",
                coming.join(", then ")
            )
        };
        let text = format!(
            "{name}: split or bonus issue {}, after your {broker} file of {as_of}. {} shares at {} are shown as {} \
             at {}{fraction}{pending}",
            done.join(", then "),
            number(quantity),
            number(average),
            number(now.0),
            number(now.1)
        );
        return (Some(now), Some(text));
    }
    let named = if let Some(coming) = later.first() {
        format!(
            "{name}: split or bonus issue {}. Its new number shows once the new shares have a price",
            said(id, coming)
        )
    } else if let Some(near) = before
        .iter()
        .rfind(|s| on(s) + Days::new(CREDIT_DAYS) >= as_of)
    {
        format!(
            "{name}: split or bonus issue {}, and your {broker} file is of {as_of}. New shares can arrive some days \
             later, so compare {} shares with your broker, and import a new file if they are not the new number",
            said(id, near),
            number(quantity)
        )
    } else {
        return (None, None);
    };
    (None, Some(named))
}

/// What to say of shares without a date. They are not corrected.
fn undated(
    id: &InstrumentId,
    from: NaiveDate,
    whose: &str,
    todo: &str,
    splits: &[Named],
) -> Option<String> {
    let recent = splits.iter().filter(|s| local_date(id, s.ex_ns) >= from);
    let recent: Vec<String> = recent.map(|s| said(id, s)).collect();
    (!recent.is_empty()).then(|| {
        format!(
            "{}: split or bonus issue {}. {whose} no date, so nothing was corrected. If it is from before that, {todo}",
            plain_name(id),
            recent.join(", then ")
        )
    })
}

/// What an AI app may know of an import, whose own notes name what the file has.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::cli) struct ImportDay {
    pub(in crate::cli) as_of: Option<NaiveDate>,
    /// Shares without a symbol, which are not shown.
    pub(in crate::cli) left_out: usize,
}

/// The settings with every imported share, and what the user has to know.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::cli) struct Shown {
    pub(in crate::cli) cfg: WorkspaceConfig,
    /// How old each import is, and what no total counts.
    pub(in crate::cli) dates: Vec<String>,
    /// The same without words.
    pub(in crate::cli) days: Vec<ImportDay>,
    /// What was corrected, and what was not and why.
    pub(in crate::cli) splits: Vec<String>,
    /// The shares that these lines are about, and whether their number was corrected.
    pub(in crate::cli) split: Vec<(InstrumentId, bool)>,
    /// Shares of which it is not known whether they were split since.
    pub(in crate::cli) unknown: Vec<String>,
}

impl Shown {
    /// What there is to say about splits, with `failure`, the reason why something is not known.
    pub(in crate::cli) fn changes(&self, failure: Option<&str>) -> Vec<String> {
        let mut changes = self.splits.clone();
        if !self.unknown.is_empty() {
            let why = failure.map_or(String::new(), |why| format!(" ({why})"));
            changes.push(format!(
                "it is not known whether these shares were split since your file: {}{why}",
                self.unknown.join(", ")
            ));
        }
        changes
    }
}

/// The settings with the imported shares, how old each import is, and what there is to say about splits.
pub(in crate::cli) type Imported = (WorkspaceConfig, Vec<String>, Vec<String>);

/// Every import that is saved in `folder`.
pub(super) fn saved(folder: &Path) -> Result<Vec<Snapshot>> {
    let all = Broker::value_variants().iter();
    all.filter_map(|broker| load(folder, *broker).transpose())
        .collect()
}

/// The shares of `imports`, which are saved in `folder`, added to the typed ones and corrected by what is
/// `known`. Both the shares and the notes are from one read of the files.
pub(super) fn shown(
    folder: &Path,
    cfg: &WorkspaceConfig,
    imports: Vec<Snapshot>,
    known: &Known,
    now_ns: i64,
) -> Result<Shown> {
    let mut out = Shown {
        cfg: cfg.clone(),
        dates: Vec::new(),
        days: Vec::new(),
        splits: Vec::new(),
        split: Vec::new(),
        unknown: Vec::new(),
    };
    let today = |id: &InstrumentId| local_date(id, now_ns);
    let splits = |id: &InstrumentId| known.0.get(&key(id)).map(|answer| &answer.splits[..]);
    let recent = |id: &InstrumentId| today(id) - Days::new(UNDATED_DAYS);
    for mut import in imports {
        let broker = import.broker;
        out.dates.push(note(&import));
        out.days.push(ImportDay {
            as_of: import.as_of,
            left_out: import.left_out.len(),
        });
        for held in &mut import.holdings {
            let damaged = || format!("`{}` is damaged", snapshot_path(folder, broker).display());
            let mut lot = lot(held).with_context(damaged)?;
            let id = &lot.symbol;
            let covered = known.0.get(&key(id)).is_some_and(|answer| {
                import.as_of.is_none_or(|day| answer.from <= day)
                    && local_date(id, answer.at_ns) >= today(id)
            });
            if !covered && !id.is_crypto_pair() && !out.unknown.contains(&plain_name(id)) {
                out.unknown.push(plain_name(id));
            }
            let splits = splits(id).unwrap_or_default();
            let mut corrected = false;
            let said = if let Some(day) = import.as_of {
                let own = (held.quantity, held.average_price);
                let (now, said) = correct(id, broker, day, own, splits);
                corrected = now.is_some();
                if let Some((quantity, average)) = now {
                    (held.quantity, held.average_price) = (quantity, average);
                }
                said
            } else {
                let whose = format!("Your {} file has", broker.name());
                undated(id, recent(id), &whose, "import a new one", splits)
            };
            if said.is_some() {
                out.split.push((id.clone(), corrected));
            }
            out.splits.extend(said);
            lot = super::lot(held).with_context(damaged)?;
            out.cfg.lots.push(lot);
        }
    }
    for typed in &cfg.lots {
        let id = &typed.symbol;
        let splits = splits(id).unwrap_or_default();
        let todo = "change its `qty` and `unit_cost`";
        let whose = "Your typed `[[lots]]` entry has";
        let said = undated(id, recent(id), whose, todo, splits);
        // Several lots of one share need one line.
        if let Some(said) = said.filter(|said| !out.splits.contains(said)) {
            out.split.push((id.clone(), false));
            out.splits.push(said);
        }
    }
    Ok(out)
}

/// [`shown`] with answers of today from `feed`, which are kept in the file `cache`, and why some are missing.
/// `tell` is called before the feed is asked for anything.
async fn asked(
    feed: &dyn MarketFeed,
    folder: &Path,
    cache: Option<&Path>,
    cfg: &WorkspaceConfig,
    now_ns: i64,
    tell: impl FnOnce(),
) -> Result<(Shown, Option<String>)> {
    let imports = saved(folder)?;
    let mut known = cache.map(Known::saved).unwrap_or_default();
    let mut shares: Vec<_> = wanted(cfg, &imports, now_ns).into_iter().collect();
    shares.retain(|(id, from)| known.fresh(id, *from, now_ns).is_none());
    if !shares.is_empty() {
        tell();
    }
    let (changed, failure) = look(feed, &mut known, &shares, now_ns).await;
    if let Some(cache) = cache.filter(|_| changed) {
        known.save(cache);
    }
    Ok((shown(folder, cfg, imports, &known, now_ns)?, failure))
}

/// The shares of each broker's import, in the shares of today, and why something about splits is not known. It
/// uses the saved answers and saves none, so it changes no file.
pub(super) async fn by_broker(
    feed: &dyn MarketFeed,
    folder: &Path,
    now_ns: i64,
) -> Result<ByBroker> {
    let known = Known::path().map(|path| Known::saved(&path));
    by_broker_from(feed, folder, known.unwrap_or_default(), now_ns).await
}

/// The shares of each import, and why something is missing.
type ByBroker = (Vec<(Broker, Shown)>, Option<String>);

async fn by_broker_from(
    feed: &dyn MarketFeed,
    folder: &Path,
    mut known: Known,
    now_ns: i64,
) -> Result<ByBroker> {
    let imports = saved(folder)?;
    let none = WorkspaceConfig::default();
    let mut shares: Vec<_> = wanted(&none, &imports, now_ns).into_iter().collect();
    shares.retain(|(id, from)| known.fresh(id, *from, now_ns).is_none());
    // An answer from before today's open does not count when no new one comes.
    for (id, _) in &shares {
        known.0.remove(&key(id));
    }
    let (_, failure) = look(feed, &mut known, &shares, now_ns).await;
    let all = imports.into_iter().map(|import| {
        let broker = import.broker;
        let mut shown = shown(folder, &none, vec![import], &known, now_ns)?;
        // A split whose new shares have no price yet is still to come, also after an earlier one that counts.
        for lot in &shown.cfg.lots {
            let answer = known.0.get(&key(&lot.symbol));
            if answer.is_some_and(|answer| answer.splits.iter().any(|s| !s.traded)) {
                shown.split.push((lot.symbol.clone(), false));
            }
        }
        Ok((broker, shown))
    });
    Ok((all.collect::<Result<_>>()?, failure))
}

/// The settings with every imported share added to the typed `[[lots]]`, in the shares of today, and what the
/// user has to know of them. Asks the price source once a day for each share, which can take some seconds, and
/// says so in a terminal unless it is `quiet`.
pub(in crate::cli) async fn imported(cfg: &WorkspaceConfig, quiet: bool) -> Result<Imported> {
    let feed = KeylessRouter::new().context("failed to initialize the price feed")?;
    let tell = || {
        if !quiet && std::io::stderr().is_terminal() {
            eprintln!("looking for splits of your shares");
        }
    };
    let cache = Known::path();
    let folder = folder()?;
    let (shown, failure) = asked(&feed, &folder, cache.as_deref(), cfg, now_ns(), tell).await?;
    let changes = shown.changes(failure.as_deref());
    Ok((shown.cfg, shown.dates, changes))
}

/// [`imported`] from `folder` for an AI app.
pub(in crate::cli) async fn imported_for_ai(folder: &Path, cfg: &WorkspaceConfig) -> Result<Shown> {
    let feed = KeylessRouter::new().context("failed to initialize the price feed")?;
    let cache = Known::path();
    let (shown, _) = asked(&feed, folder, cache.as_deref(), cfg, now_ns(), || ()).await?;
    Ok(shown)
}

/// The same with the answers that are saved already, for a view that must not wait.
pub(in crate::cli) fn imported_so_far(cfg: &WorkspaceConfig) -> Result<Shown> {
    let folder = folder()?;
    let known = Known::path().map(|path| Known::saved(&path));
    let known = known.unwrap_or_default();
    shown(&folder, cfg, saved(&folder)?, &known, now_ns())
}

#[cfg(test)]
#[path = "splits_tests.rs"]
mod tests;
