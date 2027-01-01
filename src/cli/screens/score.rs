//! `screen score`: whether symbols with a high rank did better than the rest of the same list.
//!
//! Two records that are never mixed: the past, tested again on a list that somebody chose today, and the saved screens,
//! which nobody could choose afterwards.

use super::output::plural;
use super::{List, ScoreArgs, check, lists, rule, saved};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::figures::{self, Own, Sources};
use crate::cli::history::{DAY_NS, clear_progress, date_range, now_ns};
use crate::cli::report::short;
use crate::cli::signals::past::Past;
use crate::cli::signals::prices::{KIND, day_text};
use crate::cli::signals::{csv_line, wrapped};
use crate::cli::{OutputFormat, paper, references, symbols};
use anyhow::{Result, bail};
use chrono::{DateTime, NaiveDate};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use stockwise_engine::benchmark::is_crypto;
use stockwise_engine::screen_score::{
    GroupRecord, MIN_PERIODS, MIN_SYMBOLS, NEEDED, RankRecord, RankVerdict, Ranking, past_rankings,
    rank_record, saved_rankings,
};
use stockwise_engine::{PriceList, SavedScreen, SharePrices, TomlStrategySpec, lead_bars};
use stockwise_types::{Currency, InstrumentId, MarketEvent};
use stockwise_vault::Vault;
use stockwise_venues::history::{saved_dividends, warmup_lead_ns};
use stockwise_venues::{KeylessRouter, MarketFeed, TimeFrame};

/// How far back the past is tested: 5 years.
const TESTED_DAYS: i64 = 1826;
/// From this part of the best group on, one industry is named.
const MOST: f64 = 0.5;

/// One of the two records.
pub(super) struct Record {
    pub found: RankRecord,
    /// The industry that made up most of the best group, and how much of it.
    pub industry: Option<(String, f64)>,
}

/// Everything that is shown.
pub(super) struct Scored {
    pub spec: TomlStrategySpec,
    pub list: String,
    pub list_kind: &'static str,
    pub currency: Currency,
    /// `month` for a rule that chooses every month.
    pub every: &'static str,
    pub past: Record,
    /// `None` without a saved screen of this rule and list.
    pub saved: Option<Record>,
    pub warnings: Vec<String>,
}

/// What the scoring needs besides the rule and the list.
pub(super) struct Ground<'a> {
    pub feed: &'a dyn MarketFeed,
    pub vault: &'a Vault,
    pub sources: Sources<'a>,
    pub charges: PriceList,
    /// All saved screens.
    pub saved: &'a [SavedScreen],
    pub from_ns: i64,
}

pub(super) async fn run(
    cfg: &WorkspaceConfig,
    args: &ScoreArgs,
    format: OutputFormat,
) -> Result<()> {
    let typed = symbols::settle(&args.symbols, symbols::chooser(format)).await?;
    let file: Vec<_> = args.file.iter().cloned().collect();
    let group: Vec<_> = args.group.iter().cloned().collect();
    let found = lists(cfg, (&file, &group, false), &typed)?;
    let [list] = &found[..] else {
        bail_invalid!("`screen score` takes one list");
    };
    let spec = rule(&args.strategy)?;
    if spec.rank_by.is_none() {
        bail_invalid!("the file has no `rank_by`, so there is no ranking to score");
    }
    check(&spec, &found)?;
    let own = Own::needed_by([&spec])?;
    figures::check(&spec, &list.ids, cfg.sec_contact.as_deref(), &own)?;
    let now_ns = now_ns();
    let from_ns = date_range(args.from.as_deref(), None)?
        .0
        .unwrap_or((now_ns.div_euclid(DAY_NS) - TESTED_DAYS) * DAY_NS);
    if from_ns > now_ns {
        bail_invalid!("`--from` is in the future");
    }
    let (vault, feed) = (Vault::open(&paper::vault_dir())?, KeylessRouter::new()?);
    let edgar = figures::edgar(cfg.sec_contact.as_deref())?;
    let ground = Ground {
        feed: &feed,
        vault: &vault,
        sources: Sources {
            feed: &feed,
            edgar: edgar.as_ref(),
            own: &own,
            cache: figures::cache(),
            now_ns,
        },
        charges: cfg.charges,
        saved: &saved()?,
        from_ns,
    };
    let scored = score(spec, list, &ground).await?;
    for warning in &scored.warnings {
        eprintln!("warning: {warning}");
    }
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&json(&scored))?),
        OutputFormat::Csv => print!("{}", csv(&scored)),
        OutputFormat::Human => print!("{}", human(&scored)),
    }
    Ok(())
}

