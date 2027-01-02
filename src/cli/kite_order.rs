//! `order check`: what an order previewed by Zerodha's Kite CLI would cost, and whether it keeps
//! to the `[risk]` limits.
//!
//! It reads the preview and nothing else: no login, no Kite file, no order. It reports sums and
//! the user's own limits, never an opinion on the trade.

use super::config::WorkspaceConfig;
use super::error::{bail_invalid, bail_rejected};
use super::{OutputFormat, csv_escape};
use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Serialize;
use serde_json::Value;
use std::io::{IsTerminal, Read};
use stockwise_engine::benchmark::group_thousands;
use stockwise_engine::{Charges, CostModel};
use stockwise_types::{Currency, InstrumentId, Price, Qty, RiskLimits, Side, Tick};
use stockwise_venues::{
    KeylessRouter, MarketFeed, OrderChargeBreakdown, OrderChargeRequest, OsKeyring,
    ZerodhaCredentials, ZerodhaVenue, load_credentials,
};

/// A preview is well under 1 KiB.
const MAX_INPUT_BYTES: u64 = 64 * 1024;
/// A limit this far on the costly side of the last price looks like a typing slip.
const LIMIT_WARNING_PCT: Decimal = dec!(5);
const NS_PER_DAY: i64 = 86_400 * 1_000_000_000;
const IST_OFFSET_SECS: i32 = 5 * 3600 + 30 * 60;

/// Older than any run of exchange holidays, so the share is halted or hardly trades.
const MAX_PRICE_AGE_DAYS: i64 = 5;
/// Far above any share price, and low enough that no sum below can overflow.
const MAX_LIMIT_PRICE: Decimal = dec!(10_000_000);

const EXAMPLE: &str = "Example: kite --json orders place --exchange NSE --tradingsymbol INFY \
--transaction-type BUY --order-type LIMIT --quantity 10 --product CNC --price 1106 | stockwise order check";

struct KiteOrder {
    side: Side,
    instrument: InstrumentId,
    qty: Decimal,
    limit: Option<Price>,
    intraday: bool,
}

/// What `order check` found, as printed by `--json`.
#[derive(Debug, Serialize)]
pub(super) struct Report {
    /// `buy` or `sell`.
    side: &'static str,
    symbol: String,
    qty: Decimal,
    /// `delivery` or `intraday`.
    product: &'static str,
    /// `None` for a market order.
    limit_price: Option<Decimal>,
    last_price: Option<Decimal>,
    /// Time of `last_price`.
    last_price_at: Option<DateTime<FixedOffset>>,
    currency: Currency,
    order_value: Decimal,
    cost_model: String,
    fill_price: Decimal,
    slippage: Decimal,
    charges: Charges,
    fees: Decimal,
    /// Charges to sell again at `fill_price`; only for a buy.
    cost_to_sell: Option<Decimal>,
    /// Only for a buy: what a sold share cost is not known here.
    breakeven_price: Option<Decimal>,
    warnings: Vec<String>,
    /// Whether the order size and the kill switch are within `[risk]`.
    limits_kept: bool,
    /// Limits in `[risk]` that fail this order. Empty for a delivery sell.
    broken_limits: Vec<String>,
    notes: Vec<String>,
}

fn read_input(source: impl Read) -> Result<String> {
    let mut input = String::new();
    source
        .take(MAX_INPUT_BYTES + 1)
        .read_to_string(&mut input)
        .context("cannot read the order from standard input")?;
    if input.len() as u64 > MAX_INPUT_BYTES {
        bail_invalid!("the input is too large to be one order preview");
    }
    Ok(input)
}

