//! `stockwise holdings rebalance`: which whole shares bring the imported holdings to weights that the user chose,
//! and what the brokers would charge for them. It only calculates. No order is placed, prepared or saved, and no
//! file is changed.

use super::splits::{self, Shown};
use super::trades::{self, Trade};
use super::{Broker, SYMBOLS, Snapshot, folder, read_json};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::portfolio::money;
use crate::cli::{OutputFormat, quotes, statusbar};
use anyhow::{Context, Result};
use chrono::{Local, Months, NaiveDate};
use clap::{ArgGroup, Args};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use stockwise_bus::holidays::{exchange_date, last_trading_day_before};
use stockwise_engine::returns::plain_name;
use stockwise_engine::{
    Charges, CostModel, EngineError, StrategyKind, TomlStrategySpec, sizing::percentage,
};
use stockwise_types::{Currency, InstrumentId, Price, Qty, Side, Split, SplitRatio};
use stockwise_venues::history::now_ns;
use stockwise_venues::{KeylessRouter, MarketFeed, Quoted};

/// With `--drift`, a trade that costs more than this percent of its value is left out.
const MOST_CHARGES_PCT: Decimal = Decimal::ONE;
/// A share that stays further from its target than this many points is named.
const NEAR_POINTS: Decimal = Decimal::from_parts(5, 0, 0, false, 1);
/// The most that one share or the new money can be worth here: a million crore.
const MOST_MONEY: Decimal = Decimal::from_parts(1_316_134_912, 2_328, 0, false, 0);
/// How often the plan is made again at most with the charges of the one before. It nearly always settles after a few
/// times; only shares very close to the highest weight take more.
const ROUNDS: usize = 200;

pub(super) const NO_ORDER: &str =
    "Preview only. No order was placed, prepared or saved, and no file was changed.";

#[derive(Debug, Clone, Args)]
#[command(group = ArgGroup::new("rule").args(["max_weight", "target"]))]
pub struct RebalanceArgs {
    /// The most that one share may be of everything, such as `20%`. Only what is above it is sold.
    #[arg(long, value_name = "PERCENT")]
    max_weight: Option<String>,
    /// File with a `[weights]` table, as in a basket strategy. Shares that it does not name stay as they are.
    #[arg(long, value_name = "FILE")]
    target: Option<PathBuf>,
    /// New money in rupees, such as `50000`: reach the target by buying alone. Needs `--target`.
    #[arg(long, value_name = "AMOUNT", value_parser = crate::cli::parse_cash)]
    cash: Option<Decimal>,
    /// Leave a share alone that is at most this many points from its target, such as `5%`. Also leaves out trades
    /// whose charges are more than 1% of their value.
    #[arg(long, value_name = "POINTS")]
    drift: Option<String>,
}

/// What the user wants.
#[derive(Debug, Clone)]
struct Wish {
    rule: Rule,
    cash: Option<Decimal>,
    drift: Option<Decimal>,
}

#[derive(Debug, Clone)]
enum Rule {
    /// No share above this percent.
    Most(Decimal),
    /// These percentages, and nothing for other shares.
    Weights(BTreeMap<InstrumentId, Decimal>),
}

impl Rule {
    fn target(&self, id: &InstrumentId) -> Option<Decimal> {
        match self {
            Self::Most(pct) => Some(*pct),
            Self::Weights(weights) => weights.get(id).copied(),
        }
    }
}

impl RebalanceArgs {
    fn wish(&self) -> Result<Wish> {
        let pct = |name: &'static str, raw: &str| -> Result<Decimal> {
            match percentage(name, raw) {
                Ok(pct) => Ok(pct),
                Err(EngineError::InvalidParameter { detail, .. }) => bail_invalid!("{detail}"),
                Err(why) => bail_invalid!("{why}"),
            }
        };
        let rule = match (&self.max_weight, &self.target) {
            (Some(raw), _) => {
                if self.cash.is_some() {
                    bail_invalid!(
                        "`--cash` needs `--target`: a highest weight does not say which shares the money is for"
                    );
                }
                Rule::Most(pct("--max-weight", raw)?)
            }
            (None, Some(file)) => Rule::Weights(weights_of(file)?),
            (None, None) => bail_invalid!("give `--max-weight` or `--target`"),
        };
        Ok(Wish {
            rule,
            cash: self.cash,
            drift: (self.drift.as_deref().map(|raw| pct("--drift", raw))).transpose()?,
        })
    }

    fn rule_text(&self) -> String {
        let name = |file: &Path| file.file_name().map(|n| n.to_string_lossy().into_owned());
        match (&self.max_weight, &self.target) {
            (Some(pct), _) => format!("no share above {}", pct.trim()),
            (_, Some(file)) => format!("the weights in `{}`", name(file).unwrap_or_default()),
            _ => String::new(),
        }
    }
}