/// Load the prices of the list and of every symbol in its saved screens, and judge both records.
pub(super) async fn score(
    spec: TomlStrategySpec,
    list: &List,
    ground: &Ground<'_>,
) -> Result<Scored> {
    let hash = spec.signal_settings().1;
    let of_list = |one: &&SavedScreen| Some(one.list_kind) == list.kind && one.list == list.name;
    let of_list: Vec<&SavedScreen> = ground.saved.iter().filter(of_list).collect();
    let own: Vec<&SavedScreen> = of_list
        .iter()
        .copied()
        .filter(|one| one.settings_hash == hash)
        .collect();
    // Each other rule that was screened on this list is one more try.
    let others: BTreeSet<&str> = of_list
        .iter()
        .map(|one| one.settings_hash.as_str())
        .collect();
    let others = others.len() - usize::from(!own.is_empty());

    let today: Vec<InstrumentId> = list.ids.iter().map(InstrumentId::canonical).collect();
    let rows = own
        .iter()
        .flat_map(|one| &one.rows)
        .map(|row| row.symbol.clone());
    let all = InstrumentId::one_per_listing(today.iter().cloned().chain(rows).collect());
    let lead_ns = warmup_lead_ns(lead_bars(spec.warmup_bars()), KIND);
    // `--from` is about the past. The saved screens need the prices from the first one on.
    let first = own.iter().map(|one| one.made_at_ns - DAY_NS).min();
    let from_ns = first.map_or(ground.from_ns, |first| first.min(ground.from_ns));
    let (prices, mut warnings) = load(ground, &all, from_ns - lead_ns).await;
    let currencies: BTreeSet<Currency> = prices
        .keys()
        .filter_map(|id| id.quote_currency().ok())
        .collect();
    let currency = match currencies.len() {
        0 => bail_invalid!("there are no prices of these symbols"),
        1 => currencies.first().copied().unwrap_or(Currency::USD),
        _ => bail_invalid!(
            "{} has symbols in several currencies; use a list for each",
            list.name
        ),
    };

    let listed: BTreeMap<InstrumentId, SharePrices> = (today.iter())
        .filter_map(|id| Some((id.clone(), prices.get(id)?.clone())))
        .collect();
    let ids: Vec<InstrumentId> = listed.keys().cloned().collect();
    let spec = spec.with_symbols(&ids);
    let events: Vec<MarketEvent> = (listed.values())
        .flat_map(|share| {
            let first = share
                .bars
                .iter()
                .find(|bar| bar.open_ts_ns >= ground.from_ns);
            first
                .into_iter()
                .chain(share.bars.last())
                .cloned()
                .map(MarketEvent::Bar)
        })
        .collect();
    let ready = references::load(spec, ground.feed, ground.vault, TimeFrame::D1, &events).await?;
    warnings.extend(ready.warnings);
    let shares = listed
        .iter()
        .map(|(id, share)| (id, &share.bars[..], ground.vault));
    let (spec, about) = figures::load(ready.spec, KIND, shares, &ground.sources).await?;
    warnings.extend(about.warnings());

    let Some(every) = spec.every else {
        bail_invalid!("the file needs `every`, such as every = \"month\"");
    };
    let past = past_rankings(&spec, &listed, ground.from_ns)?;
    let nearby = nearby(&spec, &listed, ground.from_ns)?;
    let record = |found: RankRecord| Record {
        industry: industry(&found, &about.industries),
        found,
    };
    let past = record(rank_record(&past, &nearby, others, &listed, currency));
    let saved = (!own.is_empty()).then(|| {
        let rankings = saved_rankings(&own, every);
        // Nobody could tune these afterwards, but the best of several rules is still the best by luck.
        record(rank_record(&rankings, &[], others, &prices, currency))
    });
    Ok(Scored {
        list: list.name.clone(),
        list_kind: list.kind.map_or("symbols", |kind| kind.key()),
        currency,
        every: every.label(),
        past,
        saved,
        warnings,
        spec,
    })
}

