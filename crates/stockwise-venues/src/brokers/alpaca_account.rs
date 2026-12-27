//! What the risk limits need to know about an Alpaca practice account before an order: cash,
//! holdings with their prices, open orders and today's result. Whatever is missing, unclear or may be
//! cut off is an error, because an order must not be judged by half of the account.

use crate::brokers::alpaca::parse_positions_response;
use crate::http::{parse_decimal_value, parse_price_value};
use crate::traits::VenueError;
use rust_decimal::Decimal;
use serde_json::Value;
use stockwise_types::{InstrumentId, Position, Price, Side};

/// The most orders Alpaca returns at a time. A full page may hide more.
pub(super) const MAX_ORDERS: usize = 500;

/// An account at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountState {
    /// Cash in US dollars.
    pub cash: Decimal,
    /// Cash and holdings together.
    pub equity: Decimal,
    /// The same at 16:00 in New York on the trading day before.
    pub last_equity: Decimal,
    /// Money moved in or out since then, when Alpaca says it.
    pub moved: Option<Decimal>,
    /// Shares held.
    pub holdings: Vec<Holding>,
    /// Orders that can still trade.
    pub open_orders: Vec<AccountOrder>,
}

/// A holding with the broker's own price.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    /// What is held, and what it cost.
    pub position: Position,
    /// The price now.
    pub price: Price,
    /// Shares that no open order has locked, when Alpaca says it.
    pub available: Option<Decimal>,
}

/// An order that can still trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountOrder {
    /// The broker's id.
    pub id: String,
    /// The share.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// Shares that have not traded yet.
    pub remaining: Decimal,
    /// Its limit, or the price that triggers it. `None` when it trades at the market.
    pub price: Option<Price>,
}

impl AccountState {
    /// Profit or loss since [`Self::last_equity`], as the worse of two readings: with the money moved
    /// in or out, and without it. A deposit then cannot hide a loss.
    #[must_use]
    pub fn today(&self) -> Decimal {
        let change = self.equity - self.last_equity;
        change.min(change - self.moved.unwrap_or_default())
    }
}

fn unclear(what: impl std::fmt::Display) -> VenueError {
    VenueError::Parse(format!("alpaca account: {what}"))
}

fn json(body: &str) -> Result<Value, VenueError> {
    serde_json::from_str(body).map_err(unclear)
}

fn text<'a>(row: &'a Value, key: &str) -> Result<&'a str, VenueError> {
    let found = row[key].as_str().filter(|s| !s.is_empty());
    found.ok_or_else(|| unclear(format!("`{key}` is missing")))
}

fn number(row: &Value, key: &str) -> Result<Decimal, VenueError> {
    if row[key].is_null() {
        return Err(unclear(format!("`{key}` is missing")));
    }
    parse_decimal_value(&row[key], key)
}

/// Only shares are counted here: an option or a coin has other units.
fn only_shares(row: &Value) -> Result<(), VenueError> {
    match text(row, "asset_class")? {
        "us_equity" => Ok(()),
        other => Err(VenueError::Unsupported(format!(
            "the Alpaca practice account has something other than shares (`{other}`), which the risk limits cannot count"
        ))),
    }
}

/// The account without its holdings and orders.
pub(super) fn parse_money(body: &str) -> Result<AccountState, VenueError> {
    let account = json(body)?;
    if text(&account, "currency")? != "USD" {
        return Err(unclear("it is not in US dollars"));
    }
    let stopped = |why: &str| VenueError::Rejected {
        venue: "alpaca".into(),
        reason: format!("the practice account cannot trade: {why}"),
    };
    let status = text(&account, "status")?;
    if status != "ACTIVE" {
        return Err(stopped(&format!("its status is {status}")));
    }
    for key in [
        "trading_blocked",
        "account_blocked",
        "trade_suspended_by_user",
    ] {
        match account[key].as_bool() {
            Some(false) => {}
            Some(true) => return Err(stopped(key)),
            None => return Err(unclear(format!("`{key}` is missing"))),
        }
    }
    let last_equity = number(&account, "last_equity")?;
    if last_equity <= Decimal::ZERO {
        return Err(unclear(
            "it has no value of an earlier trading day yet, so today's result is not known. Try again after the next trading day",
        ));
    }
    let moved = &account["intraday_adjustments"];
    let moved = (!moved.is_null()).then(|| number(&account, "intraday_adjustments"));
    Ok(AccountState {
        cash: number(&account, "cash")?,
        equity: number(&account, "equity")?,
        last_equity,
        moved: moved.transpose()?,
        holdings: Vec::new(),
        open_orders: Vec::new(),
    })
}

pub(super) fn parse_holdings(body: &str) -> Result<Vec<Holding>, VenueError> {
    let rows = json(body)?;
    let rows = rows
        .as_array()
        .ok_or_else(|| unclear("no list of holdings"))?;
    let positions = parse_positions_response(body)?;
    let holdings = rows.iter().zip(positions).map(|(row, position)| {
        only_shares(row)?;
        if position.net_qty() < Decimal::ZERO {
            return Err(VenueError::Unsupported(format!(
                "the Alpaca practice account has sold {} short. Its cash then holds money that has to be paid back, \
                 which is not counted here; buy those shares back at Alpaca first",
                position.instrument.symbol()
            )));
        }
        let price = parse_price_value(&row["current_price"], "current_price")?;
        let available = &row["qty_available"];
        let available = (!available.is_null()).then(|| number(row, "qty_available"));
        Ok(Holding {
            position,
            price,
            available: available.transpose()?,
        })
    });
    holdings.collect()
}

pub(super) fn parse_open_orders(body: &str) -> Result<Vec<AccountOrder>, VenueError> {
    let rows = json(body)?;
    let rows = rows
        .as_array()
        .ok_or_else(|| unclear("no list of orders"))?;
    if rows.len() >= MAX_ORDERS {
        return Err(unclear("it has too many open orders to see all of them"));
    }
    let orders = rows.iter().map(|row| {
        only_shares(row)?;
        if row["legs"].as_array().is_some_and(|legs| !legs.is_empty()) {
            return Err(unclear(
                "an open order has several parts, which are not counted here",
            ));
        }
        let symbol = text(row, "symbol")?;
        let remaining = number(row, "qty")? - number(row, "filled_qty")?;
        if remaining < Decimal::ZERO {
            return Err(unclear(format!(
                "an open order for {symbol} filled more than it asked for"
            )));
        }
        let price = match text(row, "type")? {
            "limit" | "stop_limit" => Some(parse_price_value(&row["limit_price"], "limit_price")?),
            "stop" => Some(parse_price_value(&row["stop_price"], "stop_price")?),
            _ => None,
        };
        Ok(AccountOrder {
            id: text(row, "id")?.to_string(),
            instrument: InstrumentId::try_new("ALPACA", symbol).map_err(unclear)?,
            side: match text(row, "side")? {
                "buy" => Side::Buy,
                "sell" => Side::Sell,
                other => return Err(unclear(format!("an open order has the side `{other}`"))),
            },
            remaining,
            price,
        })
    });
    orders.collect()
}
