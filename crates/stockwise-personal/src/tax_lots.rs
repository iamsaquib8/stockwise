//! FIFO tax-lot reconstruction, STCL/LTCG awareness, and round-trip charge previews.
//!
//! Strictly **educational lot math and awareness** — not tax filing or tax advice.

use chrono::{Datelike, NaiveDate, NaiveTime};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use stockwise_engine::{CostModel, PriceList};
use stockwise_types::{Currency, InstrumentId, Price, Qty, Side, SplitRatio};
use thiserror::Error;

/// Shown in CLI, JSON, and CSV output so nobody mistakes lot math for tax advice.
pub const DISCLAIMER: &str = "Educational lot math only — not tax filing or tax advice. \
Verify holding periods, exemptions, rates, and broker charges with a qualified tax professional.";

/// Number of days before financial year end when the pre-FY-close alert activates.
pub const FY_CLOSE_ALERT_WINDOW_DAYS: i64 = 45;

/// Errors returned by [`FinancialYear`] parsing and [`TaxRules`] validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TaxError {
    #[error("invalid financial year `{0}`; expected format like `2026-27`")]
    InvalidFinancialYear(String),
    #[error("invalid tax rules: {0}")]
    InvalidRules(String),
}

/// Holding-period classification for a capital gain/loss lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaxTerm {
    /// Short-term (`holding_days <= rules.long_term_days`).
    ShortTerm,
    /// Long-term (`holding_days > rules.long_term_days`).
    LongTerm,
}

impl TaxTerm {
    /// Short display label (`"ST"` or `"LT"`).
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::ShortTerm => "ST",
            Self::LongTerm => "LT",
        }
    }
}

/// Configurable jurisdiction and holding-period rules.
///
/// Defaults match Indian listed equities (April–March FY, >365 days LT, ₹1.25L Section 112A
/// annual exemption, 20% STCG and 12.5% LTCG educational reference rates).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaxRules {
    pub jurisdiction: String,
    /// Holding days strictly above this threshold classify as [`TaxTerm::LongTerm`].
    pub long_term_days: i64,
    /// Annual tax-free LTCG allowance (₹1,25,000 for Indian listed equities under Sec. 112A).
    pub ltcg_exemption: Decimal,
    /// Reference STCG rate as a fraction (e.g. `0.20` for 20%).
    pub stcg_rate: Decimal,
    /// Reference LTCG rate above exemption as a fraction (e.g. `0.125` for 12.5%).
    pub ltcg_rate: Decimal,
    /// Month in which the financial year begins (`4` for April).
    pub fy_start_month: u32,
    /// Day in which the financial year begins (`1` for April 1).
    pub fy_start_day: u32,
}

impl Default for TaxRules {
    fn default() -> Self {
        Self::india_listed_equity()
    }
}

impl TaxRules {
    /// Indian listed equity defaults (FY Apr 1 – Mar 31, >365 days LT, ₹1.25L LTCG allowance).
    #[must_use]
    pub fn india_listed_equity() -> Self {
        Self {
            jurisdiction: "in-listed-equity".into(),
            long_term_days: 365,
            ltcg_exemption: dec!(125000),
            stcg_rate: dec!(0.20),
            ltcg_rate: dec!(0.125),
            fy_start_month: 4,
            fy_start_day: 1,
        }
    }

    /// Validate rule bounds.
    pub fn validate(&self) -> Result<(), TaxError> {
        if self.long_term_days < 0 {
            return Err(TaxError::InvalidRules(
                "long_term_days must be non-negative".into(),
            ));
        }
        if self.ltcg_exemption < Decimal::ZERO {
            return Err(TaxError::InvalidRules(
                "ltcg_exemption must be non-negative".into(),
            ));
        }
        if self.stcg_rate < Decimal::ZERO || self.stcg_rate > Decimal::ONE {
            return Err(TaxError::InvalidRules(
                "stcg_rate must be between 0 and 1".into(),
            ));
        }
        if self.ltcg_rate < Decimal::ZERO || self.ltcg_rate > Decimal::ONE {
            return Err(TaxError::InvalidRules(
                "ltcg_rate must be between 0 and 1".into(),
            ));
        }
        if !(1..=12).contains(&self.fy_start_month) || !(1..=28).contains(&self.fy_start_day) {
            return Err(TaxError::InvalidRules(
                "invalid financial year start month/day".into(),
            ));
        }
        Ok(())
    }

    /// Classify a holding period in calendar days.
    #[must_use]
    pub const fn classify(&self, holding_days: i64) -> TaxTerm {
        if holding_days > self.long_term_days {
            TaxTerm::LongTerm
        } else {
            TaxTerm::ShortTerm
        }
    }
}

/// An inclusive financial year span (e.g. `2026-04-01` to `2027-03-31` for `2026-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinancialYear {
    pub start: NaiveDate,
    pub end: NaiveDate,
}

impl FinancialYear {
    /// Parse an Indian-style financial year label like `"2026-27"`.
    pub fn parse(label: &str) -> Result<Self, TaxError> {
        let trimmed = label.trim();
        let (start_str, end_str) = trimmed
            .split_once('-')
            .ok_or_else(|| TaxError::InvalidFinancialYear(label.into()))?;
        if start_str.len() != 4 || end_str.len() != 2 {
            return Err(TaxError::InvalidFinancialYear(label.into()));
        }
        let start_year: i32 = start_str
            .parse()
            .map_err(|_| TaxError::InvalidFinancialYear(label.into()))?;
        let end_short: i32 = end_str
            .parse()
            .map_err(|_| TaxError::InvalidFinancialYear(label.into()))?;
        if (start_year + 1).rem_euclid(100) != end_short {
            return Err(TaxError::InvalidFinancialYear(label.into()));
        }
        let start = NaiveDate::from_ymd_opt(start_year, 4, 1)
            .ok_or_else(|| TaxError::InvalidFinancialYear(label.into()))?;
        let end = NaiveDate::from_ymd_opt(start_year + 1, 3, 31)
            .ok_or_else(|| TaxError::InvalidFinancialYear(label.into()))?;
        Ok(Self { start, end })
    }

    /// Return the financial year containing `date` given start month/day rules.
    #[must_use]
    pub fn containing(date: NaiveDate, start_month: u32, start_day: u32) -> Self {
        let year = date.year();
        let this_year_start = NaiveDate::from_ymd_opt(year, start_month, start_day)
            .unwrap_or_else(|| NaiveDate::from_ymd_opt(year, 4, 1).expect("valid date"));
        let start = if date >= this_year_start {
            this_year_start
        } else {
            NaiveDate::from_ymd_opt(year - 1, start_month, start_day)
                .unwrap_or_else(|| NaiveDate::from_ymd_opt(year - 1, 4, 1).expect("valid date"))
        };
        let next_start = NaiveDate::from_ymd_opt(start.year() + 1, start_month, start_day)
            .unwrap_or_else(|| {
                NaiveDate::from_ymd_opt(start.year() + 1, 4, 1).expect("valid date")
            });
        let end = next_start
            .pred_opt()
            .expect("financial year end precedes next start");
        Self { start, end }
    }

