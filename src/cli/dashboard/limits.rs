//! The paper account and its limits, only looked at.

use crate::cli::config::WorkspaceConfig;
use crate::cli::portfolio::MAX_SILENCE_SECS;
use crate::cli::report::short;
use crate::cli::statusbar::Row;
use chrono::{DateTime, Local};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_engine::insights::{PaperFact, money, share_text};
use stockwise_engine::risk_gate::weight_pct;
use stockwise_engine::{EngineError, PaperBackplane, QuoteDate};
use stockwise_types::{Currency, InstrumentId, Position, Price, Qty, SessionState, Side, Tick};
use stockwise_venues::{ensure_supported, waiting};

const NS_PER_SEC: i64 = 1_000_000_000;
const DAY_SECS: i64 = 86_400;
const TRIES: usize = 3;

/// The paper panel. Its money is never added to anything else on the page.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Paper {
    /// Whether the limits are kept, in one sentence.
    pub answer: String,
    /// The currency the answer is about, and the others after it.
    pub facts: Vec<PaperFact>,
    /// Local time at which today's count began: the start of the UTC day.
    pub since: String,
    pub cash: Vec<String>,
    pub positions: Vec<Held>,
    /// Orders that wait for a price. Looking never fills them.
    pub waiting: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Held {
    pub name: String,
    pub value: Option<String>,
    /// Signed gain since it was bought, and its text without a sign.
    pub gain: Option<(Decimal, String)>,
}

/// What the page can say about the paper account.
#[derive(Debug, Clone, Serialize)]
pub(super) enum Account {
    None,
    /// It exists but cannot be shown, for this reason.
    Unreadable(String),
    Open(Box<Paper>),
}

/// Instruments whose prices the panel needs.
pub(super) fn wanted(path: &Path) -> Vec<InstrumentId> {
    let look = PaperBackplane::open_read_only(path).ok().flatten();
    let positions = look.and_then(|p| p.positions().ok()).unwrap_or_default();
    positions.into_iter().map(|p| p.instrument).collect()
}

pub(super) fn account(path: &Path, cfg: &WorkspaceConfig, rows: &[Row], now: i64) -> Account {
    // A program that trades meanwhile can mix two states in one reading. Then it is read again.
    for _ in 0..TRIES {
        match look(path, cfg, rows, now) {
            Ok(Look::Torn) => {}
            Ok(Look::Seen(paper)) => return Account::Open(paper),
            Ok(Look::NoAccount) => return Account::None,
            Err(err) => return Account::Unreadable(err.to_string()),
        }
    }
    Account::Unreadable("another program is changing the account right now".into())
}

enum Look {
    NoAccount,
    Torn,
    Seen(Box<Paper>),
}

