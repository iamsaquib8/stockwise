//! Holdings booked in the configured currency before their real one was known.

use rust_decimal_macros::dec;
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Price, Qty, RiskLimits,
    Side, TimeInForce,
};

#[test]
fn a_us_share_booked_in_rupees_can_still_be_sold() {
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    let price = Price::try_new(dec!(200)).unwrap();
    let risk = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    for currency in [Currency::INR, Currency::USD] {
        paper.deposit(Money::new(dec!(100000), currency)).unwrap();
    }
    let mut order = |id: &str, side, currency| {
        let intent = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: aapl.clone(),
            side,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let costs = CostModel::for_instrument(&aapl);
        let event = paper.execute_order(&intent, price, currency, &costs, &risk);
        (event, paper.positions().unwrap())
    };

    let (bought, held) = order("old-buy", Side::Buy, Currency::INR);
    assert!(
        matches!(bought, Ok(ExecutionEvent::Filled(_))),
        "{bought:?}"
    );
    let qty = Qty::new(dec!(1));
    assert_eq!(
        aapl.booking_currency(Side::Buy, qty, &held, Currency::INR),
        Currency::USD
    );
    let close_in = aapl.booking_currency(Side::Sell, qty, &held, Currency::INR);
    assert_eq!(close_in, Currency::INR);
    let (sold, held) = order("close", Side::Sell, close_in);
    assert!(matches!(sold, Ok(ExecutionEvent::Filled(_))), "{sold:?}");
    assert!(held.is_empty());
}