/// The `[weights]` of a basket strategy, or of a file with nothing else.
fn weights_of(file: &Path) -> Result<BTreeMap<InstrumentId, Decimal>> {
    let shown = file.display();
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(why) => bail_invalid!("cannot read `{shown}`: {why}"),
    };
    let table: toml::Table = match toml::from_str(&text) {
        Ok(table) => table,
        Err(why) => bail_invalid!("cannot read `{shown}`: {why}"),
    };
    // A file with nothing but weights becomes the basket that it is a part of.
    let text = if table.keys().all(|key| key == "weights") {
        format!("name = \"target\"\nkind = \"rebalance\"\nevery = \"month\"\n{text}")
    } else {
        text
    };
    let spec: TomlStrategySpec = match toml::from_str(&text) {
        Ok(spec) => spec,
        Err(why) => bail_invalid!("cannot use `{shown}`: {why}"),
    };
    if spec.kind != StrategyKind::Rebalance {
        bail_invalid!(
            "`{shown}` is no basket: it needs kind = \"rebalance\", or only a [weights] table"
        );
    }
    if spec.hold_if.is_some() || spec.top.is_some() || spec.rank_by.is_some() {
        bail_invalid!(
            "`{shown}` chooses its shares by their prices (hold_if, top or rank_by), which is not done here; give a \
             file with a [weights] table alone"
        );
    }
    let weights = match spec.weight_table() {
        Ok(Some(weights)) => weights,
        Ok(None) => {
            bail_invalid!("`{shown}` needs a [weights] table, such as \"INFY.NS\" = \"20%\"")
        }
        Err(why) => bail_invalid!("cannot use `{shown}`: {why}"),
    };
    if let Some(other) = weights.keys().find(|id| !id.is_indian_market()) {
        bail_invalid!(
            "{} is not traded in rupees, and your imported shares are. Rupees are never added to another currency",
            other.symbol()
        );
    }
    Ok(weights
        .into_iter()
        .map(|(id, pct)| (id.canonical(), pct))
        .collect())
}

/// Shares of one company at one broker.
#[derive(Debug, Clone)]
struct Part {
    broker: Broker,
    quantity: Decimal,
}

#[derive(Debug, Clone)]
struct Share {
    id: InstrumentId,
    /// Why there is none, otherwise.
    price: Result<Price, String>,
    /// Where the price is from, and when the market made it.
    made: Option<(String, i64)>,
    /// The price is from before the last session that is over.
    is_old: bool,
    /// Why it is not certain how many there are. Then it is not traded.
    unsure: Option<String>,
    /// The one with the most shares first. Empty for a share that only the target names.
    parts: Vec<Part>,
}

impl Share {
    fn held(&self) -> Decimal {
        self.parts.iter().map(|part| part.quantity).sum()
    }
}

/// How long the shares of a sale were held, the oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum Ages {
    Known {
        held_over_a_year: Decimal,
        held_a_year_or_less: Decimal,
    },
    Unknown {
        not_known: String,
    },
}

