//! A named broker's charges must be the same in a backtest and in paper trading, share by share.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::{EventEnvelope, SimulatedClock};
use stockwise_engine::{
    CostModel, FillTiming, PaperBackplane, PaperBroker, PriceList, ReplayConfig, Strategy,
    StrategyContext, run_replay, step,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Price, Qty, RiskLimits, Side, TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// The same company on both exchanges.
const NSE: &str = "INFY.NS";
const BSE: &str = "500209.BO";

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    }
}

fn order(id: &str, symbol: &str, side: Side, order_type: OrderType) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: symbol.parse().unwrap(),
        side,
        qty: Qty::new(dec!(100)),
        order_type,
        tif: TimeInForce::Gtc,
    }
}

/// Buys 100 of a share after its first bar and sells them after its second.
struct RoundTrip(Vec<InstrumentId>);

impl Strategy for RoundTrip {
    fn name(&self) -> &str {
        "round-trip"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let id = env.payload.instrument();
        let seen = self.0.iter().filter(|i| *i == id).count();
        self.0.push(id.clone());
        let side = match seen {
            0 => Side::Buy,
            1 => Side::Sell,
            _ => return Vec::new(),
        };
        let name = id.to_string();
        vec![order(
            &format!("{name}-{seen}"),
            &name,
            side,
            OrderType::Market,
        )]
    }
}

fn fees(mut fills: Vec<Fill>) -> Vec<(String, Side, Decimal)> {
    fills.sort_by(|a, b| a.client_order_id.cmp(&b.client_order_id));
    let fee = |f: &Fill| (f.instrument.symbol().to_string(), f.side, f.fee.amount);
    fills.iter().map(fee).collect()
}

#[test]
fn a_backtest_and_paper_trading_charge_each_share_the_same() {
    // Flat at 1,000, so each order is worth 100,050 (buy) or 99,950 (sell) after slippage.
    let zerodha = [
        (BSE, Side::Buy, dec!(119.60)),
        (BSE, Side::Sell, dec!(119.83)),
        (NSE, Side::Buy, dec!(118.80)),
        (NSE, Side::Sell, dec!(119.03)),
    ];
    let standard = [
        (BSE, Side::Buy, dec!(143.20)),
        (BSE, Side::Sell, dec!(144.02)),
        (NSE, Side::Buy, dec!(142.28)),
        (NSE, Side::Sell, dec!(143.10)),
    ];
    for (prices, expected) in [
        (PriceList::Zerodha, zerodha),
        (PriceList::Standard, standard),
    ] {
        // Whichever share comes first must not decide what the other pays.
        for symbols in [[NSE, BSE], [BSE, NSE]] {
            let bars = |symbol: &'static str| {
                (0..4).map(move |day| {
                    MarketEvent::Bar(Bar {
                        instrument: symbol.parse().unwrap(),
                        open_ts_ns: day * DAY_NS,
                        close_ts_ns: (day + 1) * DAY_NS - 1,
                        open: px(dec!(1000)),
                        high: px(dec!(1000)),
                        low: px(dec!(1000)),
                        close: px(dec!(1000)),
                        volume: dec!(1000),
                    })
                })
            };
            let mut events: Vec<_> = symbols.into_iter().flat_map(bars).collect();
            events.sort_by_key(MarketEvent::ts_ns);
            let cash = Money::new(dec!(1000000), Currency::INR);

            let cfg = ReplayConfig {
                initial_cash: cash,
                cost_model: CostModel::for_instrument(&symbols[0].parse().unwrap(), prices),
                risk_limits: limits(),
                allow_short: false,
                fill_timing: FillTiming::NextOpen,
                dividends: Default::default(),
            };
            let backtest = run_replay(&mut RoundTrip(Vec::new()), &events, &cfg).unwrap();

            let mut account = PaperBackplane::open_in_memory().unwrap();
            account.deposit(cash).unwrap();
            let mut broker = PaperBroker::new(&mut account, limits(), Currency::INR);
            broker.prices = prices;
            let (clock, mut strategy, mut seq) = (SimulatedClock::new(0), RoundTrip(Vec::new()), 0);
            for event in &events {
                clock.advance_to(event.ts_ns()).unwrap();
                step(&mut strategy, &mut broker, event, &clock, &mut seq).unwrap();
            }

            let expected = expected.map(|(s, side, fee)| (s.to_string(), side, fee));
            assert_eq!(fees(backtest.fills), expected, "{prices:?} {symbols:?}");
            assert_eq!(fees(account.recent_fills(9).unwrap()), expected);
        }
    }
}

#[test]
fn a_waiting_order_keeps_the_charges_it_was_placed_with() {
    let id: InstrumentId = NSE.parse().unwrap();
    let inr = Currency::INR;
    // 100 at 990: STT 99, stamp 14.85, SEBI 0.099, then exchange 3.0393 and GST 0.564894 at
    // Zerodha, or brokerage 20, exchange 2.9403 and GST 4.147074.
    for (placed, later, fee) in [
        (PriceList::Zerodha, PriceList::Standard, dec!(117.55)),
        (PriceList::Standard, PriceList::Zerodha, dec!(141.04)),
    ] {
        let mut account = PaperBackplane::open_in_memory().unwrap();
        account.deposit(Money::new(dec!(1000000), inr)).unwrap();
        let limit = |p| OrderType::Limit { price: px(p) };
        let mut send = |intent: &OrderIntent, prices| {
            let model = CostModel::for_instrument(&id, prices);
            account
                .execute_order(intent, px(dec!(1000)), inr, &model, &limits())
                .unwrap()
        };
        let rested = send(&order("wait", NSE, Side::Buy, limit(dec!(980))), placed);
        assert!(matches!(rested, ExecutionEvent::Accepted { .. }));
        let amend = OrderIntent::Amend {
            client_order_id: "wait".into(),
            instrument: id.clone(),
            new_qty: None,
            new_limit: Some(px(dec!(990))),
        };
        send(&amend, later);
        let bar = MarketEvent::Bar(Bar {
            instrument: id.clone(),
            open_ts_ns: i64::MAX / 2,
            close_ts_ns: i64::MAX / 2 + DAY_NS,
            open: px(dec!(995)),
            high: px(dec!(995)),
            low: px(dec!(985)),
            close: px(dec!(988)),
            volume: dec!(1000),
        });
        account
            .on_market(&bar, &limits(), &Default::default(), i64::MAX / 2 + DAY_NS)
            .unwrap();
        let fills = account.recent_fills(9).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].fill_price, px(dec!(990)));
        assert_eq!(fills[0].fee.amount, fee, "{placed:?}, then {later:?}");
    }
}
