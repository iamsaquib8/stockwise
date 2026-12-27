//! `signal check --tell-changes`: one message about what changed, to the targets of `notify`.
//!
//! What to tell is first kept in the signal log and then sent. So a message that fails is sent at the
//! next start, and one that arrived is not sent again.

use super::Row;
use super::prices::day_text;
use crate::cli::alerts::{Courier, MAX_NEWS_CHARS, Target};
use crate::cli::error::bail_invalid;
use crate::cli::report::short;
use crate::cli::run::without_home;
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_bus::{Kind, Notice};
use stockwise_engine::{Answer, News, Queued, SignalLog, TomlStrategySpec, is_news};
use stockwise_types::InstrumentId;

/// The longest name of a rule in a message.
const NAME_CHARS: usize = 60;
/// The longest reason for NO ANSWER in a message that is too long otherwise.
const REASON_CHARS: usize = 100;
/// No message goes out without it, however long the rest is.
const END: &str = " This is the output of a rule you chose, not advice.";

/// The targets that `notify` names, checked before anything is downloaded.
pub(super) fn targets(names: &[String]) -> Result<Vec<Target>> {
    let mut targets = Vec::new();
    for name in names {
        match Target::parse(name) {
            Ok(target) if !targets.contains(&target) => targets.push(target),
            Ok(_) => {}
            Err(why) => bail_invalid!("`notify` in stockwise.toml: {why}"),
        }
    }
    if targets.is_empty() {
        bail_invalid!(
            "`--tell-changes` needs a target: write `notify = [\"slack\"]` into your settings and save its \
             address with `stockwise alert set slack`"
        );
    }
    targets.retain(|target| target.wants(Kind::SignalsChanged));
    if targets.is_empty() {
        bail_invalid!(
            "PagerDuty wakes people, so it gets no signals; name another target in `notify`"
        );
    }
    Ok(targets)
}

/// What there is to tell about `rows`, which are saved in `log`.
pub(super) fn news(rows: &[Row], log: &SignalLog, spec: &TomlStrategySpec) -> Result<Vec<News>> {
    let (settings, settings_hash) = spec.signal_settings();
    let mut news = Vec::new();
    for row in rows {
        let about = |answer, day, since| News {
            strategy: spec.name.clone(),
            settings: settings.clone(),
            settings_hash: settings_hash.clone(),
            instrument: row.id.canonical(),
            answer,
            day,
            since,
        };
        let saved = log.of_share(&settings_hash, &row.id)?;
        let signal = match row.tested() {
            Ok(signal) => signal,
            Err(reason) => {
                let last = saved.first().map(|entry| entry.day);
                let reason = without_home(reason);
                news.push(about(Answer::NoAnswer(reason), last, None));
                continue;
            }
        };
        let day = super::output::last_day(signal);
        // The log keeps the first answer of a day. Another one now is shown, but is no saved signal.
        let Some(at) = saved
            .iter()
            .position(|entry| entry.day == day && entry.answer == signal.answer)
        else {
            continue;
        };
        let now = &saved[at];
        if is_news(saved.get(at + 1), now) {
            news.push(about(now.answer.clone(), Some(now.day), now.since));
        }
    }
    Ok(news)
}

/// What became of the messages.
#[derive(Debug, Default)]
pub(super) struct Sent {
    /// For the user.
    pub notes: Vec<String>,
    /// The targets that did not take theirs, and why.
    pub failed: Vec<String>,
}

/// Queue what changed in `rows` and send it to `targets`, with what did not go out before. Fails when
/// it cannot be noted who was told: nothing is sent then that could be sent twice.
pub(super) async fn tell(
    path: &Path,
    rows: &[Row],
    spec: &TomlStrategySpec,
    (targets, courier): (&[Target], &Courier),
    clock: &(dyn Fn() -> i64 + Sync),
) -> Result<Sent> {
    let failed = || format!("changes could not be kept in {}", path.display());
    let log = SignalLog::open(path).with_context(failed)?;
    let news = news(rows, &log, spec).with_context(failed)?;
    let names: Vec<&str> = targets.iter().map(|target| target.name()).collect();
    log.queue(&news, &names, clock()).with_context(failed)?;
    let mut out = Sent::default();
    for target in targets {
        let queued = log.claim(target.name(), clock()).with_context(failed)?;
        // One message for each rule: a rule that was checked earlier can still have one that failed.
        let mut rules: Vec<(&str, Vec<&Queued>)> = Vec::new();
        for one in &queued {
            match rules
                .iter_mut()
                .find(|(hash, _)| *hash == one.news.settings_hash)
            {
                Some((_, same)) => same.push(one),
                None => rules.push((&one.news.settings_hash, vec![one])),
            }
        }
        let mut sent = 0;
        for (hash, queued) in &rules {
            let ids: Vec<i64> = queued.iter().map(|one| one.id).collect();
            let news: Vec<News> = queued.iter().map(|one| dated(one, clock())).collect();
            let news: Vec<&News> = news.iter().collect();
            // The same for a second try, so that a webhook can leave out a repeat.
            let id = format!(
                "signals-{}-{}-{}",
                hash.get(..8).unwrap_or(hash),
                ids[0],
                ids[ids.len() - 1]
            );
            let taken = courier.send(*target, message(&news), &id).await;
            log.settle(&ids, taken.is_ok().then(clock))
                .with_context(failed)?;
            match taken {
                Ok(()) => sent += 1,
                Err(why) => out.failed.push(format!("{}: {why}", target.name())),
            }
        }
        match sent {
            0 if rules.is_empty() => out
                .notes
                .push(format!("nothing new to tell {}", target.name())),
            0 => {}
            _ => out
                .notes
                .push(format!("the changes were sent to {}", target.name())),
        }
    }
    out.failed.dedup();
    Ok(out)
}

