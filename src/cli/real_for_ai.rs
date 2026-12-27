//! The user's real shares for an AI app, when the user has switched that on: `[ai_apps] real_holdings` in
//! their own settings file. The numbers are those of `watch --portfolio`, the imported trades and
//! `holdings returns`.
//!
//! Holdings and trades are made from types of their own, which have no field for a name, a client code, an
//! order id or a file, and the returns are the numbers and notes of the command. Errors say nothing of what is in the files either: an app keeps them in its log.

use super::config::WorkspaceConfig;
use super::error::error_code;
use super::holdings::{self, Broker, Shown, trades::Trade};
use super::portfolio;
use super::returns;
use anyhow::Error;
use chrono::NaiveDate;
use clap::ValueEnum;
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use stockwise_engine::PriceList;
use stockwise_mcp::{AskReal, ToolError};
use stockwise_types::{InstrumentId, Side};
use stockwise_venues::{MarketFeed, YahooFeed};

/// A share the user holds.
#[derive(Debug, Serialize)]
struct RealShare {
    symbol: String,
    currency: Option<String>,
    quantity: Decimal,
    average_cost: Option<Decimal>,
    last: Option<Decimal>,
    price_time: Option<String>,
    stale: bool,
    value: Option<Decimal>,
    pct_of_total: Option<Decimal>,
    day_change: Option<Decimal>,
    total_gain: Option<Decimal>,
}

/// A buy or a sale. Not made from the saved form by leaving things out, so that nothing new in that can
/// get here by itself.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(super) struct RealTrade {
    day: NaiveDate,
    side: &'static str,
    symbol: String,
    quantity: Decimal,
    price: Decimal,
    value: Decimal,
    currency: String,
    /// `None` when the broker's file does not say.
    charges: Option<Decimal>,
}

/// `error` without its words, which can name a file, a share or an order.
fn quiet(error: &Error) -> ToolError {
    let code = error_code(error);
    let words = match code {
        "network" | "rate_limited" | "venue" => {
            "the prices of the user's shares could not be loaded; try again later"
        }
        _ => {
            "the user's shares could not be read; the user can run `stockwise holdings returns` or `stockwise \
             watch --portfolio` to see why"
        }
    };
    ToolError::new(code, words)
}

/// The answer to `asked`, from the files in the user's settings folder.
pub(super) async fn answer(cfg: &WorkspaceConfig, asked: AskReal) -> Result<Value, ToolError> {
    let folder = holdings::folder().map_err(|e| quiet(&e))?;
    match asked {
        AskReal::Holdings => shares(cfg, &folder).await,
        AskReal::Trades { symbol } => {
            let trades = dated(&folder, &symbol)?;
            Ok(json!({ "money": "real", "trades": trades }))
        }
        AskReal::Returns { to } => {
            let feed = YahooFeed::new().map_err(|e| quiet(&e.into()))?;
            let charges = returns::named_price_list(cfg.charges);
            earned(
                &feed,
                &folder,
                to.as_deref(),
                super::history::now_ns(),
                charges,
            )
            .await
        }
    }
}

async fn shares(cfg: &WorkspaceConfig, folder: &Path) -> Result<Value, ToolError> {
    let known = holdings::imported_for_ai(folder, cfg).await;
    let known = known.map_err(|e| quiet(&e))?;
    let cfg = &known.cfg;
    if cfg.lots.is_empty() {
        return Err(ToolError::new(
            "not_found",
            "the user has not imported or typed any holdings",
        ));
    }
    let (report, whole) = portfolio::for_ai(cfg).await.map_err(|e| quiet(&e))?;
    let positions = portfolio::declared_positions(cfg);
    Ok(listed(&report, &positions, &known, whole))
}