    /// Canonical label such as `"2026-27"`.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "{}-{:02}",
            self.start.year(),
            self.end.year().rem_euclid(100)
        )
    }

    /// Whether `date` falls within `[start, end]` inclusive.
    #[must_use]
    pub fn contains(&self, date: NaiveDate) -> bool {
        date >= self.start && date <= self.end
    }

    /// Days remaining from `as_of` until `self.end` (inclusive of end day), or `None` if past.
    #[must_use]
    pub fn days_until_end(&self, as_of: NaiveDate) -> Option<i64> {
        let days = (self.end - as_of).num_days();
        (days >= 0).then_some(days)
    }
}

/// One dated buy or sell trade normalized for the FIFO engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaxTrade {
    pub id: String,
    pub date: NaiveDate,
    pub time: Option<NaiveTime>,
    pub side: Side,
    pub isin: String,
    pub symbol: String,
    pub exchange: String,
    pub quantity: Decimal,
    pub price: Decimal,
    pub value: Decimal,
    /// Actual broker-reported charges if known (`None` is treated as zero and noted).
    pub charges: Option<Decimal>,
    /// Broker price list used for round-trip charge previews on lots from this trade.
    pub broker: Option<PriceList>,
}

/// A corporate split or bonus issue affecting open lots on or after `ex_date`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaxSplit {
    pub ex_date: NaiveDate,
    pub ratio: SplitRatio,
}

/// An open lot remaining after FIFO matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLot {
    pub symbol: String,
    pub isin: String,
    pub acquired_date: NaiveDate,
    pub quantity: Decimal,
    pub unit_cost: Decimal,
    pub total_cost: Decimal,
    pub buy_charges: Decimal,
    #[serde(skip)]
    pub broker: Option<PriceList>,
}

/// A closed lot realized by matching a sell against a FIFO buy lot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedLot {
    pub symbol: String,
    pub isin: String,
    pub acquired_date: NaiveDate,
    pub sold_date: NaiveDate,
    pub holding_days: i64,
    pub term: TaxTerm,
    pub quantity: Decimal,
    pub cost_basis: Decimal,
    pub proceeds: Decimal,
    pub buy_charges: Decimal,
    pub sell_charges: Decimal,
    pub gain: Decimal,
}

/// Estimated buy+sell round-trip delivery charges for a hypothetical harvest trade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundTripCharges {
    pub broker: String,
    pub sell_fees: Decimal,
    pub buy_fees: Decimal,
    pub total: Decimal,
}

/// An open lot marked against `as_of` price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnrealizedLot {
    pub symbol: String,
    pub isin: String,
    pub acquired_date: NaiveDate,
    pub holding_days: i64,
    pub term: TaxTerm,
    pub quantity: Decimal,
    pub unit_cost: Decimal,
    pub total_cost: Decimal,
    pub buy_charges: Decimal,
    pub market_price: Decimal,
    pub market_value: Decimal,
    pub unrealized_gain: Decimal,
}

/// An unrealized short-term loss lot eligible for STCL harvesting awareness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestCandidate {
    pub symbol: String,
    pub isin: String,
    pub acquired_date: NaiveDate,
    pub holding_days: i64,
    pub quantity: Decimal,
    pub unit_cost: Decimal,
    pub market_price: Decimal,
    pub harvestable_loss: Decimal,
    pub estimated_tax_impact: Decimal,
    pub round_trip_charges: RoundTripCharges,
    pub net_benefit: Decimal,
}

/// A long-term gain lot suggested to consider utilizing remaining LTCG exemption headroom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LtcgCandidate {
    pub symbol: String,
    pub isin: String,
    pub acquired_date: NaiveDate,
    pub holding_days: i64,
    pub available_quantity: Decimal,
    pub suggested_quantity: Decimal,
    pub unit_cost: Decimal,
    pub market_price: Decimal,
    pub estimated_gain: Decimal,
    pub estimated_tax_saved: Decimal,
    pub round_trip_charges: RoundTripCharges,
    pub net_benefit: Decimal,
}

/// Realized capital gains/losses and exemption tracking for a single financial year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FySummary {
    pub fy: String,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub realized_stcg: Decimal,
    /// Negative or zero sum of realized short-term losses.
    pub realized_stcl: Decimal,
    pub net_st: Decimal,
    pub realized_ltcg: Decimal,
    /// Negative or zero sum of realized long-term losses.
    pub realized_ltcl: Decimal,
    pub net_lt: Decimal,
    pub ltcg_exemption: Decimal,
    pub ltcg_exemption_used: Decimal,
    pub ltcg_headroom: Decimal,
    pub taxable_stcg: Decimal,
    pub taxable_ltcg: Decimal,
    pub estimated_stcg_tax: Decimal,
    pub estimated_ltcg_tax: Decimal,
}

/// Pre-March 31 financial year close awareness alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FyCloseAlert {
    pub fy: String,
    pub days_left: i64,
    pub ltcg_headroom: Decimal,
    pub stcl_candidate_count: usize,
    pub stcl_total: Decimal,
    pub message: String,
}

/// Complete FIFO tax-lot and harvest awareness report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaxReport {
    pub disclaimer: String,
    pub as_of: NaiveDate,
    pub fy: FySummary,
    pub rules: TaxRules,
    pub closed_lots: Vec<ClosedLot>,
    pub open_lots: Vec<OpenLot>,
    pub unrealized_lots: Vec<UnrealizedLot>,
    pub stcl_candidates: Vec<HarvestCandidate>,
    pub ltcg_candidates: Vec<LtcgCandidate>,
    pub alert: Option<FyCloseAlert>,
    pub notes: Vec<String>,
}

/// Estimate exact Groww/Zerodha (or generic Indian delivery) buy+sell round-trip charges.
#[must_use]
pub fn estimate_round_trip(
    symbol: &str,
    qty: Decimal,
    market_price: Decimal,
    broker: Option<PriceList>,
) -> RoundTripCharges {
    let broker_name = match broker {
        Some(PriceList::Groww) => "groww",
        Some(PriceList::Zerodha) => "zerodha",
        Some(PriceList::Usual) | None => "in-delivery",
    };
    let qty_pos = qty.max(Decimal::ZERO);
    let price_pos = market_price.max(Decimal::ZERO);
    if qty_pos.is_zero() || price_pos.is_zero() {
        return RoundTripCharges {
            broker: broker_name.into(),
            sell_fees: Decimal::ZERO,
            buy_fees: Decimal::ZERO,
            total: Decimal::ZERO,
        };
    }

    let (model, currency) = match (symbol.parse::<InstrumentId>(), broker) {
        (Ok(id), Some(list)) => {
            let is_indian = id.is_indian_market();
            (
                list.for_instrument(&id),
                id.quote_currency().unwrap_or(if is_indian {
                    Currency::INR
                } else {
                    Currency::USD
                }),
            )
        }
        (Ok(id), None) => {
            let is_indian = id.is_indian_market();
            let model = if is_indian {
                CostModel::in_delivery()
            } else {
                CostModel::for_instrument(&id)
            };
            let currency = id.quote_currency().unwrap_or(if is_indian {
                Currency::INR
            } else {
                Currency::USD
            });
            (model, currency)
        }
        (Err(_), _) => (CostModel::in_delivery(), Currency::INR),
    };
    let Ok(price) = Price::try_new(price_pos) else {
        return RoundTripCharges {
            broker: broker_name.into(),
            sell_fees: Decimal::ZERO,
            buy_fees: Decimal::ZERO,
            total: Decimal::ZERO,
        };
    };
    let sell_fees = model
        .compute_fees(Side::Sell, price, Qty::new(qty_pos), Decimal::ONE, currency)
        .amount;
    let buy_fees = model
        .compute_fees(Side::Buy, price, Qty::new(qty_pos), Decimal::ONE, currency)
        .amount;
    RoundTripCharges {
        broker: broker_name.into(),
        sell_fees,
        buy_fees,
        total: sell_fees + buy_fees,
    }
}

