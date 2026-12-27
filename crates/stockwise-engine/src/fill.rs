//! Matching of one order against one market event. Pure: no ledger, no risk, no clock.
//!
//! Replay and paper both match here, so an order gets the same price in either.

use crate::costs::CostModel;
use crate::error::EngineError;
use rust_decimal::Decimal;
use stockwise_types::{
    Bar, InstrumentId, MarketEvent, OrderBookL2, OrderType, Price, Qty, SessionState, Side, Tick,
    TimeInForce,
};

/// What happened to an order that met a price.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    /// The order trades. `qty` can be less than asked for only against an order book.
    Fill {
        /// Execution price, slippage included.
        price: Price,
        /// Executed quantity.
        qty: Qty,
    },
    /// Nothing traded. The order type differs from the original once a stop-limit has triggered.
    Rest(OrderType),
}

/// Whether the order may only trade at once: market orders and `Ioc` / `Fok`.
#[must_use]
pub const fn is_one_shot(order_type: OrderType, tif: TimeInForce) -> bool {
    matches!(order_type, OrderType::Market) || matches!(tif, TimeInForce::Ioc | TimeInForce::Fok)
}

/// When the first price inside `event` traded: a bar's open, otherwise the event time.
#[must_use]
pub const fn first_price_ts_ns(event: &MarketEvent) -> i64 {
    match event {
        MarketEvent::Bar(bar) => bar.open_ts_ns,
        MarketEvent::Tick(tick) => tick.ts_ns,
        MarketEvent::BookSnapshot(book) => book.ts_ns,
    }
}

/// A quote that knows only one price.
#[must_use]
pub fn price_quote(instrument: InstrumentId, price: Price, ts_ns: i64) -> MarketEvent {
    MarketEvent::Tick(Tick {
        instrument,
        ts_ns,
        last: price,
        size: Qty::new(Decimal::ZERO),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    })
}

/// The type of an order with these prices of the user's own.
#[must_use]
pub const fn order_type_of(limit: Option<Price>, stop: Option<Price>) -> OrderType {
    match (stop, limit) {
        (Some(trigger), Some(limit)) => OrderType::StopLimit { trigger, limit },
        (Some(trigger), None) => OrderType::Stop { trigger },
        (None, Some(price)) => OrderType::Limit { price },
        (None, None) => OrderType::Market,
    }
}

/// Why a new stop order makes no sense while the price is `last`: it would trade at once, or it could never get
/// its limit. A sentence for the user.
#[must_use]
pub fn stop_mistake(order_type: OrderType, side: Side, last: Price) -> Option<String> {
    let (trigger, limit) = match order_type {
        OrderType::Stop { trigger } => (trigger, None),
        OrderType::StopLimit { trigger, limit } => (trigger, Some(limit)),
        OrderType::Market | OrderType::Limit { .. } => return None,
    };
    if triggered(side, last, trigger) {
        return Some(match side {
            Side::Sell => format!(
                "a stop to sell waits for a lower price, and the price of {last} is not above the stop of {trigger}; \
                 set a lower stop, or sell without one"
            ),
            Side::Buy => format!(
                "a stop to buy waits for a higher price, and the price of {last} is not below the stop of {trigger}; \
                 set a higher stop, or buy without one"
            ),
        });
    }
    let limit = limit.filter(|limit| !within_limit(side, trigger, *limit))?;
    Some(match side {
        Side::Sell => format!(
            "the limit of {limit} is above the stop of {trigger}, so the order would not sell when the price falls to \
             the stop; set the limit at the stop or below it"
        ),
        Side::Buy => format!(
            "the limit of {limit} is below the stop of {trigger}, so the order would not buy when the price rises to \
             the stop; set the limit at the stop or above it"
        ),
    })
}

/// Whether `price` has reached a stop's trigger.
fn triggered(side: Side, price: Price, trigger: Price) -> bool {
    match side {
        Side::Buy => price >= trigger,
        Side::Sell => price <= trigger,
    }
}

/// Whether `price` is as good as the limit or better.
fn within_limit(side: Side, price: Price, limit: Price) -> bool {
    match side {
        Side::Buy => price <= limit,
        Side::Sell => price >= limit,
    }
}

/// The better of two prices for `side`.
fn better(side: Side, a: Price, b: Price) -> Price {
    match side {
        Side::Buy => a.min(b),
        Side::Sell => a.max(b),
    }
}

/// The worse of two prices for `side`.
fn worse(side: Side, a: Price, b: Price) -> Price {
    match side {
        Side::Buy => a.max(b),
        Side::Sell => a.min(b),
    }
}

fn slip(cost_model: &CostModel, side: Side, base: Price) -> Result<Price, EngineError> {
    cost_model
        .try_fill_price(side, base)
        .ok_or(EngineError::InvalidSlippage {
            side,
            price: base.as_decimal(),
            slippage_bps: cost_model.slippage_bps,
        })
}