/// What `watch --portfolio` shows. `whole` says whether every price could be loaded.
fn listed(
    report: &portfolio::Report,
    positions: &[stockwise_types::Position],
    known: &Shown,
    whole: bool,
) -> Value {
    let cost = |id: &str| {
        let own = |p: &&stockwise_types::Position| {
            id.parse().is_ok_and(|id: InstrumentId| p.instrument == id)
        };
        let position = positions.iter().find(own)?;
        position.checked_avg_unit_cost().ok().flatten()
    };
    let shares: Vec<RealShare> = report
        .holdings
        .iter()
        .map(|h| RealShare {
            symbol: h.id.clone(),
            currency: h.currency.as_ref().map(|c| c.code().to_string()),
            quantity: h.qty,
            average_cost: cost(&h.id),
            last: h.last,
            price_time: h.price_ts_ns.map(super::quotes::utc_time),
            stale: h.stale,
            value: h.value,
            pct_of_total: h.pct_of_total.map(|pct| pct.round_dp(2)),
            day_change: h.day,
            total_gain: h.gain,
        })
        .collect();
    let imports = &known.days;
    // Their lines in the command name the broker.
    let split = |corrected: bool| -> Vec<String> {
        let some = known.split.iter().filter(|(_, was)| *was == corrected);
        some.map(|(id, _)| id.to_string()).collect()
    };
    let days: Vec<Option<NaiveDate>> = imports.iter().map(|import| import.as_of).collect();
    json!({
        "money": "real",
        "shares": shares,
        "totals": report.by_currency.iter().map(portfolio::sum_json).collect::<Vec<_>>(),
        "converted": report.total.as_ref().map(portfolio::sum_json),
        "not_in_totals": portfolio::left_out_json(report),
        "imported_as_of": days,
        "shares_without_a_symbol": imports.iter().map(|import| import.left_out).sum::<usize>(),
        "all_prices_loaded": whole,
        "splits": {
            "corrected": split(true),
            "check_the_number": split(false),
            "not_known": known.unknown,
        },
    })
}

/// The imported trades of `symbol`, newest first.
fn dated(folder: &Path, symbol: &str) -> Result<Vec<RealTrade>, ToolError> {
    let asked: InstrumentId = symbol
        .parse()
        .map_err(|_| ToolError::invalid("`symbol` is not a symbol, such as INFY.NS"))?;
    let imported = holdings::saved_trades(folder).map_err(|e| quiet(&e))?;
    let all: Vec<&Trade> = imported.iter().flat_map(|(_, trades)| trades).collect();
    if all.is_empty() {
        return Err(ToolError::new(
            "not_found",
            "the user has not imported any dated trades",
        ));
    }
    let id = |trade: &Trade| trade.symbol.parse::<InstrumentId>().ok();
    let exact = |trade: &&&Trade| id(trade).is_some_and(|id| id == asked);
    let mut found: Vec<&Trade> = all.iter().filter(exact).copied().collect();
    if found.is_empty() {
        // `INFY` for `INFY.NS`: the user's own trades have only one of them.
        found = all
            .iter()
            .filter(|trade| trade.stem().eq_ignore_ascii_case(symbol.trim()))
            .copied()
            .collect();
    }
    if found.is_empty() {
        return Err(ToolError::new(
            "not_found",
            "there is no imported trade of this share",
        ));
    }
    found.sort_by_key(|trade| std::cmp::Reverse((trade.date, trade.time)));
    Ok(found
        .into_iter()
        .map(|trade| RealTrade {
            day: trade.date,
            side: match trade.side {
                Side::Buy => "buy",
                Side::Sell => "sell",
            },
            symbol: trade.symbol.clone(),
            quantity: trade.quantity,
            price: trade.price,
            value: trade.value,
            currency: trade.currency.clone(),
            charges: trade.charges,
        })
        .collect())
}

/// `note` without the name of a broker: where somebody has an account is nothing that the app asked for.
fn without_broker(note: &str) -> String {
    Broker::value_variants()
        .iter()
        .fold(note.to_string(), |note, broker| {
            // "your Groww holdings", "Groww's file" and "from Groww."
            let name = broker.name();
            note.replace(&format!("your {name} "), "your ")
                .replace(name, "your broker")
        })
}

/// The result of `holdings returns`.
async fn earned(
    feed: &dyn MarketFeed,
    folder: &Path,
    to: Option<&str>,
    now_ns: i64,
    charges: Option<PriceList>,
) -> Result<Value, ToolError> {
    let to = to
        .map(str::parse::<NaiveDate>)
        .transpose()
        .map_err(|_| ToolError::invalid("`to` needs a date such as 2026-12-31"))?;
    if to.is_some_and(|to| to > returns::today(now_ns)) {
        return Err(ToolError::invalid("`to` is in the future"));
    }
    let imported = holdings::saved_trades(folder).map_err(|e| quiet(&e))?;
    let first = imported.iter().flat_map(|(_, trades)| trades);
    let Some(first) = first.map(|trade| trade.date).min() else {
        return Err(ToolError::new(
            "not_found",
            "the user has not imported any dated trades",
        ));
    };
    if to.is_some_and(|to| to < first) {
        return Err(ToolError::invalid(
            "`to` is before the first imported trade",
        ));
    }
    let report = returns::report(feed, folder, to, now_ns, charges).await;
    let mut answer = returns::show::json(&report.map_err(|e| quiet(&e))?);
    for note in answer["notes"].as_array_mut().into_iter().flatten() {
        *note = without_broker(note.as_str().unwrap_or_default()).into();
    }
    Ok(answer)
}

#[cfg(test)]
#[path = "real_for_ai_tests.rs"]
mod tests;
