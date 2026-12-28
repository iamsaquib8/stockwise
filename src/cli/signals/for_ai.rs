//! `stockwise signal` for the AI server: the same code as the commands, and what they print with `--json`.

use super::log::{keep, leave_out, log_path};
use super::{
    CheckArgs, Request, check_with_holidays, list, output, request, saved, scored, wanted,
};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::history::now_ns;
use crate::cli::{paper, symbols};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;
use stockwise_bus::holidays::ExtraDays;
use stockwise_engine::PriceList;
use stockwise_mcp::AskSignals;
use stockwise_vault::Vault;
use stockwise_venues::{KeylessRouter, MarketFeed};

pub(in crate::cli) async fn answer(cfg: &WorkspaceConfig, asked: AskSignals) -> Result<Value> {
    match asked {
        AskSignals::Check {
            strategy,
            symbols: named,
            group,
            most,
            save,
        } => {
            let began_ns = now_ns();
            let args = CheckArgs {
                strategy,
                // Nobody can be asked which match was meant, so a name is refused with its matches.
                symbols: symbols::settle(&named, None).await?,
                group,
                file: None,
                from: None,
                no_log: save.is_err(),
                // Only the user's own checks send messages.
                tell_changes: false,
            };
            let request = request(cfg, &args, began_ns)?;
            if request.ids.len() > most {
                bail_invalid!(
                    "these are {} shares, and one answer has room for {most}: ask for parts of them with \
                     `symbols`",
                    request.ids.len()
                );
            }
            let vault = Vault::open(&paper::vault_dir())?;
            let feed = KeylessRouter::new()?;
            let log = save.map(|()| log_path());
            let log = log.as_deref().map_err(|why| *why);
            Ok(checked(
                &feed,
                &vault,
                (cfg.charges, &cfg.holidays),
                &request,
                log,
                began_ns,
                &now_ns,
            )
            .await)
        }
        AskSignals::Saved {
            symbols,
            strategy,
            all,
        } => {
            let wanted = wanted(&symbols, strategy.as_deref(), all, None)?;
            Ok(list::json(&saved()?, &wanted))
        }
        AskSignals::Score { strategy } => {
            let wanted = wanted(&[], strategy.as_deref(), true, None)?;
            let (saved, vault) = (saved()?, Vault::open(&paper::vault_dir())?);
            let feed = KeylessRouter::new()?;
            let scores =
                scored::scores(&feed, &vault, &saved, &wanted, cfg.charges, now_ns()).await;
            Ok(score(&scores))
        }
    }
}

/// The answers of `request`, saved in the signal log at `log` unless that says why not.
pub(super) async fn checked(
    feed: &dyn MarketFeed,
    vault: &Vault,
    (charges, holidays): (PriceList, &ExtraDays),
    request: &Request,
    log: Result<&Path, &'static str>,
    began_ns: i64,
    clock: &(dyn Fn() -> i64 + Sync),
) -> Value {
    let Request {
        spec, ids, from_ns, ..
    } = request;
    let rule = (spec, charges);
    let from_ns = *from_ns;
    let rows = check_with_holidays(feed, vault, rule, holidays, ids, from_ns, began_ns, clock);
    let mut rows = rows.await;
    let warning = match log {
        Ok(path) => keep(&mut rows, spec, path, clock()),
        Err(why) => {
            leave_out(&mut rows, why);
            None
        }
    };
    let mut answer = output::json(&rows, spec, from_ns);
    answer["warning"] = json!(warning);
    answer["limits_note"] = output::NOT_USED.into();
    answer
}

/// The score without its single signals, which `signal list` has, and with the verdict in words.
pub(super) fn score(scores: &scored::Scores) -> Value {
    let mut answer = scored::json(scores);
    let rules = answer["rules"].as_array_mut();
    for (shown, rule) in rules.into_iter().flatten().zip(&scores.rules) {
        let finished = rule.score.enter.as_ref().map_or(0, |group| group.count);
        shown["verdict_text"] = scored::verdict_text(&rule.score.verdict, finished).into();
        if let Some(shown) = shown.as_object_mut() {
            shown.remove("signals");
        }
    }
    answer["how"] = scored::how(scores).into();
    answer["warning"] = json!(scored::not_updated_text(&scores.not_updated));
    answer
}