/// One order that the plan would need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Order1 {
    symbol: String,
    broker: Broker,
    side: &'static str,
    quantity: Decimal,
    /// At the last price.
    value: Decimal,
    /// What the spread is assumed to cost.
    slippage: Decimal,
    /// All charges together, as on a contract note.
    fees: Decimal,
    charges: Charges,
    cost_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ages: Option<Ages>,
    #[serde(skip)]
    id: InstrumentId,
    /// What the account gets for a sale or pays for a purchase, charges included.
    #[serde(skip)]
    cash: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Line {
    symbol: String,
    brokers: Vec<Broker>,
    price: Option<Decimal>,
    /// When the market made the price, in UTC.
    price_time: Option<String>,
    price_is_old: bool,
    #[serde(skip)]
    made: Option<(String, i64)>,
    quantity: Decimal,
    value: Option<Decimal>,
    weight_pct: Option<Decimal>,
    target_pct: Option<Decimal>,
    /// Below zero for a sale.
    change: Decimal,
    quantity_after: Decimal,
    weight_after_pct: Option<Decimal>,
    /// Why it does not reach its target, or is not part of the plan.
    note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Plan {
    shares: Vec<Line>,
    trades: Vec<Order1>,
    /// Trades that are left out because of their charges: with `--drift`, and sales that bring nothing.
    left_out: Vec<String>,
    /// All shares with a price, and the new money.
    total: Decimal,
    new_cash: Decimal,
    sold: Decimal,
    bought: Decimal,
    fees: Decimal,
    fees_by_broker: BTreeMap<&'static str, Decimal>,
    slippage: Decimal,
    cash_left: Decimal,
    /// The trades fit their own charges. Otherwise a weight can be slightly off, and a warning says so.
    settled: bool,
}

fn pct_of(part: Decimal, whole: Decimal) -> Option<Decimal> {
    part.checked_mul(Decimal::ONE_HUNDRED)?.checked_div(whole)
}

/// The charges of `broker`; those of the settings for a file that names none.
type Costs<'a> = &'a dyn Fn(Broker, &InstrumentId) -> CostModel;

fn order(
    costs: Costs<'_>,
    share: &Share,
    price: Price,
    (side, broker, quantity): (Side, Broker, Decimal),
) -> Result<Order1> {
    let model = costs(broker, &share.id);
    // As `order --dry-run` does for a market order.
    let Some(cost) = model.estimate_order(side, price, Qty::new(quantity), Currency::INR, true)
    else {
        bail_invalid!("the amounts of {} are too large", share.id.symbol());
    };
    let Some(value) = quantity.checked_mul(price.as_decimal()) else {
        bail_invalid!("the amounts of {} are too large", share.id.symbol());
    };
    let Some(filled) = quantity.checked_mul(cost.fill_price) else {
        bail_invalid!("the amounts of {} are too large", share.id.symbol());
    };
    Ok(Order1 {
        symbol: share.id.symbol().into(),
        broker,
        side: if side == Side::Buy { "buy" } else { "sell" },
        quantity: quantity.normalize(),
        value: value.normalize(),
        slippage: cost.slippage,
        fees: cost.fees,
        charges: cost.charges,
        cost_model: cost.model,
        ages: None,
        id: share.id.clone(),
        cash: match side {
            Side::Buy => filled + cost.fees,
            Side::Sell => filled - cost.fees,
        },
    })
}

/// The purchases of `wanted` shares that `cash` pays for. When it is not enough for all, each shrinks by the same
/// factor, as in a basket, and what is left buys single shares where the most is missing.
fn buys(
    costs: Costs<'_>,
    wanted: &[(&Share, Price, Broker, Decimal)],
    cash: Decimal,
) -> Result<Vec<Order1>> {
    let make = |n: usize, quantity: Decimal| {
        let (share, price, broker, _) = wanted[n];
        order(costs, share, price, (Side::Buy, broker, quantity))
    };
    let cost = |n: usize, quantity: Decimal| -> Result<Decimal> {
        if quantity <= Decimal::ZERO {
            return Ok(Decimal::ZERO);
        }
        Ok(make(n, quantity)?.cash)
    };
    let full: Vec<Decimal> = (wanted.iter().enumerate())
        .map(|(n, (.., quantity))| cost(n, *quantity))
        .collect::<Result<_>>()?;
    let all: Decimal = full.iter().sum();
    let mut bought: Vec<Decimal> = wanted.iter().map(|(.., quantity)| *quantity).collect();
    if all > cash {
        for (n, quantity) in bought.iter_mut().enumerate() {
            let Some(scaled) = quantity.checked_mul(cash.max(Decimal::ZERO)) else {
                bail_invalid!("the amounts of {} are too large", wanted[n].0.id.symbol());
            };
            *quantity = (scaled / all).floor();
        }
        let mut paid = Vec::new();
        for (n, quantity) in bought.iter().enumerate() {
            paid.push(cost(n, *quantity)?);
        }
        // The smallest brokerage does not shrink with the order.
        while paid.iter().sum::<Decimal>() > cash {
            let Some(n) = (0..paid.len()).max_by_key(|n| paid[*n]) else {
                break;
            };
            bought[n] -= Decimal::ONE;
            paid[n] = cost(n, bought[n])?;
        }
        loop {
            let left = cash - paid.iter().sum::<Decimal>();
            let mut best: Option<(Decimal, usize, Decimal)> = None;
            for (n, (_, price, _, quantity)) in wanted.iter().enumerate() {
                let missing = (*quantity - bought[n]) * price.as_decimal();
                if missing <= Decimal::ZERO || best.is_some_and(|(most, ..)| missing <= most) {
                    continue;
                }
                let with_one = cost(n, bought[n] + Decimal::ONE)?;
                if with_one - paid[n] <= left {
                    best = Some((missing, n, with_one));
                }
            }
            let Some((_, n, with_one)) = best else {
                break;
            };
            bought[n] += Decimal::ONE;
            paid[n] = with_one;
        }
    }
    let orders = bought
        .iter()
        .enumerate()
        .filter(|(_, q)| **q > Decimal::ZERO);
    orders.map(|(n, quantity)| make(n, *quantity)).collect()
}

/// What is above its target, from the broker with the most shares of it first.
fn sales(costs: Costs<'_>, share: &Share, price: Price, quantity: Decimal) -> Result<Vec<Order1>> {
    let mut left = quantity;
    let mut out = Vec::new();
    for part in &share.parts {
        // A fraction that a split left is paid out by the broker and cannot be sold.
        let here = part.quantity.floor().min(left);
        if here > Decimal::ZERO {
            out.push(order(costs, share, price, (Side::Sell, part.broker, here))?);
            left -= here;
        }
    }
    Ok(out)
}

/// The trades that bring `shares` to what `wish` says, and where that leaves them.
fn plan(wish: &Wish, shares: &[Share], costs: Costs<'_>) -> Result<Plan> {
    plan_in(ROUNDS, wish, shares, costs)
}

fn plan_in(rounds: usize, wish: &Wish, shares: &[Share], costs: Costs<'_>) -> Result<Plan> {
    let value = |share: &Share| {
        let price = share.price.as_ref().ok()?.as_decimal();
        share.held().checked_mul(price)
    };
    let new_cash = wish.cash.unwrap_or_default();
    // Far above any account, and far below what an exact number can hold after the sums below.
    let fits = |amount: Decimal| amount < MOST_MONEY;
    let mut priced = shares.iter().filter(|share| share.price.is_ok());
    if !fits(new_cash) || !priced.all(|share| value(share).is_some_and(fits)) {
        bail_invalid!("the amounts are too large to calculate with");
    }
    let total = shares.iter().filter_map(value).sum::<Decimal>() + new_cash;
    if total <= Decimal::ZERO {
        bail_invalid!(
            "none of your imported shares has a price now, so there is nothing to compare; try again later"
        );
    }
    // A purchase of a new share goes to the broker with the most money in shares.
    let mut at: BTreeMap<&str, (Decimal, Broker)> = BTreeMap::new();
    for share in shares {
        let price = share
            .price
            .as_ref()
            .map_or(Decimal::ZERO, |p| p.as_decimal());
        for part in &share.parts {
            let sum = at
                .entry(part.broker.id())
                .or_insert((Decimal::ZERO, part.broker));
            sum.0 += part.quantity * price;
        }
    }
    let main = at.values().max_by_key(|(sum, _)| *sum);
    let main = main.map_or(Broker::Csv, |(_, broker)| *broker);

    let steady = |share: &Share| {
        if share.unsure.is_some() {
            return true;
        }
        let (Some(target), Some(now)) = (wish.rule.target(&share.id), value(share)) else {
            return true;
        };
        let off = pct_of(now, total).unwrap_or_default() - target;
        let off = match wish.rule {
            Rule::Most(_) => off.max(Decimal::ZERO),
            Rule::Weights(_) => off.abs(),
        };
        wish.drift.is_some_and(|drift| off <= drift)
    };
    let dear = |trade: &Order1| {
        let most = trade.value * MOST_CHARGES_PCT / Decimal::ONE_HUNDRED;
        // A tiny sale can cost more than it brings.
        let brings_nothing = trade.side == "sell" && trade.cash <= Decimal::ZERO;
        brings_nothing || (wish.drift.is_some() && trade.fees > most)
    };
    // The charges make the whole smaller, and the weights are parts of the whole.
    let mut worth = total;
    let (mut made, mut left_out) = (Vec::new(), Vec::new());
    let mut cash_left = new_cash;
    // Purchases whose charges are too large. The others get the money.
    let mut too_dear: BTreeMap<InstrumentId, Order1> = BTreeMap::new();
    let mut settled = false;
    for _ in 0..rounds {
        let (mut trades, mut dropped): (Vec<Order1>, Vec<Order1>) = Default::default();
        let mut wanted = Vec::new();
        for share in shares.iter().filter(|share| !steady(share)) {
            let (Ok(price), Some(target)) = (&share.price, wish.rule.target(&share.id)) else {
                continue;
            };
            let exact = worth * target / Decimal::ONE_HUNDRED / price.as_decimal();
            let held = share.held();
            if held > exact && wish.cash.is_none() {
                let sold = sales(costs, share, *price, (held - exact).ceil())?;
                let (drop, keep): (Vec<_>, Vec<_>) = sold.into_iter().partition(dear);
                trades.extend(keep);
                dropped.extend(drop);
            }
            let more = (exact - held).floor();
            let buys = matches!(wish.rule, Rule::Weights(_)) && !too_dear.contains_key(&share.id);
            if more > Decimal::ZERO && buys {
                let broker = share.parts.first().map_or(main, |part| part.broker);
                wanted.push((share, *price, broker, more));
            }
        }
        let cash = new_cash + trades.iter().map(|t| t.cash).sum::<Decimal>();
        let bought = buys(costs, &wanted, cash)?;
        let (drop, keep): (Vec<_>, Vec<_>) = bought.into_iter().partition(dear);
        cash_left = cash - keep.iter().map(|t| t.cash).sum::<Decimal>();
        trades.extend(keep);
        let spent: Decimal = trades.iter().map(|t| t.fees + t.slippage).sum();
        let same = trades == made && drop.is_empty();
        too_dear.extend(drop.into_iter().map(|t| (t.id.clone(), t)));
        dropped.extend(too_dear.values().cloned());
        (made, left_out) = (trades, dropped);
        if same {
            settled = true;
            break;
        }
        worth = total - spent;
    }
    let sum = |side: &str, of: fn(&Order1) -> Decimal| -> Decimal {
        let own = made.iter().filter(|t| side.is_empty() || t.side == side);
        own.map(of).sum()
    };
    let after = total - sum("", |t| t.fees + t.slippage);
    let mut fees_by_broker: BTreeMap<&'static str, Decimal> = BTreeMap::new();
    for trade in &made {
        *fees_by_broker.entry(trade.broker.id()).or_default() += trade.fees;
    }
    let lines = shares.iter().map(|share| {
        let price = share.price.as_ref().ok().map(|p| p.as_decimal());
        let held = share.held();
        let own = made.iter().filter(|t| t.id == share.id);
        let change: Decimal = own
            .map(|t| {
                if t.side == "buy" {
                    t.quantity
                } else {
                    -t.quantity
                }
            })
            .sum();
        let weight = |quantity: Decimal, whole| pct_of(quantity.checked_mul(price?)?, whole);
        let mut line = Line {
            symbol: share.id.symbol().into(),
            brokers: share.parts.iter().map(|part| part.broker).collect(),
            price: price.map(|p| p.normalize()),
            price_time: share
                .made
                .as_ref()
                .map(|(_, ts_ns)| quotes::utc_time(*ts_ns)),
            made: share.made.clone(),
            price_is_old: share.is_old,
            quantity: held.normalize(),
            value: value(share).map(|v| v.normalize()),
            weight_pct: weight(held, total).map(|w| w.round_dp(4).normalize()),
            target_pct: wish.rule.target(&share.id).map(|w| w.normalize()),
            change: change.normalize(),
            quantity_after: (held + change).normalize(),
            weight_after_pct: weight(held + change, after).map(|w| w.round_dp(4).normalize()),
            note: None,
        };
        line.note = note(
            wish,
            share,
            &line,
            steady(share),
            left_out.iter().any(|t| t.id == share.id),
        );
        // Whole shares are not the reason when another round could still change the trade.
        if !settled && line.note.as_deref() == Some(WHOLE_SHARES) {
            line.note = Some("not reached: the plan did not settle with its own charges".into());
        }
        line
    });
    Ok(Plan {
        shares: lines.collect(),
        left_out: (left_out.iter())
            .map(|t| {
                format!(
                    "{} {} {} at {}: charges of {} on {}",
                    t.side,
                    t.quantity,
                    t.symbol,
                    t.broker.name(),
                    money(Some(t.fees)),
                    money(Some(t.value))
                )
            })
            .collect(),
        total: total.normalize(),
        new_cash,
        sold: sum("sell", |t| t.value).normalize(),
        bought: sum("buy", |t| t.value).normalize(),
        fees: sum("", |t| t.fees),
        fees_by_broker,
        slippage: sum("", |t| t.slippage).normalize(),
        cash_left: cash_left.normalize(),
        settled,
        trades: made,
    })
}

const WHOLE_SHARES: &str = "not reached with whole shares";

/// Why `line` is not at its target after the plan.
fn note(wish: &Wish, share: &Share, line: &Line, steady: bool, dear: bool) -> Option<String> {
    if let Err(why) = &share.price {
        return Some(format!("{why}, so it is in no number here"));
    }
    if let Some(why) = &share.unsure {
        return Some(format!("no trade is calculated: {why}"));
    }
    let Some(target) = line.target_pct else {
        return Some("not in the file, so it stays as it is".into());
    };
    let off = line.weight_after_pct? - target;
    let over = off > Decimal::ZERO;
    if matches!(wish.rule, Rule::Most(_)) && !over {
        return None;
    }
    if off.abs() < NEAR_POINTS && !(matches!(wish.rule, Rule::Most(_)) && over) {
        return None;
    }
    let price = line.price.unwrap_or_default();
    if steady {
        let now_off = line.weight_pct? - target;
        let now_pts = match wish.rule {
            Rule::Most(_) => now_off.max(Decimal::ZERO),
            Rule::Weights(_) => now_off.abs(),
        }
        .round_dp(1)
        .normalize();
        let after_pts = off.abs().round_dp(1).normalize();
        return Some(
            if matches!(wish.rule, Rule::Most(_)) && now_off <= Decimal::ZERO {
                format!(
                    "left alone: at or below its target before trades, {after_pts} points above after"
                )
            } else if now_pts == after_pts {
                format!("left alone: within `--drift` of its target, {now_pts} points away")
            } else {
                format!(
                    "left alone: within `--drift` of its target ({now_pts} points away before trades, {after_pts} after)"
                )
            },
        );
    }
    Some(if dear {
        if wish.drift.is_some() {
            "left out: the charges are more than 1% of the trade".into()
        } else {
            "left out: the sale costs more than it brings".into()
        }
    } else if over && wish.cash.is_some() {
        "above its target, and `--cash` sells nothing".into()
    } else if over {
        WHOLE_SHARES.into()
    } else if line.quantity_after.is_zero() {
        format!("not reached: one share costs {}", money(Some(price)))
    } else if price > Decimal::ZERO
        && line.quantity_after >= line.quantity
        && line.change >= Decimal::ZERO
    {
        "not reached: the money is not enough for more shares".into()
    } else {
        WHOLE_SHARES.into()
    })
}

/// The purchases that the shares of today are from, the oldest first, or why that is not known. What is sold is
/// taken from the oldest purchase, as depositories in India do.
fn lots(
    all: &[Trade],
    id: &InstrumentId,
    splits: &[Split],
    held: Decimal,
) -> Result<Vec<(NaiveDate, Decimal)>, String> {
    let own = |t: &&Trade| {
        t.symbol
            .parse::<InstrumentId>()
            .is_ok_and(|own| own.canonical() == *id)
    };
    let own: Vec<&Trade> = all.iter().filter(own).collect();
    if own.is_empty() {
        return Err("no trades of it are imported".into());
    }
    let mut changes: Vec<(NaiveDate, Option<SplitRatio>)> = splits
        .iter()
        .map(|s| (trades::india(s.ex_ns), s.ratio))
        .collect();
    changes.sort_by_key(|(day, _)| *day);
    let mut changes = changes.into_iter().peekable();
    let mut lots: Vec<(NaiveDate, Decimal)> = Vec::new();
    let unclear = || "a split of it has no clear ratio".to_string();
    let mut change = |lots: &mut Vec<(NaiveDate, Decimal)>, until: NaiveDate| {
        while let Some((_, ratio)) = changes.next_if(|(day, _)| *day <= until) {
            let ratio = ratio.ok_or_else(unclear)?;
            for (_, quantity) in lots.iter_mut() {
                *quantity = ratio.qty(*quantity).ok_or_else(unclear)?;
            }
            // The broker pays out the fraction that is left, as `trades::held` counts it. It comes off the newest.
            let sum: Decimal = lots.iter().map(|(_, quantity)| *quantity).sum();
            let mut fraction = sum.fract();
            for (_, quantity) in lots.iter_mut().rev() {
                let part = fraction.min(*quantity);
                *quantity -= part;
                fraction -= part;
            }
        }
        Ok::<(), String>(())
    };
    // What is bought and sold on one day never reaches the depository, so only the rest of a day counts.
    let mut days: BTreeMap<NaiveDate, Decimal> = BTreeMap::new();
    for trade in own {
        *days.entry(trade.date).or_default() += match trade.side {
            Side::Buy => trade.quantity,
            Side::Sell => -trade.quantity,
        };
    }
    for (day, quantity) in days {
        change(&mut lots, day)?;
        if quantity > Decimal::ZERO {
            lots.push((day, quantity));
        } else if !take(&mut lots, -quantity).1.is_zero() {
            return Err("the imported trades sell more of it than they buy".into());
        }
    }
    change(&mut lots, NaiveDate::MAX)?;
    let sum: Decimal = lots.iter().map(|(_, quantity)| *quantity).sum();
    if sum != held.floor() {
        return Err(format!(
            "the imported trades make {} shares of it, and the holdings have {}",
            sum.normalize(),
            held.normalize()
        ));
    }
    Ok(lots)
}

/// Take `quantity` from the oldest of `lots`. Returns what was taken, and what was missing.
fn take(
    lots: &mut Vec<(NaiveDate, Decimal)>,
    quantity: Decimal,
) -> (Vec<(NaiveDate, Decimal)>, Decimal) {
    let (mut left, mut taken) = (quantity, Vec::new());
    for (day, have) in lots.iter_mut() {
        let part = left.min(*have);
        if part > Decimal::ZERO {
            taken.push((*day, part));
            *have -= part;
            left -= part;
        }
    }
    lots.retain(|(_, have)| !have.is_zero());
    (taken, left)
}

/// How many of the `quantity` oldest shares were bought more than a year before `today`.
fn ages(mut lots: Vec<(NaiveDate, Decimal)>, quantity: Decimal, today: NaiveDate) -> Ages {
    let (taken, _) = take(&mut lots, quantity);
    let over = |day: NaiveDate| {
        day.checked_add_months(Months::new(12))
            .is_some_and(|year| today > year)
    };
    let held_over_a_year: Decimal = taken
        .iter()
        .filter(|(day, _)| over(*day))
        .map(|(_, q)| *q)
        .sum();
    Ages::Known {
        held_over_a_year: held_over_a_year.normalize(),
        held_a_year_or_less: (quantity - held_over_a_year).normalize(),
    }
}

/// Shares that an import left out and whose symbol nobody knows.
struct Nameless {
    /// Where they are.
    brokers: BTreeSet<&'static str>,
    /// The shares of which an import has the ISIN, so that each is known to be another one.
    others: BTreeSet<InstrumentId>,
}

impl Nameless {
    /// Whether one of them can be `id`, of which the user has `parts`. One file names a share only once.
    fn can_be(&self, id: &InstrumentId, parts: &[Part]) -> bool {
        let here = |broker: &str| parts.iter().any(|part| part.broker.id() == broker);
        !self.others.contains(id) && self.brokers.iter().any(|broker| !here(broker))
    }
}

/// The shares of each import with the price of now, those that only `rule` names included.
async fn shares<F: MarketFeed + 'static>(
    feed: &Arc<F>,
    imports: &[(Broker, Shown)],
    (left_out, nameless): (&BTreeSet<InstrumentId>, &Nameless),
    rule: &Rule,
    now_ns: i64,
    cfg: &WorkspaceConfig,
) -> Vec<Share> {
    let mut unsure: BTreeMap<InstrumentId, String> = BTreeMap::new();
    for id in left_out {
        unsure.insert(
            id.clone(),
            "you have shares of it that your import left out".into(),
        );
    }
    for (_, shown) in imports {
        let split = shown.split.iter().filter(|(_, corrected)| !corrected);
        for (id, _) in split {
            let why = "its number of shares changed, see the note on its split";
            unsure.insert(id.canonical(), why.into());
        }
        for lot in &shown.cfg.lots {
            if shown.unknown.contains(&plain_name(&lot.symbol)) {
                let why = "it is not known whether it was split since your file";
                unsure
                    .entry(lot.symbol.canonical())
                    .or_insert_with(|| why.into());
            }
        }
    }
    let mut parts: BTreeMap<InstrumentId, Vec<Part>> = BTreeMap::new();
    for (broker, shown) in imports {
        for lot in &shown.cfg.lots {
            let parts = parts.entry(lot.symbol.canonical()).or_default();
            let (broker, quantity) = (*broker, lot.qty.as_decimal());
            parts.push(Part { broker, quantity });
        }
    }
    if let Rule::Weights(weights) = rule {
        for id in weights.keys() {
            parts.entry(id.clone()).or_default();
        }
    }
    for (id, parts) in &parts {
        if nameless.can_be(id, parts) {
            let why = "your import left out a share without a symbol, which could be this one";
            unsure.entry(id.clone()).or_insert_with(|| why.into());
        }
    }
    let ids: Vec<InstrumentId> = parts.keys().cloned().collect();
    let quotes = statusbar::fetch_all(feed, &ids).await;
    let out = parts
        .into_iter()
        .zip(quotes)
        .map(|((id, mut parts), quote)| {
            parts.sort_by_key(|part| std::cmp::Reverse(part.quantity));
            let currency = |quoted: &Quoted| quoted.tick.instrument.quote_currency().ok();
            let quote = match quote {
                Ok(quoted) if currency(&quoted).is_some_and(|own| own != Currency::INR) => {
                    Err("its price is not in rupees".to_string())
                }
                Ok(quoted) => Ok(quoted),
                Err(_) => Err("there is no price of it now".into()),
            };
            let last = last_trading_day_before(&id, exchange_date(&id, now_ns), &cfg.holidays);
            let made = quote
                .as_ref()
                .ok()
                .map(|quoted| (quoted.source.clone(), quoted.tick.ts_ns));
            let day = made.as_ref().map(|(_, ts_ns)| exchange_date(&id, *ts_ns));
            Share {
                price: quote.map(|quoted| quoted.tick.last),
                made,
                is_old: day.zip(last).is_some_and(|(day, last)| day < last),
                unsure: unsure.get(&id).cloned(),
                parts,
                id,
            }
        });
    out.collect()
}