/// Match an order against the price that is on screen now: a quote, or a finished bar's close.
///
/// Order-book levels that trade are taken out of `event`, so the next order sees what is left.
pub fn match_now(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    tif: TimeInForce,
    event: &mut MarketEvent,
    cost_model: &CostModel,
) -> Result<Match, EngineError> {
    match event {
        MarketEvent::Bar(bar) => {
            match_price(order_type, side, qty, bar.close, bar.close, cost_model)
        }
        MarketEvent::Tick(tick) => match_price(
            order_type,
            side,
            qty,
            tick.last,
            tick_price(tick, side),
            cost_model,
        ),
        MarketEvent::BookSnapshot(book) => match_book(order_type, side, qty, tif, book, cost_model),
    }
}

/// Match a waiting order against a later event.
///
/// A one-shot order gets the first price only, which for a bar is its open. Any other order also
/// sees the bar's range.
pub fn match_waiting(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    tif: TimeInForce,
    event: &mut MarketEvent,
    cost_model: &CostModel,
) -> Result<Match, EngineError> {
    let one_shot = is_one_shot(order_type, tif);
    match event {
        MarketEvent::Bar(bar) if one_shot => {
            match_price(order_type, side, qty, bar.open, bar.open, cost_model)
        }
        MarketEvent::Bar(bar) => match_bar_range(order_type, side, qty, bar, cost_model),
        // ponytail: a waiting limit or stop fills whole at the best level, whatever its size. Sweep
        // the levels, as one-shot orders do, once replays use recorded books.
        MarketEvent::BookSnapshot(book) if !one_shot => {
            let best = match side {
                Side::Buy => book.best_ask(),
                Side::Sell => book.best_bid(),
            };
            match best {
                Some(price) => match_price(order_type, side, qty, price, price, cost_model),
                None => Ok(Match::Rest(order_type)),
            }
        }
        _ => match_now(order_type, side, qty, tif, event, cost_model),
    }
}

/// Buyers pay the ask and sellers get the bid, or the last price when the quote has neither.
pub(crate) fn tick_price(tick: &Tick, side: Side) -> Price {
    match side {
        Side::Buy => tick.ask,
        Side::Sell => tick.bid,
    }
    .unwrap_or(tick.last)
}

/// Match against a single price: `last` triggers stops, `quote` is what the order trades at.
pub(crate) fn match_price(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    last: Price,
    quote: Price,
    cost_model: &CostModel,
) -> Result<Match, EngineError> {
    let price = match order_type {
        OrderType::Market => Some(slip(cost_model, side, quote)?),
        OrderType::Stop { trigger } if triggered(side, last, trigger) => {
            Some(slip(cost_model, side, quote)?)
        }
        OrderType::Limit { price: limit } => within_limit(side, quote, limit).then_some(quote),
        OrderType::StopLimit { trigger, limit } if triggered(side, last, trigger) => {
            let limit_order = OrderType::Limit { price: limit };
            return match_price(limit_order, side, qty, last, quote, cost_model);
        }
        OrderType::Stop { .. } | OrderType::StopLimit { .. } => None,
    };
    Ok(price.map_or(Match::Rest(order_type), |price| Match::Fill { price, qty }))
}

fn match_bar_range(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    bar: &Bar,
    cost_model: &CostModel,
) -> Result<Match, EngineError> {
    // The best and the worst price the bar offered this side.
    let (best, worst) = match side {
        Side::Buy => (bar.low, bar.high),
        Side::Sell => (bar.high, bar.low),
    };
    let price = match order_type {
        OrderType::Market => Some(slip(cost_model, side, bar.open)?),
        OrderType::Limit { price: limit } => {
            within_limit(side, best, limit).then(|| better(side, limit, bar.open))
        }
        OrderType::Stop { trigger } if triggered(side, worst, trigger) => {
            Some(slip(cost_model, side, worse(side, trigger, bar.open))?)
        }
        OrderType::StopLimit { trigger, limit } if triggered(side, worst, trigger) => {
            let limit_order = OrderType::Limit { price: limit };
            if triggered(side, bar.open, trigger) {
                return match_bar_range(limit_order, side, qty, bar, cost_model);
            }
            if within_limit(side, trigger, limit) {
                Some(trigger)
            } else if within_limit(side, bar.close, limit) {
                Some(limit)
            } else {
                // The bar may have touched the limit only before the trigger, so do not fill.
                return Ok(Match::Rest(limit_order));
            }
        }
        OrderType::Stop { .. } | OrderType::StopLimit { .. } => None,
    };
    Ok(price.map_or(Match::Rest(order_type), |price| Match::Fill { price, qty }))
}