/// Build a pre-March 31 awareness alert when within [`FY_CLOSE_ALERT_WINDOW_DAYS`] of FY end.
#[must_use]
pub fn fy_close_alert(
    as_of: NaiveDate,
    fy: &FinancialYear,
    ltcg_headroom: Decimal,
    stcl_candidate_count: usize,
    stcl_total: Decimal,
) -> Option<FyCloseAlert> {
    let days_left = fy.days_until_end(as_of)?;
    if days_left > FY_CLOSE_ALERT_WINDOW_DAYS {
        return None;
    }
    if ltcg_headroom <= Decimal::ZERO && stcl_candidate_count == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if ltcg_headroom > Decimal::ZERO {
        parts.push(format!(
            "₹{} LTCG exemption headroom remaining",
            ltcg_headroom.round_dp(2)
        ));
    }
    if stcl_candidate_count > 0 {
        parts.push(format!(
            "{stcl_candidate_count} STCL lot(s) totalling ₹{}",
            stcl_total.round_dp(2)
        ));
    }
    let day_word = if days_left == 1 { "day" } else { "days" };
    let message = format!(
        "FY {} ends in {days_left} {day_word} ({}): {} — educational check only, not tax advice.",
        fy.label(),
        fy.end,
        parts.join("; ")
    );
    Some(FyCloseAlert {
        fy: fy.label(),
        days_left,
        ltcg_headroom,
        stcl_candidate_count,
        stcl_total,
        message,
    })
}

/// Compute FIFO tax lots, FY summary, STCL harvest candidates, and LTCG headroom suggestions.
///
/// Pure and offline: pass pre-fetched `splits` and `prices` keyed by symbol.
pub fn compute_report(
    trades: &[TaxTrade],
    splits: &BTreeMap<String, Vec<TaxSplit>>,
    prices: &BTreeMap<String, Decimal>,
    fy: FinancialYear,
    as_of: NaiveDate,
    rules: &TaxRules,
    default_broker: Option<PriceList>,
) -> TaxReport {
    let cutoff = as_of.min(fy.end);
    let mut notes = Vec::new();
    let mut by_symbol: BTreeMap<&str, Vec<&TaxTrade>> = BTreeMap::new();
    let mut missing_charges_count = 0usize;

    for trade in trades.iter().filter(|t| t.date <= cutoff) {
        if trade.charges.is_none() {
            missing_charges_count += 1;
        }
        by_symbol.entry(&trade.symbol).or_default().push(trade);
    }
    if missing_charges_count > 0 {
        notes.push(format!(
            "{missing_charges_count} trade(s) have no recorded broker charges; treated as ₹0 in cost/proceeds."
        ));
    }

    let mut closed_lots = Vec::new();
    let mut open_lots = Vec::new();

    for (symbol, mut sym_trades) in by_symbol {
        sym_trades.sort_by_key(|t| {
            let side_rank = match t.side {
                Side::Buy => 0u8,
                Side::Sell => 1u8,
            };
            // Keep untimed buys ahead of sells (and untimed sells after timed trades)
            // using a strictly transitive 3-bucket sort key.
            let (bucket, time) = match (t.time, t.side) {
                (None, Side::Buy) => (0u8, NaiveTime::MIN),
                (Some(tm), _) => (1u8, tm),
                (None, Side::Sell) => (2u8, NaiveTime::MIN),
            };
            (t.date, bucket, time, side_rank, t.id.as_str())
        });
        let mut sym_splits = splits.get(symbol).cloned().unwrap_or_default();
        sym_splits.sort_by_key(|s| s.ex_date);
        let mut split_iter = sym_splits.into_iter().peekable();
        let mut queue: VecDeque<OpenLot> = VecDeque::new();
        let mut unmatched_sell = Decimal::ZERO;

        for trade in sym_trades {
            while let Some(split) = split_iter.next_if(|s| s.ex_date <= trade.date) {
                apply_split(&mut queue, split.ratio, symbol, &mut notes);
            }
            match trade.side {
                Side::Buy => {
                    if trade.quantity <= Decimal::ZERO {
                        continue;
                    }
                    let total_cost = if trade.value > Decimal::ZERO {
                        trade.value
                    } else {
                        trade.quantity * trade.price
                    };
                    let unit_cost = total_cost / trade.quantity;
                    queue.push_back(OpenLot {
                        symbol: trade.symbol.clone(),
                        isin: trade.isin.clone(),
                        acquired_date: trade.date,
                        quantity: trade.quantity,
                        unit_cost,
                        total_cost,
                        buy_charges: trade.charges.unwrap_or(Decimal::ZERO),
                        broker: trade.broker.or(default_broker),
                    });
                }
                Side::Sell => {
                    if trade.quantity <= Decimal::ZERO {
                        continue;
                    }
                    let total_proceeds = if trade.value > Decimal::ZERO {
                        trade.value
                    } else {
                        trade.quantity * trade.price
                    };
                    let total_sell_charges = trade.charges.unwrap_or(Decimal::ZERO);
                    let mut remaining_qty = trade.quantity;
                    let mut remaining_proceeds = total_proceeds;
                    let mut remaining_sell_charges = total_sell_charges;

                    while remaining_qty > Decimal::ZERO {
                        let Some(front) = queue.front_mut() else {
                            unmatched_sell += remaining_qty;
                            break;
                        };
                        let matched = remaining_qty.min(front.quantity);
                        let is_last_match = matched == remaining_qty;
                        let is_full_lot = matched == front.quantity;

                        let cost_basis = if is_full_lot {
                            front.total_cost
                        } else {
                            (front.total_cost * matched / front.quantity).round_dp(2)
                        };
                        let buy_charges = if is_full_lot {
                            front.buy_charges
                        } else {
                            (front.buy_charges * matched / front.quantity).round_dp(2)
                        };
                        let proceeds = if is_last_match {
                            remaining_proceeds
                        } else {
                            (total_proceeds * matched / trade.quantity).round_dp(2)
                        };
                        let sell_charges = if is_last_match {
                            remaining_sell_charges
                        } else {
                            (total_sell_charges * matched / trade.quantity).round_dp(2)
                        };

                        let holding_days = (trade.date - front.acquired_date).num_days();
                        let term = rules.classify(holding_days);
                        let gain = proceeds - cost_basis - buy_charges - sell_charges;

                        closed_lots.push(ClosedLot {
                            symbol: front.symbol.clone(),
                            isin: front.isin.clone(),
                            acquired_date: front.acquired_date,
                            sold_date: trade.date,
                            holding_days,
                            term,
                            quantity: matched,
                            cost_basis,
                            proceeds,
                            buy_charges,
                            sell_charges,
                            gain,
                        });

                        remaining_qty -= matched;
                        remaining_proceeds -= proceeds;
                        remaining_sell_charges -= sell_charges;

                        if is_full_lot {
                            queue.pop_front();
                        } else {
                            front.quantity -= matched;
                            front.total_cost -= cost_basis;
                            front.buy_charges -= buy_charges;
                            front.unit_cost = front.total_cost / front.quantity;
                        }
                    }
                }
            }
        }

        // Apply any remaining splits after the last trade up to `cutoff`.
        while let Some(split) = split_iter.next_if(|s| s.ex_date <= cutoff) {
            apply_split(&mut queue, split.ratio, symbol, &mut notes);
        }

        if unmatched_sell > Decimal::ZERO {
            notes.push(format!(
                "{symbol}: {unmatched_sell} sold share(s) had no matching prior buy lot (import earlier history)."
            ));
        }

        open_lots.extend(queue);
    }

    closed_lots.sort_by(|a, b| {
        (a.sold_date, &a.symbol, a.acquired_date).cmp(&(b.sold_date, &b.symbol, b.acquired_date))
    });
    open_lots.sort_by(|a, b| (&a.symbol, a.acquired_date).cmp(&(&b.symbol, b.acquired_date)));

    let fy_summary = summarize_fy(&closed_lots, fy, rules);

    let mut unrealized_lots = Vec::new();
    let mut missing_price_symbols = Vec::new();
    for lot in &open_lots {
        let Some(&market_price) = prices.get(&lot.symbol) else {
            if !missing_price_symbols.contains(&lot.symbol) {
                missing_price_symbols.push(lot.symbol.clone());
            }
            continue;
        };
        let holding_days = (as_of - lot.acquired_date).num_days();
        let term = rules.classify(holding_days);
        let market_value = (lot.quantity * market_price).round_dp(2);
        let unrealized_gain = market_value - lot.total_cost - lot.buy_charges;
        unrealized_lots.push(UnrealizedLot {
            symbol: lot.symbol.clone(),
            isin: lot.isin.clone(),
            acquired_date: lot.acquired_date,
            holding_days,
            term,
            quantity: lot.quantity,
            unit_cost: lot.unit_cost.round_dp(4),
            total_cost: lot.total_cost.round_dp(2),
            buy_charges: lot.buy_charges.round_dp(2),
            market_price,
            market_value,
            unrealized_gain,
        });
    }
    if !missing_price_symbols.is_empty() {
        notes.push(format!(
            "No market price available for: {} (omitted from unrealized candidates).",
            missing_price_symbols.join(", ")
        ));
    }

    let stcl_candidates = build_stcl_candidates(
        &open_lots,
        prices,
        as_of,
        rules,
        fy_summary.net_st,
        fy_summary.net_lt,
        default_broker,
    );

    let ltcg_candidates = build_ltcg_candidates(
        &open_lots,
        prices,
        as_of,
        rules,
        fy_summary.ltcg_headroom,
        default_broker,
    );

    let stcl_total: Decimal = stcl_candidates.iter().map(|c| c.harvestable_loss).sum();
    let alert = fy_close_alert(
        as_of,
        &fy,
        fy_summary.ltcg_headroom,
        stcl_candidates.len(),
        stcl_total,
    );

    TaxReport {
        disclaimer: DISCLAIMER.into(),
        as_of,
        fy: fy_summary,
        rules: rules.clone(),
        closed_lots,
        open_lots,
        unrealized_lots,
        stcl_candidates,
        ltcg_candidates,
        alert,
        notes,
    }
}