/// Everything the command shows.
#[derive(Debug, Serialize)]
struct Preview {
    preview_only: bool,
    currency: &'static str,
    rule: String,
    drift: Option<String>,
    #[serde(flatten)]
    plan: Plan,
    /// Why the numbers can be wrong.
    warnings: Vec<String>,
    /// How old the imports are, and what was done about splits.
    notes: Vec<String>,
    note: &'static str,
}

async fn preview<F: MarketFeed + 'static>(
    feed: &Arc<F>,
    folder: &Path,
    args: &RebalanceArgs,
    cfg: &WorkspaceConfig,
    now_ns: i64,
) -> Result<Preview> {
    let wish = args.wish()?;
    let (imports, failure) = splits::by_broker(&**feed, folder, now_ns).await?;
    if imports.is_empty() {
        bail_invalid!("no shares are imported yet; run `stockwise holdings import` first");
    }
    let mut warnings = Vec::new();
    let snapshots = splits::saved(folder)?;
    let saved: BTreeMap<String, String> = read_json(&folder.join(SYMBOLS))?.unwrap_or_default();
    // A share that one broker's file left out can be in that of another one, also under an older symbol.
    let mut known: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (isin, symbol) in saved {
        known.entry(isin).or_default().insert(symbol);
    }
    let held = snapshots.iter().flat_map(|s| &s.holdings);
    let held = held.filter(|h| !h.isin.is_empty());
    for share in held.clone() {
        let symbols = known.entry(share.isin.clone()).or_default();
        symbols.insert(share.symbol.clone());
    }
    let missing = snapshots.iter().flat_map(|s| &s.left_out);
    let left_out: BTreeSet<InstrumentId> = missing
        .clone()
        .filter_map(|left| known.get(&left.isin))
        .flatten()
        .filter_map(|symbol| symbol.parse::<InstrumentId>().ok())
        .map(|id| id.canonical())
        .collect();
    if missing.clone().next().is_some() {
        warnings.push(format!(
            "{} share(s) that your import left out are in no number here. If one of them is in your target, what you \
             have of it is not counted",
            missing.clone().count()
        ));
    }
    for snapshot in &snapshots {
        let own = trades::saved(folder, snapshot.broker)?;
        let newest = own.iter().map(|trade| trade.date).max();
        if let Some((as_of, newest)) = snapshot
            .as_of
            .zip(newest)
            .filter(|(as_of, newest)| newest > as_of)
        {
            warnings.push(format!(
                "your {} holdings are as of {as_of}, and you imported trades up to {newest}. The later ones are not \
                 counted; import a new holdings file",
                snapshot.broker.name()
            ));
        }
    }
    let nameless = missing.filter(|left| !known.contains_key(&left.isin));
    let nameless: Vec<&str> = nameless.map(|left| left.isin.as_str()).collect();
    if !nameless.is_empty() {
        let hint = nameless
            .iter()
            .copied()
            .find(|isin| !isin.is_empty())
            .map_or(String::new(), |isin| {
                format!(". Import the file again with `--match {isin}=SYMBOL` to name one")
            });
        warnings.push(format!(
            "{} of the left out shares have no known symbol, so nothing is traded that could be one of them{hint}",
            nameless.len()
        ));
    }
    let unknown = |s: &&Snapshot| s.left_out.iter().any(|l| !known.contains_key(&l.isin));
    let others = held.filter_map(|h| h.symbol.parse::<InstrumentId>().ok());
    let unnamed = Nameless {
        brokers: snapshots
            .iter()
            .filter(unknown)
            .map(|s| s.broker.id())
            .collect(),
        others: others.map(|id| id.canonical()).collect(),
    };
    let left_out = (&left_out, &unnamed);
    let shares = shares(feed, &imports, left_out, &wish.rule, now_ns, cfg).await;
    let names = |some: &dyn Fn(&Share) -> bool| {
        let some = shares.iter().filter(|s| !s.parts.is_empty() && some(s));
        some.map(|s| s.id.symbol()).collect::<Vec<_>>().join(", ")
    };
    let (unpriced, unsure) = (names(&|s| s.price.is_err()), names(&|s| s.unsure.is_some()));
    if !unpriced.is_empty() {
        warnings.push(format!(
            "there is no price for {unpriced}, so the other shares seem larger than they are and the trades can be \
             wrong"
        ));
    }
    if !unsure.is_empty() {
        warnings.push(format!(
            "it is not certain how many shares you have of {unsure}, so every weight can be wrong"
        ));
    }
    let costs = |broker: Broker, id: &InstrumentId| {
        let list = broker.price_list().unwrap_or(cfg.charges);
        list.for_instrument(id).at(now_ns)
    };
    let mut plan = plan(&wish, &shares, &costs)?;
    if !plan.settled {
        warnings.push("the plan did not settle with its own charges, so a weight can be slightly off its target".into());
    }
    let saved_trades = if plan.trades.iter().any(|t| t.side == "sell") {
        super::saved_trades(folder)?
    } else {
        Vec::new()
    };
    let today = trades::india(now_ns);
    for (broker, shown) in &imports {
        let sold: BTreeSet<InstrumentId> = (plan.trades.iter())
            .filter(|t| t.side == "sell" && t.broker == *broker)
            .map(|t| t.id.clone())
            .collect();
        if sold.is_empty() {
            continue;
        }
        let mut all: Vec<Trade> = saved_trades
            .iter()
            .filter(|(own, _)| own == broker)
            .flat_map(|(_, trades)| trades.iter().cloned())
            .collect();
        all.retain(|t| {
            t.symbol
                .parse::<InstrumentId>()
                .is_ok_and(|id| sold.contains(&id.canonical()))
        });
        let splits = trades::splits(&**feed, &all, now_ns).await;
        for trade in plan
            .trades
            .iter_mut()
            .filter(|t| t.side == "sell" && t.broker == *broker)
        {
            let same = |id: &InstrumentId| id.canonical() == trade.id;
            let held = shown.cfg.lots.iter().filter(|lot| same(&lot.symbol));
            let held: Decimal = held.map(|lot| lot.qty.as_decimal()).sum();
            let own = splits
                .iter()
                .find(|(name, _)| name.parse().is_ok_and(|id| same(&id)));
            let found = match own {
                Some((_, Err(_))) => Err("it is not known whether it was split".to_string()),
                Some((_, Ok(splits))) => lots(&all, &trade.id, splits, held),
                None => lots(&all, &trade.id, &[], held),
            };
            trade.ages = Some(match found {
                Ok(lots) => ages(lots, trade.quantity, today),
                Err(not_known) => Ages::Unknown { not_known },
            });
        }
    }
    let mut notes: Vec<String> = Vec::new();
    for (_, shown) in &imports {
        notes.extend(shown.dates.iter().cloned());
        notes.extend(shown.changes(failure.as_deref()));
    }
    let old: Vec<&str> = (shares.iter().filter(|s| s.is_old))
        .map(|s| s.id.symbol())
        .collect();
    if !old.is_empty() {
        warnings.push(format!(
            "the price is older than the last session for: {}",
            old.join(", ")
        ));
    }
    if plan.trades.iter().any(|t| t.broker.price_list().is_none()) {
        notes.push(
            "a CSV file names no broker, so its charges are those of `charges` in your settings"
                .into(),
        );
    }
    if !cfg.lots.is_empty() {
        notes.push("shares typed under `[[lots]]` are not counted, only imported ones".into());
    }
    Ok(Preview {
        preview_only: true,
        currency: "INR",
        rule: args.rule_text(),
        drift: args.drift.clone(),
        plan,
        warnings,
        notes,
        note: NO_ORDER,
    })
}

