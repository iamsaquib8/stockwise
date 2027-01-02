//! Exact `Decimal` and integer minor-unit financial domain primitives for StockWise.

pub mod corporate_action;
pub mod dividend;
pub mod error;
pub mod folders;
pub mod fx;
pub mod instrument;
pub mod listing;
pub mod market;
pub mod money;
pub mod order;
pub mod position;
pub mod private_fs;
pub mod quote_unit;
pub mod risk;
pub mod split;
pub mod watchlists;

pub use corporate_action::*;
pub use dividend::*;
pub use error::*;
pub use fx::*;
pub use instrument::*;
pub use listing::*;
pub use market::*;
pub use money::*;
pub use order::*;
pub use position::*;
pub use quote_unit::*;
pub use risk::*;
pub use split::*;

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn workspace_compiles() {
        assert_eq!(env!("CARGO_PKG_NAME"), "stockwise-types");
        assert_eq!(CRATE_NAME, "stockwise-types");
    }

    #[test]
    fn crate_root_reexports_all_task2_and_task3_domain_types() {
        let id: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let px = Price::try_new(dec!(64000)).unwrap();
        let qty = Qty::new(dec!(0.5));
        let tick = Tick {
            instrument: id.clone(),
            ts_ns: 1,
            last: px,
            size: qty,
            bid: Some(px),
            ask: Some(px),
            session: SessionState::Regular,
        };
        let _evt = MarketEvent::Tick(tick);
        let _intent = OrderIntent::Submit {
            client_order_id: "o1".into(),
            instrument: id.clone(),
            side: Side::Buy,
            qty,
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        };
        let mut pos = Position::new(id.clone(), Currency::USDT, dec!(1));
        let fill = Fill {
            client_order_id: "o1".into(),
            venue_order_id: "v1".into(),
            instrument: id,
            side: Side::Buy,
            fill_price: px,
            fill_qty: qty,
            fee: Money::new(dec!(0.00125000), Currency::USDT),
            ts_ns: 2,
        };
        pos.apply_fill(&fill).unwrap();
        let _lot: Lot = pos.lots[0];
        let _exec = ExecutionEvent::Filled(fill);
        let _limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(20),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        };
    }
}
