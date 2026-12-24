//! Holdings booked in the configured currency before their real one was known.

use rust_decimal_macros::dec;
use stockwise_engine::{CostModel, PaperBackplane, PriceList};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Price, Qty, RiskLimits,
    Side, TimeInForce,
};

#[test]
fn a_us_share_booked_in_rupees_can_be_sold_and_bought_again() {
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    let price = Price::try_new(dec!(200)).unwrap();
    let risk = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };
    let dir = std::env::temp_dir().join(format!("stockwise-old-currency-{}", std::process::id()));
    let mut paper = PaperBackplane::open(&dir.join("paper.db")).unwrap();
    for currency in [Currency::INR, Currency::USD] {
        paper.deposit(Money::new(dec!(100000), currency)).unwrap();
    }
    let order = |paper: &mut PaperBackplane, id: &str, side, currency| {
        let intent = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: aapl.clone(),
            side,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let costs = CostModel::for_instrument(&aapl, PriceList::Standard);
        let event = paper.execute_order(&intent, price, currency, &costs, &risk);
        (event, paper.positions().unwrap())
    };

    let (bought, held) = order(&mut paper, "old-buy", Side::Buy, Currency::INR);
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
    let (sold, held) = order(&mut paper, "close", Side::Sell, close_in);
    assert!(matches!(sold, Ok(ExecutionEvent::Filled(_))), "{sold:?}");
    assert!(held.is_empty());
    let rupees = paper.ledger().cash_balance(Currency::INR);
    let lost = paper.ledger().daily_pnl(Currency::INR);
    assert!(lost < dec!(0));

    // Buying it again starts a dollar position. The rupee loss stays in rupees.
    for reopened in [false, true] {
        if reopened {
            paper = PaperBackplane::open(&dir.join("paper.db")).unwrap();
        }
        let (bought, held) = order(
            &mut paper,
            &format!("again-{reopened}"),
            Side::Buy,
            Currency::USD,
        );
        assert!(
            matches!(bought, Ok(ExecutionEvent::Filled(_))),
            "{bought:?}"
        );
        assert_eq!(held[0].currency, Currency::USD);
        assert_eq!(held[0].realized_pnl, dec!(0));
        assert_eq!(paper.ledger().cash_balance(Currency::INR), rupees);
        assert_eq!(paper.ledger().daily_pnl(Currency::INR), lost);
        assert_eq!(paper.ledger().daily_pnl(Currency::USD), dec!(0));
    }
    drop(paper);
    std::fs::remove_dir_all(&dir).unwrap();
}
