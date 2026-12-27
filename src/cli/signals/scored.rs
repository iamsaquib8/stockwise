//! `signal score`: how the saved signals turned out.

use super::list::{Rules, Wanted, nothing};
use super::output::{csv_line, percent, wrapped};
use super::past::{Past, load_past};
use crate::cli::OutputFormat;
use crate::cli::exchange_time::local_date;
use crate::cli::report::short;
use anyhow::Result;
use chrono::{DateTime, SecondsFormat};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use stockwise_engine::benchmark::index_name;
use stockwise_engine::signal_score::{HORIZON, MIN_SIGNAL_DAYS, MIN_SIGNALS};
use stockwise_engine::{
    Answer, Group, LogEntry, Outcome, PriceList, Score, ScoredSignal, Verdict, score,
};
use stockwise_types::InstrumentId;
use stockwise_vault::Vault;
use stockwise_venues::MarketFeed;

/// The score of one rule.
pub(super) struct RuleScore {
    /// Its newest signal, which names it.
    pub newest: LogEntry,
    /// Its name and settings for the user.
    pub title: String,
    pub score: Score,
}

pub(super) struct Scores {
    /// The rule with the newest signal first.
    pub rules: Vec<RuleScore>,
    /// Shares and indices whose prices could not be updated, and why.
    pub not_updated: Vec<(InstrumentId, String)>,
    indices: BTreeSet<InstrumentId>,
    no_dividends: Vec<InstrumentId>,
}

/// Score those of `saved`, which has the newest first, that are `wanted`: each rule on its own.
pub(super) async fn scores(
    feed: &dyn MarketFeed,
    vault: &Vault,
    saved: &[LogEntry],
    wanted: &Wanted,
    charges: PriceList,
    now_ns: i64,
) -> Scores {
    let entries: Vec<&LogEntry> = saved.iter().filter(|entry| wanted.fits(entry)).collect();
    let Past {
        shares,
        not_updated,
        indices,
        no_dividends,
    } = load_past(feed, vault, &entries, charges, now_ns).await;
    let names = Rules::of(saved);
    let mut rules: Vec<RuleScore> = Vec::new();
    for newest in entries.iter().copied() {
        if rules
            .iter()
            .any(|r| r.newest.settings_hash == newest.settings_hash)
        {
            continue;
        }
        let same = entries
            .iter()
            .filter(|e| e.settings_hash == newest.settings_hash);
        let of_rule: Vec<LogEntry> = same.copied().cloned().collect();
        rules.push(RuleScore {
            newest: newest.clone(),
            title: names.title(newest),
            score: score(&of_rule, &shares, now_ns),
        });
    }
    Scores {
        rules,
        not_updated,
        indices,
        no_dividends,
    }
}

pub(super) fn emit(
    scores: &Scores,
    saved: &[LogEntry],
    wanted: &Wanted,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&json(scores))?),
        OutputFormat::Csv => print!("{}", csv(scores)),
        OutputFormat::Human => print!("{}", human(scores, saved, wanted)),
    }
    Ok(())
}

fn names<'a>(ids: impl Iterator<Item = &'a InstrumentId>) -> String {
    let mut seen = BTreeSet::new();
    let names = ids.filter(|id| seen.insert(*id));
    let names: Vec<String> = names.map(|id| short(&id.to_string())).collect();
    names.join(", ")
}

/// A warning when prices could not be updated.
pub(super) fn not_updated_text(failed: &[(InstrumentId, String)]) -> Option<String> {
    let (_, why) = failed.first()?;
    Some(format!(
        "the prices of {} could not be updated ({why}), so the score uses what is saved",
        names(failed.iter().map(|(id, _)| id))
    ))
}

fn plural(n: usize, one: &str, more: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { more })
}

/// `3 ENTER and 1 EXIT` among `signals`.
fn counts(signals: &[&ScoredSignal]) -> String {
    let count = |answer: &Answer| signals.iter().filter(|s| s.entry.answer == *answer).count();
    let counts = [Answer::Enter, Answer::Exit].map(|answer| (count(&answer), answer.word()));
    let counts = counts.iter().filter(|(n, _)| *n > 0);
    let counts: Vec<String> = counts.map(|(n, word)| format!("{n} {word}")).collect();
    counts.join(" and ")
}

pub(super) fn human(scores: &Scores, saved: &[LogEntry], wanted: &Wanted) -> String {
    if let Some(text) = nothing(saved, wanted) {
        return text;
    }
    let mut out = String::new();
    for rule in &scores.rules {
        out.push_str(&block(rule));
        out.push('\n');
    }
    let finished = |rule: &RuleScore| rule.score.enter.is_some() || rule.score.exit.is_some();
    if scores.rules.iter().any(finished) {
        out.push_str(&wrapped("  ", &how(scores)));
    }
    out.push_str("  Output of rules you chose. Not advice.\n");
    out
}