fn pct(value: Option<Decimal>) -> String {
    value.map_or_else(|| "-".into(), |v| format!("{:.1}%", v.round_dp(1)))
}

fn text(preview: &Preview, prices: Option<String>) -> String {
    let plan = &preview.plan;
    let mut out = format!("{NO_ORDER}\nTarget: {}", preview.rule);
    if let Some(drift) = &preview.drift {
        out += &format!(
            ", and nothing within {} points of it",
            drift.trim().trim_end_matches('%')
        );
    }
    for warning in &preview.warnings {
        out += &format!("\nWarning: {warning}.");
    }
    out += &format!(
        "\n\n{:<16} {:>10} {:>12} {:>8} {:>8} {:>8} {:>10} {:>8}",
        "SYMBOL", "QTY", "PRICE", "NOW", "TARGET", "CHANGE", "QTY AFTER", "AFTER"
    );
    for line in &plan.shares {
        let change = if line.change.is_zero() {
            "-".to_string()
        } else {
            format!("{:+}", line.change)
        };
        out += &format!(
            "\n{:<16} {:>10} {:>12} {:>8} {:>8} {:>8} {:>10} {:>8}",
            line.symbol,
            line.quantity.round_dp(4).normalize().to_string(),
            money(line.price),
            pct(line.weight_pct),
            pct(line.target_pct),
            change,
            line.quantity_after.round_dp(4).normalize().to_string(),
            pct(line.weight_after_pct)
        );
    }
    if plan.trades.is_empty() {
        out += "\n\nNo trade is needed for this target.";
    } else {
        out += &format!(
            "\n\n{:<5} {:>8} {:<16} {:<8} {:>14} {:>10}",
            "TRADE", "QTY", "SYMBOL", "BROKER", "VALUE", "CHARGES"
        );
    }
    for trade in &plan.trades {
        out += &format!(
            "\n{:<5} {:>8} {:<16} {:<8} {:>14} {:>10}",
            trade.side,
            trade.quantity.to_string(),
            trade.symbol,
            trade.broker.name(),
            money(Some(trade.value)),
            money(Some(trade.fees))
        );
    }
    out += "\n";
    for trade in &plan.trades {
        let held = match &trade.ages {
            None => continue,
            Some(Ages::Known {
                held_over_a_year,
                held_a_year_or_less,
            }) => format!(
                "the oldest first, {held_over_a_year} were held for more than a year and {held_a_year_or_less} for \
                 a year or less"
            ),
            Some(Ages::Unknown { not_known }) => {
                format!("not known for how long they were held: {not_known}")
            }
        };
        out += &format!("\n{} at {}: {held}", trade.symbol, trade.broker.name());
    }
    for (label, amount) in [
        ("All shares and new money", plan.total),
        ("Sales", plan.sold),
        ("Purchases", plan.bought),
        ("Estimated charges", plan.fees),
        ("Assumed slippage", plan.slippage),
        ("Cash left over", plan.cash_left),
    ] {
        out += &format!("\n{label:<26} {:>14} INR", money(Some(amount)));
        if label == "Estimated charges" && plan.fees_by_broker.len() > 1 {
            let each = plan.fees_by_broker.iter();
            let each: Vec<String> = each
                .map(|(name, fees)| format!("{name} {}", money(Some(*fees))))
                .collect();
            out += &format!(" ({})", each.join(", "));
        }
    }
    out += "\n";
    for line in &plan.shares {
        if let Some(note) = &line.note {
            out += &format!("\n{}: {note}", line.symbol);
        }
    }
    for trade in &plan.left_out {
        out += &format!("\nleft out: {trade}");
    }
    for note in &preview.notes {
        out += &format!("\nnote: {note}");
    }
    if let Some(prices) = prices {
        out += &format!("\nprices: {prices}");
    }
    out + "\nThe weights are yours, and the charges are an estimate at the last price. This is a calculation and no advice."
}

pub(super) async fn run(
    args: &RebalanceArgs,
    cfg: &WorkspaceConfig,
    format: OutputFormat,
) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`holdings rebalance` has no CSV output; use `--json`");
    }
    let feed = Arc::new(KeylessRouter::new().context("failed to initialize the price feed")?);
    let preview = preview(&feed, &folder()?, args, cfg, now_ns()).await?;
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&preview)?);
        return Ok(());
    }
    let made = preview
        .plan
        .shares
        .iter()
        .filter_map(|line| line.made.as_ref());
    let made = made.map(|(source, ts_ns)| (source.as_str(), *ts_ns));
    println!("{}", text(&preview, quotes::prices_note(made, &Local)));
    Ok(())
}

#[cfg(test)]
#[path = "rebalance_tests.rs"]
mod tests;