/// The news of `one`. A reason from an earlier day says when that was, or it would read like today's.
fn dated(one: &Queued, now_ns: i64) -> News {
    let mut news = one.news.clone();
    let day = |ns| DateTime::from_timestamp_nanos(ns).date_naive();
    if let Answer::NoAnswer(why) = &mut news.answer
        && day(one.queued_ns) < day(now_ns)
    {
        why.push_str(&format!(" (check of {})", day_text(day(one.queued_ns))));
    }
    news
}

/// `names` with commas, at most `most` of them.
fn some(names: &[String], most: usize) -> String {
    let mut text = names[..names.len().min(most)].join(", ");
    if names.len() > most {
        text.push_str(&format!(" and {} more", names.len() - most));
    }
    text
}

/// The message about `news`, which is of one rule.
pub(super) fn message(news: &[&News]) -> Notice {
    let name = news.first().map_or("", |one| one.strategy.as_str());
    let words = name.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
    let name: String = words.join(" ").chars().take(NAME_CHARS).collect();
    // Only a message about very many shares needs fewer names.
    let room = MAX_NEWS_CHARS - END.len();
    let texts = [usize::MAX, 40, 20, 10, 5].map(|most| changes(&name, news, most));
    let fits = |text: &&String| text.chars().count() <= room;
    let text = match texts.iter().find(fits) {
        Some(text) => text.clone(),
        None => texts[4].chars().take(room - 1).chain(['…']).collect(),
    };
    let text = text + END;

    let share = |one: &&&News| -> Value {
        json!({
            "symbol": one.instrument,
            "signal": one.answer.key(),
            "day": one.day,
            "since": one.since,
        })
    };
    let unknown = |one: &&News| matches!(one.answer, Answer::NoAnswer(_));
    let changes: Vec<Value> = news
        .iter()
        .filter(|one| !unknown(one))
        .map(|one| share(&one))
        .collect();
    let no_answer = news.iter().filter_map(|one| match &one.answer {
        Answer::NoAnswer(why) => Some(json!({ "symbol": one.instrument, "reason": why })),
        _ => None,
    });
    let settings = news.first().map_or("", |one| one.settings.as_str());
    Notice::new(Kind::SignalsChanged, name.as_str(), text)
        .with("settings", settings)
        .with("changes", changes)
        .with("no_answer", no_answer.collect::<Vec<Value>>())
}

/// What `news` tell, with at most `most` names or reasons in a row.
fn changes(name: &str, news: &[&News], most: usize) -> String {
    let share = |id: &InstrumentId| short(&id.to_string());
    let since = |one: &News| one.since.map(day_text).unwrap_or_default();
    let mut signals: BTreeMap<(Reverse<Option<NaiveDate>>, bool), Vec<String>> = BTreeMap::new();
    let mut between = Vec::new();
    let mut unknown: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for one in news {
        let mut name = share(&one.instrument);
        match &one.answer {
            Answer::Enter | Answer::Exit => {
                if one.since < one.day {
                    name.push_str(&format!(" (since {})", since(one)));
                }
                let key = (Reverse(one.day), one.answer == Answer::Exit);
                signals.entry(key).or_default().push(name);
            }
            Answer::Hold => between.push(format!("{name} bought on {}", since(one))),
            Answer::Out => between.push(format!("{name} sold on {}", since(one))),
            Answer::NoAnswer(why) => unknown.entry(why).or_default().push(name),
        }
    }
    let mut out = format!("Signals of your rule {name}.");
    for ((Reverse(day), is_exit), names) in &signals {
        let word = if *is_exit {
            Answer::Exit
        } else {
            Answer::Enter
        }
        .word();
        let day = day.map(day_text).unwrap_or_default();
        out.push_str(&format!(" {word} on {day}: {}.", some(names, most)));
    }
    if !between.is_empty() {
        out.push_str(&format!(" Between two checks: {}.", some(&between, most)));
    }
    for (why, names) in unknown.iter().take(most) {
        let mut why = why.to_string();
        if most < usize::MAX && why.chars().count() > REASON_CHARS {
            why = why.chars().take(REASON_CHARS).chain(['…']).collect();
        }
        out.push_str(&format!(" NO ANSWER for {}: {why}.", some(names, most)));
    }
    let left: usize = unknown.values().skip(most).map(Vec::len).sum();
    if left > 0 {
        let shares = if left == 1 { "share" } else { "shares" };
        out.push_str(&format!(" NO ANSWER for {left} more {shares}."));
    }
    out
}

/// What to say when `failed` targets did not take their message.
pub(super) fn not_sent(failed: &[String]) -> String {
    format!(
        "the message about changed signals did not go out ({}). The next start with `--tell-changes` \
         sends it",
        failed.join("; ")
    )
}