/// What the numbers are.
pub(super) fn how(scores: &Scores) -> String {
    let mut text = format!(
        "Counted from the first open after the check to the close of the {HORIZON}th trading day, \
         before costs and with dividends. Ordinary days are all days since the first check of a share \
         on which no ENTER began."
    );
    let indices: Vec<&str> = scores
        .indices
        .iter()
        .map(|id| index_name(id.symbol()))
        .collect();
    if !indices.is_empty() {
        text.push_str(&format!(" The index is the {}.", indices.join(" or the ")));
    }
    if !scores.no_dividends.is_empty() {
        let shares = names(scores.no_dividends.iter());
        text.push_str(&format!(
            " Dividends are not known for all days of {shares}."
        ));
    }
    text.push_str(" Signals of the same weeks overlap, so the count proves less than it seems to.");
    text
}

fn points(value: f64) -> String {
    // Adding zero turns -0.0 into 0.0.
    format!("{:+.1} points", (value * 10.0).round() / 10.0 + 0.0)
}

fn row(name: &str, group: &Group, is_signal: bool) -> [String; 4] {
    let mut against = group.against_index.map_or("no index".into(), points);
    if is_signal && group.with_index > 0 {
        let of = plural(group.with_index, "time", "times");
        against.push_str(&format!(", ahead {} of {of}", group.ahead));
    }
    [
        name.into(),
        group.count.to_string(),
        percent(group.average_pct),
        against,
    ]
}

fn block(rule: &RuleScore) -> String {
    let score = &rule.score;
    let title = format!(
        "{}, checked on {} for {}",
        rule.title,
        plural(score.days, "day", "days"),
        plural(score.shares, "share", "shares")
    );
    let mut out = wrapped("", &title);
    if score.signals.is_empty() {
        out.push_str("\n  No ENTER or EXIT is saved.\n");
        return out;
    }
    let groups = [
        ("After ENTER", &score.enter, true),
        ("Ordinary days", &score.ordinary, false),
        ("After EXIT", &score.exit, true),
    ];
    let rows = groups.iter().filter_map(|(name, group, is_signal)| {
        let group = group.as_ref()?;
        Some(row(name, group, *is_signal))
    });
    let head = format!("{HORIZON} trading days later");
    let mut lines = vec![[&head, "COUNT", "AVERAGE", "AGAINST THE INDEX"].map(String::from)];
    lines.extend(rows);
    out.push('\n');
    if lines.len() > 1 {
        let width = |column: usize| {
            let lengths = lines.iter().map(|cells| cells[column].chars().count());
            lengths.max().unwrap_or(0)
        };
        let [a, b, c] = [0, 1, 2].map(width);
        for [name, count, average, against] in &lines {
            out.push_str(&format!(
                "  {name:<a$}  {count:>b$}  {average:>c$}  {against}\n"
            ));
        }
        out.push('\n');
    }
    let with = |wanted: &dyn Fn(&Outcome) -> bool| -> Vec<&ScoredSignal> {
        score
            .signals
            .iter()
            .filter(|s| wanted(&s.outcome))
            .collect()
    };
    let waiting = with(&|outcome| matches!(outcome, Outcome::Waiting { .. }));
    let oldest = waiting.iter().filter_map(|signal| match signal.outcome {
        Outcome::Waiting { days } => Some(days),
        _ => None,
    });
    if let Some(oldest) = oldest.max() {
        let text = format!(
            "{}. They count when their {HORIZON} trading days are over; the oldest is at day {oldest}.",
            counts(&waiting)
        );
        out.push_str(&wrapped("  Still waiting: ", &text));
    }
    let gone = with(&|outcome| *outcome == Outcome::NoPrice);
    if !gone.is_empty() {
        let shares = names(gone.iter().map(|signal| &signal.entry.instrument));
        let text = format!("{} ({shares}). They are in no average.", counts(&gone));
        out.push_str(&wrapped("  Without a price: ", &text));
    }
    let finished = score.enter.as_ref().map_or(0, |group| group.count);
    out.push_str(&wrapped("  ", &verdict_text(&score.verdict, finished)));
    out
}

/// `points` and `cost` with as many decimals as show which is larger, up to 6.
fn rounded(points: f64, cost: f64) -> (String, String) {
    let with = |decimals: usize| {
        let text = |value: f64| format!("{value:.decimals$}");
        (text(points.abs()), text(cost))
    };
    let differ = (1..6).map(with).find(|(points, cost)| points != cost);
    differ.unwrap_or_else(|| with(6))
}