fn match_book(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    tif: TimeInForce,
    book: &mut OrderBookL2,
    cost_model: &CostModel,
) -> Result<Match, EngineError> {
    let best = match side {
        Side::Buy => book.best_ask(),
        Side::Sell => book.best_bid(),
    };
    let hit = |trigger| best.is_some_and(|price| triggered(side, price, trigger));
    let (limit, resting) = match order_type {
        OrderType::Market => (None, order_type),
        OrderType::Limit { price } => (Some(price), order_type),
        OrderType::Stop { trigger } if hit(trigger) => (None, order_type),
        OrderType::StopLimit { trigger, limit } if hit(trigger) => {
            (Some(limit), OrderType::Limit { price: limit })
        }
        OrderType::Stop { .. } | OrderType::StopLimit { .. } => return Ok(Match::Rest(order_type)),
    };
    let Some((average, qty)) = sweep(book, side, limit, qty, tif) else {
        return Ok(Match::Rest(resting));
    };
    let price = match limit {
        Some(_) => average,
        None => slip(cost_model, side, average)?,
    };
    Ok(Match::Fill { price, qty })
}

/// Take up to `qty` from the book, best level first. Returns the average price and the quantity,
/// or `None`, with the book unchanged, when nothing trades or a `Fok` order cannot fill whole.
fn sweep(
    book: &mut OrderBookL2,
    side: Side,
    limit: Option<Price>,
    qty: Qty,
    tif: TimeInForce,
) -> Option<(Price, Qty)> {
    let levels = match side {
        Side::Buy => &mut book.asks,
        Side::Sell => &mut book.bids,
    };
    let mut order: Vec<usize> = (0..levels.len())
        .filter(|&i| {
            levels[i].qty.as_decimal() > Decimal::ZERO
                && limit.is_none_or(|limit| within_limit(side, levels[i].price, limit))
        })
        .collect();
    order.sort_by_key(|&i| levels[i].price);
    if side == Side::Sell {
        order.reverse();
    }

    let want = qty.as_decimal();
    let (mut filled, mut notional) = (Decimal::ZERO, Decimal::ZERO);
    let mut taken = Vec::new();
    for i in order {
        let take = (want - filled).min(levels[i].qty.as_decimal());
        if take <= Decimal::ZERO {
            break;
        }
        filled += take;
        notional = notional.checked_add(take.checked_mul(levels[i].price.as_decimal())?)?;
        taken.push((i, take));
    }
    if filled <= Decimal::ZERO || (tif == TimeInForce::Fok && filled < want) {
        return None;
    }
    let price = Price::try_new(notional.checked_div(filled)?).ok()?;
    for (i, take) in taken {
        levels[i].qty = Qty::new(levels[i].qty.as_decimal() - take);
    }
    Some((price, Qty::new(filled)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::BookLevel;

    fn px(v: Decimal) -> Price {
        Price::try_new(v).unwrap()
    }

    fn inst() -> InstrumentId {
        "ALPACA:AAPL".parse().unwrap()
    }

    /// Match a waiting one-unit order against a bar given as (open, high, low, close).
    fn on_bar(
        order_type: OrderType,
        side: Side,
        tif: TimeInForce,
        ohlc: [Decimal; 4],
    ) -> Result<Decimal, OrderType> {
        let [open, high, low, close] = ohlc.map(px);
        let mut event = MarketEvent::Bar(Bar {
            instrument: inst(),
            open_ts_ns: 0,
            close_ts_ns: 1,
            open,
            high,
            low,
            close,
            volume: dec!(1),
        });
        let one = Qty::new(dec!(1));
        match match_waiting(order_type, side, one, tif, &mut event, &CostModel::none()).unwrap() {
            Match::Fill { price, .. } => Ok(price.as_decimal()),
            Match::Rest(rest) => Err(rest),
        }
    }

    fn stop_limit(trigger: Decimal, limit: Decimal) -> OrderType {
        OrderType::StopLimit {
            trigger: px(trigger),
            limit: px(limit),
        }
    }

    #[test]
    fn a_bar_does_not_fill_a_stop_limit_before_its_trigger() {
        use Side::{Buy, Sell};
        let gtc = TimeInForce::Gtc;
        let limit = |p| OrderType::Limit { price: px(p) };
        for (side, trigger, lim, ohlc, want) in [
            // Triggers on the way up: fills at the trigger, not at the open of 100.
            (
                Buy,
                dec!(105),
                dec!(106),
                [100, 107, 99, 107],
                Ok(dec!(105)),
            ),
            (Sell, dec!(95), dec!(94), [100, 101, 93, 93], Ok(dec!(95))),
            // Opens past the trigger: a plain limit order from the open.
            (
                Buy,
                dec!(105),
                dec!(110),
                [107, 108, 106, 108],
                Ok(dec!(107)),
            ),
            (Sell, dec!(95), dec!(90), [93, 94, 92, 92], Ok(dec!(93))),
            (
                Buy,
                dec!(105),
                dec!(106),
                [108, 109, 105, 109],
                Ok(dec!(106)),
            ),
            // Gaps over the limit and stays there: triggered, now a limit order.
            (
                Buy,
                dec!(105),
                dec!(106),
                [108, 109, 107, 109],
                Err(limit(dec!(106))),
            ),
            // Limit below the trigger. Only the close proves the price came back.
            (
                Buy,
                dec!(105),
                dec!(104),
                [100, 106, 99, 103],
                Ok(dec!(104)),
            ),
            (
                Buy,
                dec!(105),
                dec!(104),
                [100, 106, 99, 106],
                Err(limit(dec!(104))),
            ),
            (Sell, dec!(95), dec!(96), [100, 101, 94, 97], Ok(dec!(96))),
            (
                Sell,
                dec!(95),
                dec!(96),
                [100, 101, 94, 94],
                Err(limit(dec!(96))),
            ),
            // Never reaches the trigger, though the limit was available.
            (
                Buy,
                dec!(105),
                dec!(106),
                [100, 104, 99, 104],
                Err(stop_limit(dec!(105), dec!(106))),
            ),
        ] {
            let got = on_bar(
                stop_limit(trigger, lim),
                side,
                gtc,
                ohlc.map(|v: i32| Decimal::from(v)),
            );
            assert_eq!(got, want, "{side:?} {trigger}/{lim} on {ohlc:?}");
        }
    }

    #[test]
    fn one_shot_orders_see_only_the_open_of_a_bar() {
        let ohlc = [dec!(100), dec!(110), dec!(90), dec!(105)];
        let limit = |p| OrderType::Limit { price: px(p) };
        let buy = |ot, tif| on_bar(ot, Side::Buy, tif, ohlc);
        assert_eq!(buy(OrderType::Market, TimeInForce::Gtc), Ok(dec!(100)));
        assert_eq!(buy(limit(dec!(101)), TimeInForce::Ioc), Ok(dec!(100)));
        // 95 traded later in the bar, which an Ioc order does not wait for.
        assert_eq!(buy(limit(dec!(95)), TimeInForce::Ioc), Err(limit(dec!(95))));
        assert_eq!(buy(limit(dec!(95)), TimeInForce::Fok), Err(limit(dec!(95))));
        assert_eq!(buy(limit(dec!(95)), TimeInForce::Day), Ok(dec!(95)));
    }

    #[test]
    fn market_orders_on_a_tick_pay_the_ask_or_get_the_bid() {
        let quote = |bid, ask| {
            MarketEvent::Tick(Tick {
                instrument: inst(),
                ts_ns: 1,
                last: px(dec!(100)),
                size: Qty::new(dec!(1)),
                bid,
                ask,
                session: SessionState::Regular,
            })
        };
        let slipped = CostModel {
            slippage_bps: dec!(100),
            ..CostModel::none()
        };
        let both = quote(Some(px(dec!(99))), Some(px(dec!(102))));
        for (event, side, want) in [
            (&both, Side::Buy, dec!(103.02)),
            (&both, Side::Sell, dec!(98.01)),
            (&quote(None, None), Side::Buy, dec!(101.00)),
        ] {
            let got = match_now(
                OrderType::Market,
                side,
                Qty::new(dec!(1)),
                TimeInForce::Ioc,
                &mut event.clone(),
                &slipped,
            );
            assert!(
                matches!(got, Ok(Match::Fill { price, .. }) if price.as_decimal() == want),
                "{got:?}, want {want}"
            );
        }
    }

    #[test]
    fn a_book_fill_takes_the_best_levels_first_and_uses_them_up() {
        let level = |p, q| BookLevel {
            price: px(p),
            qty: Qty::new(q),
        };
        let mut event = MarketEvent::BookSnapshot(OrderBookL2 {
            instrument: inst(),
            ts_ns: 1,
            bids: vec![level(dec!(97), dec!(5)), level(dec!(99), dec!(1))],
            asks: vec![],
        });
        let mut sell = |qty, tif| {
            match_now(
                OrderType::Market,
                Side::Sell,
                Qty::new(qty),
                tif,
                &mut event,
                &CostModel::none(),
            )
            .unwrap()
        };
        let fill = |p, q| Match::Fill {
            price: px(p),
            qty: Qty::new(q),
        };
        // 1 at 99 and 1 at 97.
        assert_eq!(sell(dec!(2), TimeInForce::Ioc), fill(dec!(98), dec!(2)));
        assert_eq!(
            sell(dec!(5), TimeInForce::Fok),
            Match::Rest(OrderType::Market)
        );
        assert_eq!(sell(dec!(5), TimeInForce::Ioc), fill(dec!(97), dec!(4)));
    }
}