/// The choices of nearby settings with the same periods, worked out side by side.
fn nearby(
    spec: &TomlStrategySpec,
    prices: &BTreeMap<InstrumentId, SharePrices>,
    from_ns: i64,
) -> Result<Vec<Vec<Ranking>>> {
    let all = spec.parameter_neighbourhood();
    let others: Vec<_> = all
        .iter()
        .skip(1)
        .filter(|one| one.every == spec.every)
        .collect();
    let at_once = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    let mut found = Vec::with_capacity(others.len());
    for some in others.chunks(at_once) {
        let some: Vec<_> = std::thread::scope(|scope| {
            let work = some
                .iter()
                .map(|one| scope.spawn(|| past_rankings(one, prices, from_ns)));
            let work: Vec<_> = work.collect();
            work.into_iter().map(|one| one.join()).collect()
        });
        for one in some {
            match one {
                Ok(rankings) => found.push(rankings?),
                Err(_) => bail!("a nearby setting could not be tested"),
            }
        }
    }
    Ok(found)
}

/// The bars of `ids` from `from_ns` on. Saved ones are good enough: a symbol that left the market has
/// no others.
async fn load(
    ground: &Ground<'_>,
    ids: &[InstrumentId],
    from_ns: i64,
) -> (BTreeMap<InstrumentId, SharePrices>, Vec<String>) {
    let (mut past, mut prices) = (Past::default(), BTreeMap::new());
    let range = (from_ns, ground.sources.now_ns);
    let mut no_dividends: Vec<InstrumentId> = Vec::new();
    let several = ids.len() > 1 && std::io::stderr().is_terminal();
    for (n, id) in ids.iter().enumerate() {
        if several {
            eprint!(
                "\r\x1b[K{} of {}: {} ",
                n + 1,
                ids.len(),
                short(&id.to_string())
            );
        }
        let mut bars = past.load(ground.feed, ground.vault, id, range).await;
        if bars.is_empty() {
            bars = ground
                .vault
                .read_bars(id, KIND, range.0, range.1)
                .unwrap_or_default();
        }
        let Some(first) = bars.first() else { continue };
        let id = first.instrument.canonical();
        let id = first
            .instrument
            .unit()
            .map_or_else(|| id.clone(), |unit| id.clone().with_unit(unit));
        let cost_model = ground.charges.for_instrument(&id);
        let pays = !is_crypto(&cost_model) && !id.symbol().starts_with('^');
        let (dividends, complete) = if pays {
            saved_dividends(ground.vault, &id, KIND, &bars).unwrap_or_default()
        } else {
            (Vec::new(), true)
        };
        if !complete {
            no_dividends.push(id.clone());
        }
        let share = SharePrices {
            bars,
            dividends,
            index: None,
            cost_model,
        };
        prices.insert(id, share);
    }
    clear_progress();
    let warnings = past.not_updated.iter().take(5).map(|(id, why)| {
        format!(
            "{} could not be updated ({why}), so what is saved counts",
            short(&id.to_string())
        )
    });
    let mut warnings: Vec<String> = warnings.collect();
    if past.not_updated.len() > 5 {
        warnings.push(format!(
            "the same for {} more symbols",
            past.not_updated.len() - 5
        ));
    }
    if !no_dividends.is_empty() {
        let named = names(no_dividends.iter().take(5).map(Name));
        let more = match no_dividends.len() {
            0..=5 => String::new(),
            n => format!(" and {} more", n - 5),
        };
        warnings.push(format!(
            "the dividends of {named}{more} are not known for all days, and those that are missing do not count"
        ));
    }
    (prices, warnings)
}

/// The industry that made up most of the best group, when that of most of its symbols is known.
fn industry(found: &RankRecord, known: &BTreeMap<InstrumentId, String>) -> Option<(String, f64)> {
    let all: usize = found.best.values().sum();
    let mut by_industry: BTreeMap<&str, usize> = BTreeMap::new();
    for (id, periods) in &found.best {
        if let Some(name) = known.get(id) {
            *by_industry.entry(name).or_default() += periods;
        }
    }
    let (name, most) = by_industry
        .into_iter()
        .max_by_key(|(_, periods)| *periods)?;
    let part = most as f64 / all as f64;
    (part >= MOST).then(|| (name.to_string(), part))
}

fn day(ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ns).date_naive()
}

fn percent(value: f64) -> String {
    // Adding zero turns -0.0 into 0.0.
    format!("{:.1}%", (value * 10.0).round() / 10.0 + 0.0)
}