/// A form value; Kite CLI prints them as strings.
fn field(form: &Value, name: &str) -> String {
    match &form[name] {
        Value::String(text) => text.trim().to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse(input: &str) -> Result<KiteOrder> {
    if input.trim().is_empty() {
        bail_invalid!(
            "nothing on standard input. If `kite` printed an error, fix that first. {EXAMPLE}"
        );
    }
    let mut values = serde_json::Deserializer::from_str(input).into_iter::<Value>();
    let Some(Ok(preview)) = values.next() else {
        bail_invalid!("this is not JSON. Add `--json` after `kite`. {EXAMPLE}");
    };
    if values.next().is_some() {
        bail_invalid!("`order check` reads one order at a time");
    }

    if !preview["order_id"].is_null() {
        bail_rejected!(
            "this order was ALREADY SENT to Zerodha as {}. Look at it with `kite orders list`. \
             To check an order first, leave out `--confirm`",
            field(&preview, "order_id")
        );
    }
    if !preview["error"].is_null() {
        bail_invalid!("kite reported: {}", field(&preview["error"], "message"));
    }
    if preview["dry_run"] != Value::Bool(true) {
        bail_invalid!("this is not an order preview from `kite --json orders place`. {EXAMPLE}");
    }
    if preview["method"] != "POST" || preview["path"] != "/orders/regular" {
        bail_invalid!("`order check` reads only a new regular order, not a change or another kind");
    }

    let form = &preview["body"]["form"];
    let exchange = field(form, "exchange");
    if !matches!(exchange.as_str(), "NSE" | "BSE") {
        bail_invalid!("`order check` covers shares on NSE and BSE, not `{exchange}`");
    }
    let intraday = match field(form, "product").as_str() {
        "CNC" => false,
        "MIS" => true,
        other => bail_invalid!(
            "`order check` covers delivery (CNC) and intraday (MIS) orders, not `{other}`"
        ),
    };
    let side = match field(form, "transaction_type").as_str() {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        other => bail_invalid!("the side must be BUY or SELL, not `{other}`"),
    };
    if field(form, "autoslice") == "true" {
        bail_invalid!("`order check` cannot cost an order that Kite splits up (autoslice)");
    }
    let symbol = field(form, "tradingsymbol");
    if symbol.is_empty() {
        bail_invalid!("the order has no tradingsymbol");
    }
    let instrument: InstrumentId = format!("{exchange}:{symbol}")
        .parse()
        .with_context(|| format!("invalid tradingsymbol `{symbol}`"))?;
    let raw_qty = field(form, "quantity");
    let qty = match raw_qty.parse::<u64>() {
        Ok(qty) if qty > 0 => Decimal::from(qty),
        _ => bail_invalid!("the quantity must be a whole number above zero, not `{raw_qty}`"),
    };
    let limit = match field(form, "order_type").as_str() {
        "MARKET" => None,
        "LIMIT" => {
            let raw = field(form, "price");
            let price = raw
                .parse::<Decimal>()
                .ok()
                .filter(|p| p.normalize().scale() <= 2 && *p <= MAX_LIMIT_PRICE)
                .and_then(|p| Price::try_new(p).ok());
            if price.is_none() {
                bail_invalid!(
                    "the limit price must be above zero, with at most two decimals, not `{raw}`"
                );
            }
            price
        }
        other => bail_invalid!("`order check` covers MARKET and LIMIT orders, not `{other}`"),
    };
    Ok(KiteOrder {
        side,
        instrument,
        qty,
        limit,
        intraday,
    })
}

/// The last price, or why there is none to trust.
async fn last_tick(feed: &dyn MarketFeed, id: &InstrumentId, now: i64) -> Result<Tick, String> {
    let tick = feed.fetch_quote(id).await.map_err(|e| e.to_string())?;
    let days = now.saturating_sub(tick.ts_ns) / NS_PER_DAY;
    if days > MAX_PRICE_AGE_DAYS {
        return Err(format!("the last trade was {days} days ago"));
    }
    Ok(tick)
}

pub(super) async fn check(
    limits: &RiskLimits,
    input: &str,
    feed: &dyn MarketFeed,
    now_ns: i64,
) -> Result<Report> {
    let order = parse(input)?;
    limits.validate().context("risk configuration is invalid")?;
    let Some(model) = CostModel::zerodha(&order.instrument, order.intraday) else {
        bail_invalid!("no Zerodha charges for {}", order.instrument);
    };
    let model = model.at(now_ns);

    let (tick, no_price) = match last_tick(feed, &order.instrument, now_ns).await {
        Ok(tick) => (Some(tick), None),
        Err(why) => (None, Some(why)),
    };
    let Some(price) = order.limit.or(tick.as_ref().map(|t| t.last)) else {
        bail_rejected!(
            "no price for {}, so this market order's size could not be checked ({})",
            order.instrument,
            no_price.unwrap_or_default()
        );
    };
    let is_market = order.limit.is_none();
    let costs = model.estimate_order(
        order.side,
        price,
        Qty::new(order.qty),
        Currency::INR,
        is_market,
    );
    // A market buy costs more than the last price, so the limit is held to the dearer of the two.
    let value = costs
        .as_ref()
        .and_then(|c| c.fill_price.max(price.as_decimal()).checked_mul(order.qty));
    let (Some(costs), Some(order_value)) = (costs, value) else {
        bail_invalid!("cannot work out the cost of this order: the quantity is out of range");
    };

    let mut warnings = Vec::new();
    if let (Some(limit), Some(tick)) = (order.limit, &tick) {
        let gap = pct_above(limit.as_decimal(), tick.last.as_decimal());
        let costly = match order.side {
            Side::Buy => gap,
            Side::Sell => -gap,
        };
        if costly > LIMIT_WARNING_PCT {
            warnings.push(format!(
                "the limit is {}, a possible typing slip",
                gap_text(gap)
            ));
        }
    }

    let mut broken = Vec::new();
    if limits.kill_switch_armed {
        broken.push("the kill switch is on".to_string());
    }
    if order_value > limits.max_order_notional {
        broken.push(format!(
            "the order value {} is above max_order_notional {}",
            money(order_value),
            money(limits.max_order_notional)
        ));
    }
    let mut notes = Vec::new();
    if let Some(why) = no_price {
        notes.push(format!(
            "no last price, so the limit was not compared ({why})"
        ));
    }
    if order.side == Side::Sell && order.intraday {
        notes.push("an intraday sell can open a short, so your limits count".to_string());
    } else if order.side == Side::Sell && !broken.is_empty() {
        notes.push(format!(
            "{}; that does not fail a delivery sell, which is taken as an exit",
            broken.join("; ")
        ));
    }
    let exit = order.side == Side::Sell && !order.intraday;
    let limits_kept = broken.is_empty();
    if exit {
        broken.clear();
    }
    if order.instrument.venue() == "BSE" {
        notes.push(format!(
            "BSE charges 0.1% or 1% in some share groups (X, XT, Z, ZP, SS, ST); this uses {}%",
            model.exchange_pct
        ));
    }

    let buying = order.side == Side::Buy;
    let ist = FixedOffset::east_opt(IST_OFFSET_SECS).expect("a valid offset");
    Ok(Report {
        side: if buying { "buy" } else { "sell" },
        symbol: order.instrument.to_string(),
        qty: order.qty,
        product: if order.intraday {
            "intraday"
        } else {
            "delivery"
        },
        limit_price: order.limit.map(|p| p.as_decimal()),
        last_price: tick.as_ref().map(|t| t.last.as_decimal()),
        last_price_at: tick
            .as_ref()
            .map(|t| DateTime::from_timestamp_nanos(t.ts_ns).with_timezone(&ist)),
        currency: costs.currency,
        order_value,
        cost_model: costs.model,
        fill_price: costs.fill_price,
        slippage: costs.slippage,
        charges: costs.charges,
        fees: costs.fees,
        cost_to_sell: buying.then_some(costs.exit_fees),
        breakeven_price: costs.breakeven_price.filter(|_| buying),
        warnings,
        limits_kept,
        broken_limits: broken,
        notes,
    })
}

fn pct_above(price: Decimal, base: Decimal) -> Decimal {
    (price - base) / base * Decimal::ONE_HUNDRED
}

fn gap_text(gap: Decimal) -> String {
    let size = round(gap.abs());
    match gap {
        _ if size.is_zero() => "same as the last price".into(),
        g if g > Decimal::ZERO => format!("{size}% above the last price"),
        _ => format!("{size}% below the last price"),
    }
}

fn round(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

fn money(value: Decimal) -> String {
    group_thousands(&format!("{:.2}", round(value)))
}

fn human(r: &Report) -> String {
    let price = r
        .limit_price
        .map_or_else(|| "at market".into(), |p| format!("limit {}", money(p)));
    let mut out = format!(
        "{} {} {}, {price}, {}  (nothing was sent)",
        r.side.to_uppercase(),
        group_thousands(&r.qty.to_string()),
        r.symbol,
        r.product
    );
    let mut line = |label: &str, text: String| out += &format!("\n  {label:<14} {text}");

    line("Order value", format!("{} INR", money(r.order_value)));
    if r.limit_price.is_none() {
        line(
            "Expected fill",
            format!("{} with assumed slippage", money(r.fill_price)),
        );
    }
    let c = &r.charges;
    let items: Vec<String> = [
        ("brokerage", c.brokerage),
        ("STT", c.stt),
        ("stamp duty", c.stamp),
        ("exchange", c.exchange),
        ("depository", c.dp),
        ("GST and SEBI", c.gst + c.sebi),
    ]
    .iter()
    .filter(|(_, amount)| !amount.is_zero())
    .map(|(name, amount)| format!("{name} {}", money(*amount)))
    .collect();
    line(
        "Charges",
        format!("{}  Zerodha: {}", money(r.fees), items.join(", ")),
    );
    if let Some(cost) = r.cost_to_sell {
        line("Cost to sell", money(cost));
    }
    if let Some(breakeven) = r.breakeven_price {
        let rise = round(pct_above(breakeven, r.fill_price));
        line(
            "Breakeven",
            format!("{}, a rise of {rise}%", money(breakeven)),
        );
    }
    if let (Some(last), Some(at)) = (r.last_price, r.last_price_at) {
        let at = at.format("%d %b %Y %H:%M");
        line(
            "Last price",
            format!("{} (free feed, {at} IST)", money(last)),
        );
    }
    if let (Some(limit), Some(last)) = (r.limit_price, r.last_price) {
        line("Limit price", gap_text(pct_above(limit, last)));
    }
    for warning in &r.warnings {
        line("WARNING", warning.clone());
    }
    if r.limits_kept {
        line("Your limits", "order size and kill switch: OK".into());
    }
    for broken in &r.broken_limits {
        line("OVER LIMIT", broken.clone());
    }
    for note in &r.notes {
        line("Note", note.clone());
    }
    line(
        "Not checked",
        "your funds, your holdings, today's loss".into(),
    );
    line(
        "",
        "Charged as a share; funds (ETFs) and bonds can be taxed differently".into(),
    );
    out
}

fn csv(r: &Report) -> String {
    let text = |v: Option<Decimal>| v.map_or_else(String::new, |v| v.to_string());
    let cells = [
        ("side", r.side.to_string()),
        ("symbol", r.symbol.clone()),
        ("qty", r.qty.to_string()),
        ("product", r.product.to_string()),
        ("limit_price", text(r.limit_price)),
        ("last_price", text(r.last_price)),
        (
            "last_price_at",
            r.last_price_at
                .map_or_else(String::new, |at| at.to_rfc3339()),
        ),
        ("currency", r.currency.code().to_string()),
        ("order_value", r.order_value.to_string()),
        ("fill_price", r.fill_price.to_string()),
        ("fees", r.fees.to_string()),
        ("cost_to_sell", text(r.cost_to_sell)),
        ("breakeven_price", text(r.breakeven_price)),
        ("warnings", r.warnings.join("; ")),
        ("limits_kept", r.limits_kept.to_string()),
        ("broken_limits", r.broken_limits.join("; ")),
        ("notes", r.notes.join("; ")),
    ];
    let row = |pick: fn(&(&str, String)) -> String| {
        cells
            .iter()
            .map(|cell| csv_escape(&pick(cell)))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!("{}\n{}", row(|c| c.0.to_string()), row(|c| c.1.clone()))
}

/// The exit code: an error when a limit is broken.
fn verdict(report: &Report) -> Result<()> {
    if !report.broken_limits.is_empty() {
        bail_rejected!(
            "this order breaks your limits: {}. Kite does not know about them",
            report.broken_limits.join("; ")
        );
    }
    Ok(())
}

/// Exact `Decimal` comparison between StockWise's modeled charges and Zerodha `POST /charges/orders`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ChargeDrift {
    pub brokerage_diff: Decimal,
    pub stt_diff: Decimal,
    pub exchange_diff: Decimal,
    pub sebi_diff: Decimal,
    pub gst_diff: Decimal,
    pub stamp_diff: Decimal,
    pub total_diff: Decimal,
}

impl ChargeDrift {
    #[must_use]
    pub(super) fn max_abs(&self) -> Decimal {
        [
            self.brokerage_diff,
            self.stt_diff,
            self.exchange_diff,
            self.sebi_diff,
            self.gst_diff,
            self.stamp_diff,
            self.total_diff,
        ]
        .into_iter()
        .map(|d| d.abs())
        .max()
        .unwrap_or(Decimal::ZERO)
    }
}

/// Compare StockWise's modeled [`Charges`] against a parsed Zerodha [`OrderChargeBreakdown`]
/// (`kite - expected`).
#[must_use]
pub(super) fn compare_kite_charges(expected: &Charges, kite: &OrderChargeBreakdown) -> ChargeDrift {
    let expected_total = expected.total();
    ChargeDrift {
        brokerage_diff: kite.brokerage - expected.brokerage,
        stt_diff: kite.transaction_tax - expected.stt,
        exchange_diff: kite.exchange_turnover_charge - expected.exchange,
        sebi_diff: kite.sebi_turnover_charge - expected.sebi,
        gst_diff: kite.gst.total - expected.gst,
        stamp_diff: kite.stamp_duty - expected.stamp,
        total_diff: kite.total - expected_total,
    }
}

/// Execute `stockwise order check`.
pub(super) async fn run(
    cfg: &WorkspaceConfig,
    verify_kite: bool,
    format: OutputFormat,
) -> Result<()> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        bail_invalid!("`order check` reads an order preview from Kite CLI. {EXAMPLE}");
    }
    let input = read_input(stdin.lock())?;
    let feed = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    let now_ns = chrono::Utc::now()
        .timestamp_nanos_opt()
        .context("the clock is out of range")?;
    let mut report = check(&cfg.risk, &input, &feed, now_ns).await?;
    if verify_kite {
        let creds: ZerodhaCredentials = load_credentials("zerodha", &OsKeyring)
            .context("`--verify-kite` requires a saved Zerodha login in OS keyring")?;
        let venue = ZerodhaVenue::new(creds)?;
        let (exchange, tradingsymbol) = report
            .symbol
            .split_once(':')
            .unwrap_or(("NSE", report.symbol.as_str()));
        let req = OrderChargeRequest {
            order_id: "check-1".to_string(),
            exchange: exchange.to_string(),
            tradingsymbol: tradingsymbol.to_string(),
            transaction_type: report.side.to_ascii_uppercase(),
            variety: "regular".to_string(),
            product: if report.product == "intraday" {
                "MIS".to_string()
            } else {
                "CNC".to_string()
            },
            order_type: if report.limit_price.is_some() {
                "LIMIT".to_string()
            } else {
                "MARKET".to_string()
            },
            quantity: report.qty,
            average_price: report.fill_price,
        };
        match venue.order_charges(&[req]).await {
            Ok(rows) => {
                if let Some(kite) = rows.first() {
                    let drift = compare_kite_charges(&report.charges, kite);
                    report.notes.push(format!(
                        "Kite charges check: kite total {} vs modeled {} (diff {}, max component diff {})",
                        money(kite.total),
                        money(report.charges.total()),
                        signed_dec(drift.total_diff),
                        drift.max_abs().round_dp(4),
                    ));
                }
            }
            Err(e) => report
                .notes
                .push(format!("Kite charges check unavailable: {e}")),
        }
    }
    match format {
        OutputFormat::Human => println!("{}", human(&report)),
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Csv => println!("{}", csv(&report)),
    }
    verdict(&report)
}

fn signed_dec(v: Decimal) -> String {
    let r = round(v);
    if r > Decimal::ZERO {
        format!("+{r}")
    } else {
        r.to_string()
    }
}

#[cfg(test)]
#[path = "kite_order_tests.rs"]
mod tests;

#[cfg(test)]
mod charge_drift_tests {
    use super::*;
    use stockwise_engine::PriceList;
    use stockwise_venues::brokers::zerodha::parse_order_charges_response;

    #[test]
    fn zerodha_price_list_matches_kite_charges_including_bse_2027() {
        // NSE delivery buy: ₹10,000 turnover
        let infy: InstrumentId = "NSE:INFY".parse().unwrap();
        let nse_model = PriceList::Zerodha.for_instrument(&infy);
        let nse_expected = nse_model.charges(Side::Buy, dec!(10_000));
        let nse_kite_json = r#"{
            "status": "success",
            "data": [{
                "charges": {
                    "transaction_tax": 10.00,
                    "transaction_tax_type": "stt",
                    "exchange_turnover_charge": 0.307,
                    "sebi_turnover_charge": 0.01,
                    "brokerage": 0,
                    "stamp_duty": 1.50,
                    "gst": { "igst": 0.05706, "cgst": 0, "sgst": 0, "total": 0.05706 },
                    "total": 11.87406
                }
            }]
        }"#;
        let nse_kite = parse_order_charges_response(nse_kite_json).unwrap();
        let nse_drift = compare_kite_charges(&nse_expected, &nse_kite[0]);
        assert_eq!(nse_drift.max_abs(), Decimal::ZERO, "{nse_drift:?}");

        // BSE delivery buy on/after 1 Jan 2027 (BSE_2027: 0.003% instead of 0.00375%)
        let bse_id: InstrumentId = "BSE:RELIANCE".parse().unwrap();
        let jan_2027_ns = 1_798_741_800_i64 * 1_000_000_000;
        let bse_before = PriceList::Zerodha
            .for_instrument(&bse_id)
            .at(jan_2027_ns - 1);
        let bse_after = PriceList::Zerodha.for_instrument(&bse_id).at(jan_2027_ns);
        assert_eq!(bse_before.exchange_pct, dec!(0.00375));
        assert_eq!(bse_after.exchange_pct, dec!(0.003));

        let bse_expected = bse_after.charges(Side::Buy, dec!(10_000));
        let bse_kite_json = r#"{
            "status": "success",
            "data": [{
                "charges": {
                    "transaction_tax": 10.00,
                    "transaction_tax_type": "stt",
                    "exchange_turnover_charge": 0.30,
                    "sebi_turnover_charge": 0.01,
                    "brokerage": 0,
                    "stamp_duty": 1.50,
                    "gst": { "igst": 0.0558, "cgst": 0, "sgst": 0, "total": 0.0558 },
                    "total": 11.8658
                }
            }]
        }"#;
        let bse_kite = parse_order_charges_response(bse_kite_json).unwrap();
        let bse_drift = compare_kite_charges(&bse_expected, &bse_kite[0]);
        assert_eq!(bse_drift.max_abs(), Decimal::ZERO, "{bse_drift:?}");
    }
}