fn apply_split(
    queue: &mut VecDeque<OpenLot>,
    ratio: SplitRatio,
    symbol: &str,
    notes: &mut Vec<String>,
) {
    let mut dropped = 0usize;
    queue.retain_mut(|lot| {
        let Some(new_qty) = ratio.qty(lot.quantity) else {
            return true;
        };
        if new_qty <= Decimal::ZERO {
            dropped += 1;
            return false;
        }
        // Preserve acquisition date, exact split precision, and total cost basis.
        lot.quantity = new_qty;
        lot.unit_cost = lot.total_cost / new_qty;
        true
    });
    if dropped > 0 {
        notes.push(format!(
            "{symbol}: {dropped} lot(s) reduced to 0 shares by {ratio} split and removed (check cash-in-lieu)."
        ));
    }
}

fn summarize_fy(closed_lots: &[ClosedLot], fy: FinancialYear, rules: &TaxRules) -> FySummary {
    let mut realized_stcg = Decimal::ZERO;
    let mut realized_stcl = Decimal::ZERO;
    let mut realized_ltcg = Decimal::ZERO;
    let mut realized_ltcl = Decimal::ZERO;

    for lot in closed_lots.iter().filter(|l| fy.contains(l.sold_date)) {
        match (lot.term, lot.gain >= Decimal::ZERO) {
            (TaxTerm::ShortTerm, true) => realized_stcg += lot.gain,
            (TaxTerm::ShortTerm, false) => realized_stcl += lot.gain,
            (TaxTerm::LongTerm, true) => realized_ltcg += lot.gain,
            (TaxTerm::LongTerm, false) => realized_ltcl += lot.gain,
        }
    }

    let net_st = realized_stcg + realized_stcl;
    let net_lt = realized_ltcg + realized_ltcl;
    // Under Indian Income Tax rules, net STCL offsets LTCG before the Sec. 112A exemption.
    // LTCL never offsets STCG.
    let ltcg_after_stcl = if net_st < Decimal::ZERO {
        (net_lt + net_st).max(Decimal::ZERO)
    } else {
        net_lt.max(Decimal::ZERO)
    };
    let ltcg_exemption = rules.ltcg_exemption;
    let ltcg_exemption_used = ltcg_after_stcl.min(ltcg_exemption);
    let ltcg_headroom = (ltcg_exemption - ltcg_exemption_used).max(Decimal::ZERO);
    let taxable_stcg = net_st.max(Decimal::ZERO);
    let taxable_ltcg = (ltcg_after_stcl - ltcg_exemption).max(Decimal::ZERO);
    let estimated_stcg_tax = (taxable_stcg * rules.stcg_rate).round_dp(2);
    let estimated_ltcg_tax = (taxable_ltcg * rules.ltcg_rate).round_dp(2);

    FySummary {
        fy: fy.label(),
        start: fy.start,
        end: fy.end,
        realized_stcg: realized_stcg.round_dp(2),
        realized_stcl: realized_stcl.round_dp(2),
        net_st: net_st.round_dp(2),
        realized_ltcg: realized_ltcg.round_dp(2),
        realized_ltcl: realized_ltcl.round_dp(2),
        net_lt: net_lt.round_dp(2),
        ltcg_exemption: ltcg_exemption.round_dp(2),
        ltcg_exemption_used: ltcg_exemption_used.round_dp(2),
        ltcg_headroom: ltcg_headroom.round_dp(2),
        taxable_stcg: taxable_stcg.round_dp(2),
        taxable_ltcg: taxable_ltcg.round_dp(2),
        estimated_stcg_tax,
        estimated_ltcg_tax,
    }
}