fn group_name(n: usize, of: usize) -> String {
    match n {
        0 => "Best".into(),
        n if n + 1 == of => "Last".into(),
        n => format!("Group {}", n + 1),
    }
}

/// What a record proves, in a sentence.
fn verdict(record: &Record, every: &str) -> String {
    let found = &record.found;
    let score = found.confidence.map_or(0.0, |c| c * 100.0);
    let tries = plural(found.tries, "setting");
    let tried = format!(
        "score {score:.0}, needs {:.0}, counting {tries}",
        NEEDED * 100.0
    );
    let points = found.points.unwrap_or_default();
    match found.verdict {
        RankVerdict::TooFew => format!(
            "Too few to judge: {} finished so far with at least {MIN_SYMBOLS} symbols that passed, and it needs {MIN_PERIODS}.",
            plural(found.periods, every)
        ),
        RankVerdict::NoProof if points > 0.0 => format!(
            "No proof that a high rank did better than the rest of your list. The best group was {points:.1} points a {every} \
             ahead after charges, and that can be luck ({tried})."
        ),
        RankVerdict::NoProof => format!(
            "No proof that a high rank did better than the rest of your list. The best group was {:.1} points a {every} \
             behind after charges.",
            points.abs()
        ),
        RankVerdict::Ahead => format!(
            "The best group was {points:.1} points a {every} ahead of your list after charges, more than luck easily \
             explains ({tried}). That is about these days only, and no promise for later ones."
        ),
    }
}

fn names(ids: impl Iterator<Item = impl AsRef<InstrumentId>>) -> String {
    let names: Vec<String> = ids.map(|id| short(&id.as_ref().to_string())).collect();
    names.join(", ")
}

fn block(title: &str, record: &Record, every: &str) -> String {
    let found = &record.found;
    let mut out = wrapped("", title);
    let of = found.groups.len();
    let groups = found
        .groups
        .iter()
        .enumerate()
        .map(|(n, group)| (group_name(n, of), group));
    let rows: Vec<(String, &GroupRecord)> = groups
        .chain(
            found
                .list
                .iter()
                .map(|list| ("The whole list".into(), list)),
        )
        .collect();
    if !rows.is_empty() {
        out.push_str(&format!(
            "\n  {:<14}  {:>7}  {:>9}  {:>13}  {}\n",
            format!("EACH {}", every.to_uppercase()),
            "SYMBOLS",
            "AVERAGE",
            "AFTER CHARGES",
            "AHEAD OF THE LIST"
        ));
        for (n, (name, row)) in rows.iter().enumerate() {
            let ahead = if n < of {
                format!("{} of {}", row.ahead, found.periods)
            } else {
                "-".into()
            };
            out.push_str(&format!(
                "  {name:<14}  {:>7.0}  {:>9}  {:>13}  {ahead}\n",
                row.symbols,
                percent(row.average_pct),
                percent(row.after_costs_pct)
            ));
        }
        out.push('\n');
    }
    out.push_str(&wrapped("  ", &verdict(record, every)));
    if let Some(overfit) = found.overfit {
        out.push_str(&wrapped(
            "  ",
            &format!(
                "Of the nearby settings, the one that was best in one half of the time was no better than the middle one in the \
                 other half in {:.0}% of the cases. 50% is what chance gives.",
                overfit * 100.0
            ),
        ));
    }
    if !found.few.is_empty() && found.points.is_some_and(|points| points > 0.0) {
        out.push_str(&wrapped(
            "  ",
            &format!(
                "Half of the lead or more came from {} alone.",
                names(found.few.iter().map(Name))
            ),
        ));
    }
    if let Some((name, part)) = &record.industry {
        out.push_str(&wrapped(
            "  ",
            &format!(
                "{:.0}% of the best group was from one industry: {name}.",
                part * 100.0
            ),
        ));
    }
    if !found.gone.is_empty() {
        out.push_str(&wrapped(
            "  ",
            &format!(
                "{} lost their prices on the way. Their last price counts, and they may have been worth less.",
                names(found.gone.iter().map(Name))
            ),
        ));
    }
    if found.too_small > 0 && found.periods > 0 {
        out.push_str(&wrapped(
            "  ",
            &format!(
                "Left out: {}, because too few symbols passed.",
                plural(found.too_small, every)
            ),
        ));
    }
    out
}