/// The verdict on `finished` ENTER signals.
pub(super) fn verdict_text(verdict: &Verdict, finished: usize) -> String {
    match verdict {
        Verdict::TooFew { signals, days } => {
            let why = if finished == 0 {
                format!("no finished ENTER signal yet, needs {MIN_SIGNALS}")
            } else if *signals < MIN_SIGNALS && *signals < finished {
                format!(
                    "{signals} of {finished} finished ENTER signals can be compared, needs {MIN_SIGNALS}"
                )
            } else if *signals < MIN_SIGNALS {
                let count = plural(finished, "finished ENTER signal", "finished ENTER signals");
                format!("{count}, needs {MIN_SIGNALS}")
            } else {
                format!(
                    "the {signals} finished ENTER signals began on {}, needs {MIN_SIGNAL_DAYS}",
                    plural(*days, "day", "different days")
                )
            };
            format!("Too few to judge: {why}.")
        }
        Verdict::NoIndex => "No index to compare with, so there is no verdict.".into(),
        Verdict::NotWorthTrading { points, cost } => {
            let (ahead, cost) = rounded(*points, *cost);
            let (word, another) = if *points < 0.0 {
                ("worse", "another ")
            } else {
                ("better", "")
            };
            format!(
                "Against the index, ENTER did {ahead} points {word} than ordinary days of the same shares. Buying and \
                 selling costs {another}{cost} points, so it was not worth trading."
            )
        }
        Verdict::Better { points, cost } => {
            let (ahead, cost) = rounded(*points, *cost);
            format!(
                "Against the index, ENTER did {ahead} points better than ordinary days of the same shares, more than the \
                 {cost} points that buying and selling costs. This can still be luck."
            )
        }
    }
}

const SIGNAL_KEYS: [&str; 10] = [
    "day",
    "symbol",
    "signal",
    "made_at",
    "status",
    "trading_days",
    "from",
    "to",
    "return_pct",
    "against_index",
];

fn signal_values(signal: &ScoredSignal) -> [Value; 10] {
    let entry = &signal.entry;
    let made = DateTime::from_timestamp_nanos(entry.made_at_ns);
    let date = |ns| json!(local_date(&entry.instrument, ns));
    let (status, days, turned) = match &signal.outcome {
        Outcome::Done(turned) => ("done", json!(HORIZON), Some(turned)),
        Outcome::Waiting { days } => ("waiting", json!(days), None),
        Outcome::NoPrice => ("no_price", Value::Null, None),
    };
    [
        json!(entry.day),
        json!(entry.instrument),
        json!(entry.answer.key()),
        json!(made.to_rfc3339_opts(SecondsFormat::Secs, true)),
        json!(status),
        days,
        turned.map_or(Value::Null, |t| date(t.from_ns)),
        turned.map_or(Value::Null, |t| date(t.to_ns)),
        json!(turned.map(|t| t.return_pct)),
        json!(turned.and_then(|t| t.against_index)),
    ]
}

pub(super) fn json(scores: &Scores) -> Value {
    let group = |group: &Option<Group>| {
        group.as_ref().map(|group| {
            json!({
                "count": group.count,
                "average_pct": group.average_pct,
                "against_index": group.against_index,
                "with_index": group.with_index,
                "ahead": group.ahead,
            })
        })
    };
    let rules = scores.rules.iter().map(|rule| {
        let score = &rule.score;
        let count = |wanted: &dyn Fn(&Outcome) -> bool| {
            score.signals.iter().filter(|s| wanted(&s.outcome)).count()
        };
        let (verdict, numbers) = match score.verdict {
            Verdict::TooFew { .. } => ("too_few", None),
            Verdict::NoIndex => ("no_index", None),
            Verdict::NotWorthTrading { points, cost } => {
                ("not_worth_trading", Some((points, cost)))
            }
            Verdict::Better { points, cost } => ("better", Some((points, cost))),
        };
        let signals = score.signals.iter().map(|signal| {
            let keys = SIGNAL_KEYS.map(String::from).into_iter();
            Value::Object(keys.zip(signal_values(signal)).collect::<Map<_, _>>())
        });
        json!({
            "strategy": rule.newest.strategy,
            "settings": rule.newest.settings,
            "settings_hash": rule.newest.settings_hash,
            "days": score.days,
            "shares": score.shares,
            "enter": group(&score.enter),
            "exit": group(&score.exit),
            "ordinary": group(&score.ordinary),
            "waiting": count(&|outcome| matches!(outcome, Outcome::Waiting { .. })),
            "no_price": count(&|outcome| *outcome == Outcome::NoPrice),
            "verdict": verdict,
            "points": numbers.map(|(points, _)| points),
            "cost_points": numbers.map(|(_, cost)| cost),
            "compared": score.compared,
            "signals": signals.collect::<Vec<Value>>(),
        })
    });
    let failed = scores.not_updated.iter().map(|(id, _)| id);
    json!({
        "trading_days": HORIZON,
        "rules": rules.collect::<Vec<Value>>(),
        "not_updated": failed.collect::<Vec<_>>(),
    })
}

/// One row for each ENTER and EXIT.
pub(super) fn csv(scores: &Scores) -> String {
    let mut out = format!(
        "strategy,settings,settings_hash,{}\n",
        SIGNAL_KEYS.join(",")
    );
    for rule in &scores.rules {
        for signal in &rule.score.signals {
            let rule = &rule.newest;
            let mut values = vec![
                json!(rule.strategy),
                json!(rule.settings),
                json!(rule.settings_hash),
            ];
            values.extend(signal_values(signal));
            out.push_str(&csv_line(&values));
        }
    }
    out
}