fn look(path: &Path, cfg: &WorkspaceConfig, rows: &[Row], now: i64) -> Result<Look, EngineError> {
    let Some(mut account) = PaperBackplane::open_read_only(path)? else {
        return Ok(Look::NoAccount);
    };
    let positions = account.positions()?;
    // By identity: the price may have been fetched under another name of the share.
    let quotes: BTreeMap<InstrumentId, &Row> = rows
        .iter()
        .filter_map(|r| Some((r.instrument()?, r)))
        .collect();
    let mut prices = waiting::Quotes::default();
    for position in &positions {
        let id = &position.instrument;
        let row = quotes.get(id);
        // By age alone: rows saved at the last visit are not marked as old. An order would ask anew.
        let row = row.filter(|r| (0..=MAX_SILENCE_SECS).contains(&(now - r.fetched_at)));
        if let Some((tick, date)) = row.and_then(|r| dated(id, r, now)) {
            prices.insert(&tick, date);
        } else if ensure_supported(id).is_err()
            && let Some(cost) = waiting::average_cost(position)
        {
            // As for an order: what no feed prices is carried at cost.
            prices.prices.insert(id.clone(), cost);
        }
    }
    let mut notes = Vec::new();
    for id in prices.prices.keys().cloned().collect::<Vec<_>>() {
        // As for an order: its price is no price of the holding.
        if let Some(why) = account.currency_conflict(&id)? {
            notes.push(why);
            prices.prices.remove(&id);
            prices.dates.remove(&id);
        }
    }
    prices.date_in(&mut account);
    account.look_at(&prices.prices)?;

    let mut currencies: Vec<Currency> = account
        .cash_balances()?
        .iter()
        .map(|m| m.currency)
        .chain(positions.iter().map(|p| p.currency))
        .collect();
    currencies.sort_unstable();
    currencies.dedup();
    if currencies.is_empty() {
        currencies.push(cfg.currency);
    }
    let mut facts = Vec::new();
    let mut unsure = Vec::new();
    for currency in currencies {
        facts.push(fact(
            &account,
            &positions,
            currency,
            cfg,
            &prices.prices,
            &mut unsure,
        )?);
    }
    // What refuses orders now comes first, then what is not known, then the nearest limit.
    facts.sort_by_key(|f| std::cmp::Reverse((refuses(f), f.lost_today.is_none(), used(f))));

    if account.clock_in_doubt() {
        notes.push(format!("Attention: {}.", waiting::CLOCK_IN_DOUBT));
    }
    if !unsure.is_empty() {
        notes.push(format!(
            "What {} began the day with is not known, so a loss counts from the last known price or the cost.",
            unsure.join(" and ")
        ));
    }
    let start = DateTime::from_timestamp(now - now.rem_euclid(DAY_SECS), 0);
    let paper = Paper {
        answer: answer(&facts, &positions),
        facts,
        since: start.map_or_else(String::new, |t| {
            t.with_timezone(&Local).format("%H:%M").to_string()
        }),
        cash: account
            .cash_balances()?
            .iter()
            .map(|m| money(m.amount, m.currency))
            .collect(),
        positions: positions.iter().map(|p| held(p, &prices.prices)).collect(),
        waiting: account
            .open_orders()?
            .iter()
            .map(|o| {
                let side = if o.side == Side::Buy { "Buy" } else { "Sell" };
                let qty = o.qty.as_decimal().normalize();
                format!("{side} {qty} {}", short(&o.instrument.to_string()))
            })
            .collect(),
        notes,
    };
    Ok(if account.is_current() {
        Look::Seen(Box::new(paper))
    } else {
        Look::Torn
    })
}

/// The row as the quote it came from, for the engine to date.
fn dated(id: &InstrumentId, row: &Row, now: i64) -> Option<(Tick, QuoteDate)> {
    let tick = Tick {
        instrument: match row.unit {
            Some(unit) => id.clone().with_unit(unit),
            None => id.clone(),
        },
        ts_ns: row.ts_ns?,
        last: Price::try_new(row.last?).ok()?,
        size: Qty::ZERO,
        bid: None,
        ask: None,
        // The feeds behind the saved prices give the regular session's price.
        session: SessionState::Regular,
    };
    let prev = row.prev.filter(|_| !id.is_crypto_pair());
    let prev = prev.and_then(|p| Price::try_new(p).ok());
    let date = QuoteDate::of(&tick, prev, now * NS_PER_SEC);
    Some((tick, date))
}

fn fact(
    account: &PaperBackplane,
    positions: &[Position],
    currency: Currency,
    cfg: &WorkspaceConfig,
    prices: &BTreeMap<InstrumentId, Price>,
    unsure: &mut Vec<String>,
) -> Result<PaperFact, EngineError> {
    let own = || positions.iter().filter(|p| p.currency == currency);
    let priced = own().all(|p| prices.contains_key(&p.instrument));
    let mut lost_today = None;
    let mut largest = None;
    let mut worthless = false;
    if priced {
        let price_of = |id: &InstrumentId| prices.get(id).copied();
        let (result, not_known) = account.ledger().today_pnl(currency, price_of)?;
        lost_today = Some((-result).max(Decimal::ZERO));
        unsure.extend(not_known.iter().map(|id| short(&id.to_string())));
        let equity = account.ledger().equity(currency, prices)?;
        worthless = equity <= Decimal::ZERO;
        largest = own()
            .filter_map(|p| {
                let value = p.checked_market_value(*prices.get(&p.instrument)?).ok()?;
                let share = if equity > Decimal::ZERO {
                    weight_pct(value.abs(), equity)?
                } else {
                    dec!(100)
                };
                Some((short(&p.instrument.to_string()), share))
            })
            .max_by_key(|(_, share)| *share);
    }
    Ok(PaperFact {
        currency,
        lost_today,
        loss_limit: cfg.risk.max_daily_loss,
        largest,
        weight_limit: cfg.risk.max_position_weight_pct,
        stopped: cfg.risk.kill_switch_armed,
        worthless,
    })
}