/// For [`names`].
struct Name<'a>(&'a InstrumentId);

impl AsRef<InstrumentId> for Name<'_> {
    fn as_ref(&self) -> &InstrumentId {
        self.0
    }
}

fn span(record: &Record) -> String {
    record.found.span_ns.map_or_else(String::new, |(from, to)| {
        format!(", {} to {}", day_text(day(from)), day_text(day(to)))
    })
}

pub(super) fn human(scored: &Scored) -> String {
    let Scored { past, every, .. } = scored;
    let mut out = wrapped(
        "",
        &format!(
            "{} on {}, {}: did a high rank do better than the rest of the list?",
            scored.spec.name, scored.list, scored.currency
        ),
    );
    out.push('\n');
    out.push_str(&block(
        &format!("The past, tested again{}", span(past)),
        past,
        every,
    ));
    out.push_str(&wrapped(
        "  ",
        "The list is from today. Shares that failed before are missing, and that can make a ranking look better than it was.",
    ));
    out.push('\n');
    match &scored.saved {
        Some(saved) => {
            out.push_str(&block(&format!("Your saved screens{}", span(saved)), saved, every));
            out.push_str(&wrapped("  ", "Nobody could choose these lists afterwards. This is the record that counts."));
        }
        None => out.push_str(&wrapped(
            "",
            "Your saved screens: none yet with this rule and list. `stockwise screen check` saves one, and from then on this \
             is the record that counts.",
        )),
    }
    out.push_str("\nOutput of a rule you chose. Not advice.\n");
    out
}

fn group_json(name: String, group: &GroupRecord) -> Value {
    json!({ "group": name, "symbols": group.symbols, "average_pct": group.average_pct,
        "after_costs_pct": group.after_costs_pct, "ahead": group.ahead })
}

const fn key(verdict: RankVerdict) -> &'static str {
    match verdict {
        RankVerdict::TooFew => "too_few",
        RankVerdict::NoProof => "no_proof",
        RankVerdict::Ahead => "ahead",
    }
}

fn record_json(record: &Record) -> Value {
    let found = &record.found;
    let of = found.groups.len();
    let groups = found.groups.iter().enumerate();
    json!({
        "verdict": key(found.verdict),
        "periods": found.periods,
        "too_small": found.too_small,
        "from": found.span_ns.map(|(from, _)| day(from)),
        "to": found.span_ns.map(|(_, to)| day(to)),
        "groups": groups.map(|(n, group)| group_json(group_name(n, of).to_lowercase(), group)).collect::<Vec<_>>(),
        "list": found.list.as_ref().map(|list| group_json("list".into(), list)),
        "points": found.points,
        "tries": found.tries,
        "confidence": found.confidence,
        "overfit": found.overfit,
        "few": found.few.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "gone": found.gone.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "industry": record.industry.as_ref().map(|(name, part)| json!({ "name": name, "part": part })),
    })
}

pub(super) fn json(scored: &Scored) -> Value {
    let (settings, settings_hash) = scored.spec.signal_settings();
    json!({
        "strategy": scored.spec.name,
        "settings": settings,
        "settings_hash": settings_hash,
        "list": scored.list,
        "list_kind": scored.list_kind,
        "currency": scored.currency.code(),
        "every": scored.every,
        "past": record_json(&scored.past),
        "saved": scored.saved.as_ref().map(record_json),
    })
}

pub(super) fn csv(scored: &Scored) -> String {
    let mut out =
        String::from("record,group,symbols,average_pct,after_costs_pct,ahead,periods,verdict\n");
    for (name, record) in [
        ("past", Some(&scored.past)),
        ("saved", scored.saved.as_ref()),
    ] {
        let Some(record) = record else { continue };
        let found = &record.found;
        let of = found.groups.len();
        let groups = found
            .groups
            .iter()
            .enumerate()
            .map(|(n, group)| (group_name(n, of).to_lowercase(), group));
        for (group, row) in groups.chain(found.list.iter().map(|list| ("list".to_string(), list))) {
            out.push_str(&csv_line(&[
                json!(name),
                json!(group),
                json!(row.symbols),
                json!(row.average_pct),
                json!(row.after_costs_pct),
                json!(row.ahead),
                json!(found.periods),
                json!(key(found.verdict)),
            ]));
        }
    }
    out
}