fn fy_tax_saving_for_stcl(
    loss: Decimal,
    net_st: Decimal,
    net_lt: Decimal,
    rules: &TaxRules,
) -> Decimal {
    let current_st_tax = net_st.max(Decimal::ZERO) * rules.stcg_rate;
    let current_lt_after = if net_st < Decimal::ZERO {
        (net_lt + net_st).max(Decimal::ZERO)
    } else {
        net_lt.max(Decimal::ZERO)
    };
    let current_lt_tax =
        (current_lt_after - rules.ltcg_exemption).max(Decimal::ZERO) * rules.ltcg_rate;

    let new_st = net_st - loss;
    let new_st_tax = new_st.max(Decimal::ZERO) * rules.stcg_rate;
    let new_lt_after = if new_st < Decimal::ZERO {
        (net_lt + new_st).max(Decimal::ZERO)
    } else {
        net_lt.max(Decimal::ZERO)
    };
    let new_lt_tax = (new_lt_after - rules.ltcg_exemption).max(Decimal::ZERO) * rules.ltcg_rate;

    ((current_st_tax + current_lt_tax) - (new_st_tax + new_lt_tax))
        .max(Decimal::ZERO)
        .round_dp(2)
}

fn build_stcl_candidates(
    open_lots: &[OpenLot],
    prices: &BTreeMap<String, Decimal>,
    as_of: NaiveDate,
    rules: &TaxRules,
    fy_net_st: Decimal,
    fy_net_lt: Decimal,
    default_broker: Option<PriceList>,
) -> Vec<HarvestCandidate> {
    let mut out = Vec::new();
    for lot in open_lots {
        let Some(&market_price) = prices.get(&lot.symbol) else {
            continue;
        };
        let holding_days = (as_of - lot.acquired_date).num_days();
        if rules.classify(holding_days) != TaxTerm::ShortTerm {
            continue;
        }
        let market_value = (lot.quantity * market_price).round_dp(2);
        let unrealized_gain = market_value - lot.total_cost - lot.buy_charges;
        if unrealized_gain >= Decimal::ZERO {
            continue;
        }
        let harvestable_loss = unrealized_gain.abs();
        let round_trip_charges = estimate_round_trip(
            &lot.symbol,
            lot.quantity,
            market_price,
            lot.broker.or(default_broker),
        );
        out.push(HarvestCandidate {
            symbol: lot.symbol.clone(),
            isin: lot.isin.clone(),
            acquired_date: lot.acquired_date,
            holding_days,
            quantity: lot.quantity,
            unit_cost: lot.unit_cost.round_dp(4),
            market_price,
            harvestable_loss,
            estimated_tax_impact: Decimal::ZERO,
            round_trip_charges,
            net_benefit: Decimal::ZERO,
        });
    }
    out.sort_by(|a, b| {
        b.harvestable_loss
            .cmp(&a.harvestable_loss)
            .then_with(|| a.symbol.cmp(&b.symbol))
            .then_with(|| a.acquired_date.cmp(&b.acquired_date))
    });
    let mut remaining_st = fy_net_st;
    for candidate in &mut out {
        candidate.estimated_tax_impact =
            fy_tax_saving_for_stcl(candidate.harvestable_loss, remaining_st, fy_net_lt, rules);
        remaining_st -= candidate.harvestable_loss;
        candidate.net_benefit =
            (candidate.estimated_tax_impact - candidate.round_trip_charges.total).round_dp(2);
    }
    out
}