/// How much of its nearest limit an account uses, in percent.
fn used(fact: &PaperFact) -> Decimal {
    let share = |amount, limit| weight_pct(amount, limit).unwrap_or(dec!(100));
    let lost = share(fact.lost_today.unwrap_or_default(), fact.loss_limit);
    let size = fact.largest.as_ref().map_or(Decimal::ZERO, |l| l.1);
    lost.max(share(size, fact.weight_limit))
}

/// Whether an order that adds risk is refused now, whatever its size.
fn refuses(fact: &PaperFact) -> bool {
    fact.stopped
        || fact.worthless
        || fact.lost_today.is_some_and(|lost| lost >= fact.loss_limit)
        || fact
            .largest
            .as_ref()
            .is_some_and(|l| l.1 > fact.weight_limit)
}

/// About the first of `facts`, which names its currency when there are others.
fn answer(facts: &[PaperFact], positions: &[Position]) -> String {
    let fact = &facts[0];
    let code = fact.currency.code();
    let money = if facts.len() > 1 {
        format!("{code} ")
    } else {
        String::new()
    };
    let near = dec!(80);
    let lost = fact.lost_today.unwrap_or_default();
    let lost_share = weight_pct(lost, fact.loss_limit).unwrap_or(dec!(100));
    let (symbol, size) = fact
        .largest
        .as_ref()
        .map_or(("", Decimal::ZERO), |l| (l.0.as_str(), l.1));
    let size_share = weight_pct(size, fact.weight_limit).unwrap_or(dec!(100));
    let open = positions
        .iter()
        .filter(|p| p.currency == fact.currency)
        .count();
    if fact.stopped {
        "The stop switch is on: orders that add risk are refused.".into()
    } else if fact.worthless {
        format!(
            "No. The paper account has no money left in {code}, so orders that add risk are refused."
        )
    } else if lost >= fact.loss_limit {
        format!("No. Today\u{2019}s {money}paper loss has reached its limit.")
    } else if size > fact.weight_limit {
        format!("No. {symbol} is larger than the limit for one position.")
    } else if fact.lost_today.is_none() {
        let need = if open == 1 {
            "position needs"
        } else {
            "positions need"
        };
        format!("Checking. Your open {money}{need} a current price first.")
    } else if lost_share >= near {
        format!(
            "Yes, but close. The {money}paper loss is at {} of its limit.",
            share_text(lost_share, 0)
        )
    } else if size_share >= near {
        format!(
            "Yes, but close. {symbol} is at {} of the limit for one position.",
            share_text(size_share, 0)
        )
    } else if positions.is_empty() {
        "Yes. Nothing is open.".into()
    } else {
        "Yes. Nothing is close to a limit.".into()
    }
}

fn held(position: &Position, prices: &BTreeMap<InstrumentId, Price>) -> Held {
    let qty = position.net_qty().normalize();
    let price = prices.get(&position.instrument).copied();
    let currency = position.currency;
    let sized = |amount: Decimal| money(amount, currency);
    Held {
        name: format!("{}, {qty}", short(&position.instrument.to_string())),
        value: price
            .and_then(|p| position.checked_market_value(p).ok())
            .map(|v| {
                if v.is_sign_negative() {
                    format!("−{}", sized(v))
                } else {
                    sized(v)
                }
            }),
        gain: price
            .and_then(|p| position.checked_unrealized_pnl(p).ok())
            .map(|g| (g, sized(g))),
    }
}

#[cfg(test)]
#[path = "limits_tests.rs"]
pub(crate) mod tests;