fn build_ltcg_candidates(
    open_lots: &[OpenLot],
    prices: &BTreeMap<String, Decimal>,
    as_of: NaiveDate,
    rules: &TaxRules,
    ltcg_headroom: Decimal,
    default_broker: Option<PriceList>,
) -> Vec<LtcgCandidate> {
    if ltcg_headroom <= Decimal::ZERO {
        return Vec::new();
    }
    struct RawLt<'a> {
        lot: &'a OpenLot,
        holding_days: i64,
        market_price: Decimal,
        gain_per_share: Decimal,
        total_gain: Decimal,
    }
    let mut eligible: Vec<RawLt<'_>> = open_lots
        .iter()
        .filter_map(|lot| {
            let &market_price = prices.get(&lot.symbol)?;
            let holding_days = (as_of - lot.acquired_date).num_days();
            if rules.classify(holding_days) != TaxTerm::LongTerm || lot.quantity <= Decimal::ZERO {
                return None;
            }
            let market_value = (lot.quantity * market_price).round_dp(2);
            let total_gain = market_value - lot.total_cost - lot.buy_charges;
            if total_gain <= Decimal::ZERO {
                return None;
            }
            let gain_per_share = total_gain / lot.quantity;
            Some(RawLt {
                lot,
                holding_days,
                market_price,
                gain_per_share,
                total_gain,
            })
        })
        .collect();

    // Rank highest total unrealized gain first, then oldest lot.
    eligible.sort_by(|a, b| {
        b.total_gain
            .cmp(&a.total_gain)
            .then_with(|| a.lot.acquired_date.cmp(&b.lot.acquired_date))
    });

    let mut remaining = ltcg_headroom;
    let mut out = Vec::new();
    for item in eligible {
        if remaining <= Decimal::ZERO {
            break;
        }
        let max_whole = item.lot.quantity.floor();
        if max_whole <= Decimal::ZERO {
            continue;
        }
        let fit_qty = if item.total_gain <= remaining {
            max_whole
        } else {
            (remaining / item.gain_per_share).floor().min(max_whole)
        };
        if fit_qty <= Decimal::ZERO {
            continue;
        }
        let estimated_gain = (item.gain_per_share * fit_qty).round_dp(2);
        let estimated_tax_saved = (estimated_gain * rules.ltcg_rate).round_dp(2);
        let round_trip_charges = estimate_round_trip(
            &item.lot.symbol,
            fit_qty,
            item.market_price,
            item.lot.broker.or(default_broker),
        );
        let net_benefit = (estimated_tax_saved - round_trip_charges.total).round_dp(2);
        remaining -= estimated_gain;
        out.push(LtcgCandidate {
            symbol: item.lot.symbol.clone(),
            isin: item.lot.isin.clone(),
            acquired_date: item.lot.acquired_date,
            holding_days: item.holding_days,
            available_quantity: item.lot.quantity,
            suggested_quantity: fit_qty,
            unit_cost: item.lot.unit_cost.round_dp(4),
            market_price: item.market_price,
            estimated_gain,
            estimated_tax_saved,
            round_trip_charges,
            net_benefit,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("valid test date")
    }

    #[allow(clippy::too_many_arguments)]
    fn trade(
        id: &str,
        date: NaiveDate,
        side: Side,
        symbol: &str,
        qty: Decimal,
        price: Decimal,
        charges: Option<Decimal>,
        broker: Option<PriceList>,
    ) -> TaxTrade {
        TaxTrade {
            id: id.into(),
            date,
            time: None,
            side,
            isin: "INE000A01001".into(),
            symbol: symbol.into(),
            exchange: "NSE".into(),
            quantity: qty,
            price,
            value: qty * price,
            charges,
            broker,
        }
    }

    #[test]
    fn financial_year_parse_and_boundaries() {
        let fy = FinancialYear::parse("2026-27").unwrap();
        assert_eq!(fy.start, d(2026, 4, 1));
        assert_eq!(fy.end, d(2027, 3, 31));
        assert_eq!(fy.label(), "2026-27");
        assert!(!fy.contains(d(2026, 3, 31)));
        assert!(fy.contains(d(2026, 4, 1)));
        assert!(fy.contains(d(2027, 3, 31)));
        assert!(!fy.contains(d(2027, 4, 1)));

        let prev = FinancialYear::containing(d(2026, 3, 31), 4, 1);
        assert_eq!(prev.label(), "2025-26");
        let curr = FinancialYear::containing(d(2026, 4, 1), 4, 1);
        assert_eq!(curr.label(), "2026-27");

        assert!(FinancialYear::parse("2026-28").is_err());
        assert!(FinancialYear::parse("26-27").is_err());
    }

    #[test]
    fn fifo_multi_lot_partial_sell_and_term_boundary() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();

        // Buy 10 @ 100 on 2025-05-01, Buy 10 @ 150 on 2026-01-10
        // Sell 15 @ 200 on 2026-05-02 ->
        //   10 from lot 1: holding 366 days -> LT, gain = 10*(200-100) = 1000
        //    5 from lot 2: holding 112 days -> ST, gain =  5*(200-150) =  250
        let trades = vec![
            trade(
                "1",
                d(2025, 5, 1),
                Side::Buy,
                "INFY.NS",
                dec!(10),
                dec!(100),
                Some(dec!(10)),
                Some(PriceList::Groww),
            ),
            trade(
                "2",
                d(2026, 1, 10),
                Side::Buy,
                "INFY.NS",
                dec!(10),
                dec!(150),
                Some(dec!(20)),
                Some(PriceList::Groww),
            ),
            trade(
                "3",
                d(2026, 5, 2),
                Side::Sell,
                "INFY.NS",
                dec!(15),
                dec!(200),
                Some(dec!(30)),
                Some(PriceList::Groww),
            ),
        ];

        let report = compute_report(
            &trades,
            &BTreeMap::new(),
            &BTreeMap::new(),
            fy,
            d(2026, 12, 1),
            &rules,
            Some(PriceList::Groww),
        );

        assert_eq!(report.closed_lots.len(), 2);
        let first = &report.closed_lots[0];
        assert_eq!(first.term, TaxTerm::LongTerm);
        assert_eq!(first.holding_days, 366);
        assert_eq!(first.quantity, dec!(10));
        assert_eq!(first.cost_basis, dec!(1000));
        assert_eq!(first.proceeds, dec!(2000));
        assert_eq!(first.buy_charges, dec!(10));
        assert_eq!(first.sell_charges, dec!(20));
        assert_eq!(first.gain, dec!(970));

        let second = &report.closed_lots[1];
        assert_eq!(second.term, TaxTerm::ShortTerm);
        assert_eq!(second.holding_days, 112);
        assert_eq!(second.quantity, dec!(5));
        assert_eq!(second.cost_basis, dec!(750));
        assert_eq!(second.proceeds, dec!(1000));
        assert_eq!(second.buy_charges, dec!(10));
        assert_eq!(second.sell_charges, dec!(10));
        assert_eq!(second.gain, dec!(230));

        assert_eq!(report.open_lots.len(), 1);
        assert_eq!(report.open_lots[0].quantity, dec!(5));
        assert_eq!(report.open_lots[0].total_cost, dec!(750));
        assert_eq!(report.open_lots[0].buy_charges, dec!(10));

        assert_eq!(report.fy.realized_ltcg, dec!(970));
        assert_eq!(report.fy.realized_stcg, dec!(230));
        assert_eq!(report.fy.ltcg_exemption_used, dec!(970));
        assert_eq!(report.fy.ltcg_headroom, dec!(124030));
    }

    #[test]
    fn exact_365_days_is_short_term_and_366_is_long_term() {
        let rules = TaxRules::india_listed_equity();
        assert_eq!(rules.classify(365), TaxTerm::ShortTerm);
        assert_eq!(rules.classify(366), TaxTerm::LongTerm);
    }

    #[test]
    fn split_and_bonus_preserve_date_and_cost_basis() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();
        let trades = vec![
            trade(
                "1",
                d(2025, 1, 10),
                Side::Buy,
                "TCS.NS",
                dec!(5),
                dec!(4000),
                Some(dec!(0)),
                Some(PriceList::Zerodha),
            ),
            trade(
                "2",
                d(2026, 6, 15),
                Side::Sell,
                "TCS.NS",
                dec!(4),
                dec!(2500),
                Some(dec!(0)),
                Some(PriceList::Zerodha),
            ),
        ];
        // 2-for-1 split on 2026-01-01 turns 5 @ 4000 into 10 @ 2000 (acquired 2025-01-10)
        let mut splits = BTreeMap::new();
        splits.insert(
            "TCS.NS".into(),
            vec![TaxSplit {
                ex_date: d(2026, 1, 1),
                ratio: SplitRatio::try_new(dec!(2), dec!(1)).expect("valid split ratio"),
            }],
        );
        let report = compute_report(
            &trades,
            &splits,
            &BTreeMap::new(),
            fy,
            d(2026, 12, 1),
            &rules,
            Some(PriceList::Zerodha),
        );

        assert_eq!(report.closed_lots.len(), 1);
        assert_eq!(report.closed_lots[0].acquired_date, d(2025, 1, 10));
        assert_eq!(report.closed_lots[0].term, TaxTerm::LongTerm);
        assert_eq!(report.closed_lots[0].quantity, dec!(4));
        assert_eq!(report.closed_lots[0].cost_basis, dec!(8000));
        assert_eq!(report.closed_lots[0].gain, dec!(2000));

        assert_eq!(report.open_lots.len(), 1);
        assert_eq!(report.open_lots[0].quantity, dec!(6));
        assert_eq!(report.open_lots[0].total_cost, dec!(12000));
        assert_eq!(report.open_lots[0].unit_cost, dec!(2000));
    }

    #[test]
    fn stcl_candidates_and_ltcg_headroom_with_exact_broker_charges() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();
        let as_of = d(2027, 3, 1);

        let trades = vec![
            // Realized STCG in FY: +5000
            trade(
                "r1",
                d(2026, 5, 1),
                Side::Buy,
                "RELIANCE.NS",
                dec!(10),
                dec!(1000),
                Some(dec!(0)),
                Some(PriceList::Groww),
            ),
            trade(
                "r2",
                d(2026, 8, 1),
                Side::Sell,
                "RELIANCE.NS",
                dec!(10),
                dec!(1500),
                Some(dec!(0)),
                Some(PriceList::Groww),
            ),
            // Unrealized STCL lot: 10 @ 2000, now 1600 -> -4000 loss
            trade(
                "s1",
                d(2026, 11, 1),
                Side::Buy,
                "HDFCBANK.NS",
                dec!(10),
                dec!(2000),
                Some(dec!(0)),
                Some(PriceList::Zerodha),
            ),
            // Unrealized LTCG lot: 200 @ 1000, now 2000 -> +200,000 gain (exceeds 125,000 headroom)
            trade(
                "l1",
                d(2024, 6, 1),
                Side::Buy,
                "ITC.NS",
                dec!(200),
                dec!(1000),
                Some(dec!(0)),
                Some(PriceList::Groww),
            ),
        ];

        let mut prices = BTreeMap::new();
        prices.insert("HDFCBANK.NS".into(), dec!(1600));
        prices.insert("ITC.NS".into(), dec!(2000));

        let report = compute_report(
            &trades,
            &BTreeMap::new(),
            &prices,
            fy,
            as_of,
            &rules,
            Some(PriceList::Groww),
        );

        assert_eq!(report.fy.realized_stcg, dec!(5000));
        assert_eq!(report.fy.ltcg_headroom, dec!(125000));
        assert_eq!(report.fy.estimated_stcg_tax, dec!(1000));

        assert_eq!(report.stcl_candidates.len(), 1);
        let stcl = &report.stcl_candidates[0];
        assert_eq!(stcl.symbol, "HDFCBANK.NS");
        assert_eq!(stcl.harvestable_loss, dec!(4000));
        assert_eq!(stcl.estimated_tax_impact, dec!(800));
        assert_eq!(stcl.round_trip_charges.broker, "zerodha");
        // Zerodha delivery, 10 @ 1600 (turnover 16000): buy 19.00, sell 31.94.
        assert_eq!(stcl.round_trip_charges.buy_fees, dec!(19.00));
        assert_eq!(stcl.round_trip_charges.sell_fees, dec!(31.94));
        assert_eq!(stcl.round_trip_charges.total, dec!(50.94));
        assert_eq!(
            stcl.net_benefit,
            (stcl.estimated_tax_impact - stcl.round_trip_charges.total).round_dp(2)
        );

        assert_eq!(report.ltcg_candidates.len(), 1);
        let lt = &report.ltcg_candidates[0];
        assert_eq!(lt.symbol, "ITC.NS");
        assert_eq!(lt.suggested_quantity, dec!(125));
        assert_eq!(lt.estimated_gain, dec!(125000));
        assert_eq!(lt.round_trip_charges.broker, "groww");
        // Groww delivery, 125 @ 2000 (turnover 250000): buy 320.45, sell 306.55.
        assert_eq!(lt.round_trip_charges.buy_fees, dec!(320.45));
        assert_eq!(lt.round_trip_charges.sell_fees, dec!(306.55));
        assert_eq!(lt.round_trip_charges.total, dec!(627.00));

        // Pre-March 31 alert active on 2027-03-01 (30 days left)
        let alert = report.alert.expect("alert should fire in March");
        assert_eq!(alert.days_left, 30);
        assert!(alert.message.contains("not tax advice"));
    }

    #[test]
    fn unmatched_sell_records_note_without_panicking() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();
        let trades = vec![trade(
            "1",
            d(2026, 6, 1),
            Side::Sell,
            "SBIN.NS",
            dec!(10),
            dec!(800),
            Some(dec!(0)),
            None,
        )];
        let report = compute_report(
            &trades,
            &BTreeMap::new(),
            &BTreeMap::new(),
            fy,
            d(2026, 7, 1),
            &rules,
            None,
        );
        assert!(report.closed_lots.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("SBIN.NS")));
    }

    #[test]
    fn alert_suppressed_outside_45_day_window() {
        let fy = FinancialYear::parse("2026-27").unwrap();
        assert!(fy_close_alert(d(2027, 1, 15), &fy, dec!(125000), 1, dec!(5000)).is_none());
        assert!(fy_close_alert(d(2027, 2, 14), &fy, dec!(125000), 0, Decimal::ZERO).is_some());
        assert!(fy_close_alert(d(2027, 4, 1), &fy, dec!(125000), 1, dec!(5000)).is_none());
    }

    #[test]
    fn stcl_offsets_stcg_then_ltcg_before_exemption() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();
        let as_of = d(2027, 3, 1);

        // Realized:
        //   STCG +10,000, STCL -30,000 -> net ST = -20,000
        //   LTCG +155,000 -> offset by remaining STCL -20,000 -> 135,000
        //   After Sec. 112A exemption (125,000) -> taxable LTCG = 10,000 (tax 1,250)
        // Unrealized STCL lot: 10 @ 2,000 -> 500 (-15,000 loss)
        //   First 10,000 eliminates taxable LTCG @ 12.5% = 1,250; remaining 5,000 absorbed by exemption.
        let trades = vec![
            trade(
                "st1_b",
                d(2026, 4, 10),
                Side::Buy,
                "A.NS",
                dec!(10),
                dec!(1000),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "st1_s",
                d(2026, 6, 10),
                Side::Sell,
                "A.NS",
                dec!(10),
                dec!(2000),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "st2_b",
                d(2026, 4, 10),
                Side::Buy,
                "B.NS",
                dec!(10),
                dec!(5000),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "st2_s",
                d(2026, 6, 10),
                Side::Sell,
                "B.NS",
                dec!(10),
                dec!(2000),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "lt_b",
                d(2024, 1, 10),
                Side::Buy,
                "C.NS",
                dec!(100),
                dec!(1000),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "lt_s",
                d(2026, 6, 10),
                Side::Sell,
                "C.NS",
                dec!(100),
                dec!(2550),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "u_b",
                d(2026, 11, 1),
                Side::Buy,
                "D.NS",
                dec!(10),
                dec!(2000),
                Some(Decimal::ZERO),
                Some(PriceList::Zerodha),
            ),
        ];
        let mut prices = BTreeMap::new();
        prices.insert("D.NS".into(), dec!(500));

        let report = compute_report(
            &trades,
            &BTreeMap::new(),
            &prices,
            fy,
            as_of,
            &rules,
            Some(PriceList::Zerodha),
        );

        assert_eq!(report.fy.net_st, dec!(-20000));
        assert_eq!(report.fy.net_lt, dec!(155000));
        assert_eq!(report.fy.taxable_stcg, Decimal::ZERO);
        assert_eq!(report.fy.ltcg_exemption_used, dec!(125000));
        assert_eq!(report.fy.ltcg_headroom, Decimal::ZERO);
        assert_eq!(report.fy.taxable_ltcg, dec!(10000));
        assert_eq!(report.fy.estimated_stcg_tax, Decimal::ZERO);
        assert_eq!(report.fy.estimated_ltcg_tax, dec!(1250));

        assert_eq!(report.stcl_candidates.len(), 1);
        assert_eq!(report.stcl_candidates[0].harvestable_loss, dec!(15000));
        assert_eq!(report.stcl_candidates[0].estimated_tax_impact, dec!(1250));

        // When STCL leaves LTCG strictly below exemption, additional STCL has zero tax impact.
        assert_eq!(
            fy_tax_saving_for_stcl(dec!(50000), Decimal::ZERO, dec!(100000), &rules),
            Decimal::ZERO
        );
        // STCL offsets STCG (20%) first, then LTCG (12.5%).
        assert_eq!(
            fy_tax_saving_for_stcl(dec!(15000), dec!(10000), dec!(200000), &rules),
            dec!(2625)
        );
    }

    #[test]
    fn historical_cutoff_excludes_post_as_of_and_post_fy_trades() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2025-26").unwrap();
        let trades = vec![
            trade(
                "1",
                d(2025, 5, 1),
                Side::Buy,
                "TCS.NS",
                dec!(10),
                dec!(3000),
                Some(Decimal::ZERO),
                None,
            ),
            // After FY 2025-26 end (2026-03-31): must be excluded even if as_of is later.
            trade(
                "2",
                d(2026, 4, 15),
                Side::Sell,
                "TCS.NS",
                dec!(10),
                dec!(3500),
                Some(Decimal::ZERO),
                None,
            ),
            // Also after as_of 2025-06-30.
            trade(
                "3",
                d(2025, 9, 1),
                Side::Buy,
                "INFY.NS",
                dec!(5),
                dec!(1500),
                None,
                None,
            ),
        ];

        let mut splits = BTreeMap::new();
        splits.insert(
            "TCS.NS".into(),
            vec![TaxSplit {
                ex_date: d(2026, 5, 1),
                ratio: SplitRatio::try_new(dec!(2), dec!(1)).unwrap(),
            }],
        );

        let full_fy = compute_report(
            &trades,
            &splits,
            &BTreeMap::new(),
            fy,
            d(2027, 1, 2),
            &rules,
            None,
        );
        assert!(full_fy.closed_lots.is_empty());
        assert_eq!(full_fy.open_lots.len(), 2);
        let tcs = full_fy
            .open_lots
            .iter()
            .find(|l| l.symbol == "TCS.NS")
            .unwrap();
        assert_eq!(tcs.quantity, dec!(10));

        let mid_fy = compute_report(
            &trades,
            &splits,
            &BTreeMap::new(),
            fy,
            d(2025, 6, 30),
            &rules,
            None,
        );
        assert_eq!(mid_fy.open_lots.len(), 1);
        assert_eq!(mid_fy.open_lots[0].symbol, "TCS.NS");
        assert!(
            !mid_fy.notes.iter().any(|n| n.contains("broker charges")),
            "post-cutoff trade with missing charges must not affect notes: {:?}",
            mid_fy.notes
        );
    }

    #[test]
    fn reverse_split_preserves_fractional_qty_and_handles_zero_qty() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();
        let trades = vec![trade(
            "1",
            d(2025, 1, 10),
            Side::Buy,
            "REV.NS",
            dec!(5),
            dec!(1000),
            Some(Decimal::ZERO),
            None,
        )];
        let mut splits = BTreeMap::new();
        splits.insert(
            "REV.NS".into(),
            vec![TaxSplit {
                ex_date: d(2026, 1, 1),
                ratio: SplitRatio::try_new(dec!(1), dec!(2)).unwrap(),
            }],
        );
        let report = compute_report(
            &trades,
            &splits,
            &BTreeMap::new(),
            fy,
            d(2026, 6, 1),
            &rules,
            None,
        );
        assert_eq!(report.open_lots.len(), 1);
        assert_eq!(report.open_lots[0].quantity, dec!(2.5));
        assert_eq!(report.open_lots[0].total_cost, dec!(5000));
        assert_eq!(report.open_lots[0].unit_cost, dec!(2000));

        // Direct check: a lot reduced to 0 at 8-decimal precision is removed with a note.
        let mut queue = VecDeque::from([OpenLot {
            symbol: "TINY.NS".into(),
            isin: "INE000A01001".into(),
            acquired_date: d(2025, 1, 1),
            quantity: dec!(0.00000001),
            unit_cost: dec!(1000),
            total_cost: dec!(0.00001),
            buy_charges: Decimal::ZERO,
            broker: None,
        }]);
        let mut notes = Vec::new();
        apply_split(
            &mut queue,
            SplitRatio::try_new(dec!(1), dec!(10)).unwrap(),
            "TINY.NS",
            &mut notes,
        );
        assert!(queue.is_empty());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("TINY.NS"));
    }

    #[test]
    fn same_day_untimed_trades_match_buys_before_sells() {
        let rules = TaxRules::india_listed_equity();
        let fy = FinancialYear::parse("2026-27").unwrap();
        // Deliberately give the sell a lexicographically smaller id than the buy.
        let trades = vec![
            trade(
                "a-sell",
                d(2026, 6, 1),
                Side::Sell,
                "RELIANCE.NS",
                dec!(5),
                dec!(1100),
                Some(Decimal::ZERO),
                None,
            ),
            trade(
                "z-buy",
                d(2026, 6, 1),
                Side::Buy,
                "RELIANCE.NS",
                dec!(5),
                dec!(1000),
                Some(Decimal::ZERO),
                None,
            ),
        ];
        let report = compute_report(
            &trades,
            &BTreeMap::new(),
            &BTreeMap::new(),
            fy,
            d(2026, 7, 1),
            &rules,
            None,
        );
        assert_eq!(report.closed_lots.len(), 1);
        assert_eq!(report.closed_lots[0].gain, dec!(500));
        assert!(report.open_lots.is_empty());
        assert!(report.notes.is_empty());
    }

    #[test]
    fn estimate_round_trip_uses_instrument_currency() {
        // US equity uses us-zero (USD) rather than hardcoding INR.
        let rt = estimate_round_trip("AAPL", dec!(10), dec!(200), None);
        assert_eq!(rt.broker, "in-delivery");
        assert_eq!(rt.total, Decimal::ZERO);
        // Indian equity with Groww uses exact INR delivery charges.
        let in_rt = estimate_round_trip("ITC.NS", dec!(125), dec!(2000), Some(PriceList::Groww));
        assert_eq!(in_rt.broker, "groww");
        assert_eq!(in_rt.buy_fees, dec!(320.45));
        assert_eq!(in_rt.sell_fees, dec!(306.55));
        assert_eq!(in_rt.total, dec!(627.00));
    }
}
