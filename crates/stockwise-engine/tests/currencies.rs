//! Pence, pounds and a feed that changes its mind, on the paper account.

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{
    Broker, CostModel, EngineError, FillTiming, OrderTerms, PaperBackplane, PaperBroker,
    PortfolioLedger, SimBroker, StrategyContext,
};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    QuoteUnit, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

const LIMITS: RiskLimits = RiskLimits {
    max_order_notional: dec!(20000),
    max_position_weight_pct: dec!(25),
    max_daily_loss: dec!(1500),
    kill_switch_armed: false,
};

fn share(raw: &str, unit: &str) -> InstrumentId {
    let id: InstrumentId = raw.parse().unwrap();
    id.with_unit(QuoteUnit::from_feed(unit).unwrap())
}

fn px(price: Decimal) -> Price {
    Price::try_new(price).unwrap()
}

fn account() -> PaperBackplane {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let pounds = Money::new(dec!(100000), Currency::GBP);
    paper.deposit(pounds).unwrap();
    paper
}

/// Send an order in pounds with the market at `price`.
fn send(
    paper: &mut PaperBackplane,
    (tag, side, qty): (&str, Side, i64),
    id: &InstrumentId,
    order_type: OrderType,
    price: Decimal,
    marks: &BTreeMap<InstrumentId, Price>,
) -> Result<ExecutionEvent, EngineError> {
    let intent = OrderIntent::Submit {
        client_order_id: tag.into(),
        instrument: id.clone(),
        side,
        qty: Qty::new(qty.into()),
        order_type,
        tif: TimeInForce::Gtc,
    };
    let costs = CostModel::for_instrument(id);
    let currency = Currency::GBP;
    paper.execute_order_with_marks(&intent, px(price), currency, &costs, &LIMITS, marks)
}

fn filled(event: Result<ExecutionEvent, EngineError>) -> stockwise_types::Fill {
    match event {
        Ok(ExecutionEvent::Filled(fill)) => fill,
        other => panic!("{other:?}"),
    }
}

fn tick(id: &InstrumentId, price: Decimal) -> MarketEvent {
    MarketEvent::Tick(Tick {
        instrument: id.clone(),
        ts_ns: WallClock::new().now_ns(),
        last: px(price),
        size: Qty::ZERO,
        bid: None,
        ask: None,
        session: SessionState::Regular,
    })
}

#[test]
fn pence_and_pounds_are_one_currency_for_cash_charges_and_limits() {
    let mut paper = account();
    let (vod, fund) = (share("VOD.L", "GBp"), share("LON:VWRL", "GBP"));
    let none = BTreeMap::new();
    // 10,000 shares at 126.7 pence are 12,670 pounds, within the limit of 20,000 for one order.
    let buy = ("a", Side::Buy, 10_000);
    let fill = filled(send(
        &mut paper,
        buy,
        &vod,
        OrderType::Market,
        dec!(1.267),
        &none,
    ));
    // 0.1% slippage, then 0.25% charges and 0.5% stamp duty, in pounds.
    assert_eq!(fill.fill_price, px(dec!(1.268267)));
    assert_eq!(fill.fee, Money::new(dec!(95.12), Currency::GBP));
    let cash = paper.ledger().cash_balance(Currency::GBP).amount;
    assert_eq!(cash, dec!(100000) - dec!(12682.67) - dec!(95.12));
    // 20,000 of them are more than one order may be.
    let more = ("b", Side::Buy, 20_000);
    let event = send(
        &mut paper,
        more,
        &vod,
        OrderType::Market,
        dec!(1.267),
        &none,
    );
    assert!(
        matches!(&event, Ok(ExecutionEvent::Rejected { reason, .. }) if reason.contains("25340")),
        "{event:?}"
    );
    // The fund in pounds is weighed against the same cash and the same holding.
    let marks = BTreeMap::from([(vod.clone(), px(dec!(1.267)))]);
    let buy = ("c", Side::Buy, 100);
    filled(send(
        &mut paper,
        buy,
        &fund,
        OrderType::Market,
        dec!(137.35),
        &marks,
    ));
    let marks = BTreeMap::from([(vod, px(dec!(1.267))), (fund.clone(), px(dec!(137.35)))]);
    let equity = paper.ledger().equity(Currency::GBP, &marks).unwrap();
    assert!((dec!(99700)..dec!(99800)).contains(&equity), "{equity}");
    let too_much = ("d", Side::Buy, 100);
    let event = send(
        &mut paper,
        too_much,
        &fund,
        OrderType::Market,
        dec!(137.35),
        &marks,
    );
    assert!(
        matches!(&event, Ok(ExecutionEvent::Rejected { .. })),
        "27% of the account: {event:?}"
    );
    let codes: Vec<_> = paper.cash_balances().unwrap();
    assert_eq!(codes.len(), 1, "no second currency for pence");
}

#[test]
fn a_price_typed_in_pence_is_refused_with_what_it_would_be_in_pounds() {
    let mut paper = account();
    let (vod, none) = (share("VOD.L", "GBp"), BTreeMap::new());
    let at = |price| OrderType::Limit { price: px(price) };
    let buy = ("a", Side::Buy, 10);
    let err = send(&mut paper, buy, &vod, at(dec!(125)), dec!(1.267), &none).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("pence") && text.contains("1.25"), "{text}");
    assert!(paper.open_orders().unwrap().is_empty());
    let waits = send(&mut paper, buy, &vod, at(dec!(1.25)), dec!(1.267), &none);
    assert!(matches!(waits, Ok(ExecutionEvent::Accepted { .. })));
}

#[test]
fn a_feed_that_names_another_unit_blocks_the_share_and_changes_no_booking() {
    for (now, price) in [("GBP", dec!(126.7)), ("USD", dec!(1.7))] {
        let mut paper = account();
        let (vod, none) = (share("VOD.L", "GBp"), BTreeMap::new());
        let buy = ("a", Side::Buy, 100);
        filled(send(
            &mut paper,
            buy,
            &vod,
            OrderType::Market,
            dec!(1.267),
            &none,
        ));
        let limit = OrderType::Limit { price: px(dec!(1)) };
        send(
            &mut paper,
            ("w", Side::Buy, 10),
            &vod,
            limit,
            dec!(1.267),
            &none,
        )
        .unwrap();
        let stop = OrderType::Stop {
            trigger: px(dec!(1)),
        };
        send(
            &mut paper,
            ("s", Side::Sell, 100),
            &vod,
            stop,
            dec!(1.267),
            &none,
        )
        .unwrap();
        assert_eq!(paper.saved_unit(&vod).unwrap(), vod.unit());
        let (held, cash) = (paper.positions().unwrap(), paper.cash_balances().unwrap());

        let changed = share("LON:VOD", now);
        let why = paper.currency_conflict(&changed).unwrap().unwrap();
        assert!(why.contains("GBp (pence)") && why.contains(now), "{why}");
        assert!(
            why.contains("`stockwise order sell VOD.L 100 --limit PRICE`")
                || why.contains("LON:VOD")
        );
        for side in [Side::Buy, Side::Sell] {
            let refused = send(
                &mut paper,
                ("b", side, 10),
                &changed,
                OrderType::Market,
                price,
                &none,
            );
            assert!(
                matches!(refused, Err(EngineError::CurrencyChanged(_))),
                "{refused:?}"
            );
        }
        // Waiting orders do not meet such a price, not even one far beyond their own.
        let now_ns = WallClock::new().now_ns();
        for price in [dec!(0.5), price] {
            let met = paper.on_market(&tick(&changed, price), &LIMITS, &none, now_ns);
            assert!(met.unwrap().is_empty());
        }
        assert_eq!(paper.open_orders().unwrap().len(), 2);
        assert_eq!(paper.positions().unwrap(), held);
        assert_eq!(paper.cash_balances().unwrap(), cash);

        // It does not value the holding either: other shares in pounds cannot be bought meanwhile.
        let fund = share("VWRL.L", "GBP");
        let marks = BTreeMap::from([(changed.clone(), px(price))]);
        let blocked = send(
            &mut paper,
            ("f", Side::Buy, 1),
            &fund,
            OrderType::Market,
            dec!(137),
            &marks,
        );
        assert!(
            !matches!(blocked, Ok(ExecutionEvent::Filled(_))),
            "{blocked:?}"
        );
        assert!(paper.accept_unit(&changed).is_err(), "still held");

        // Closed at a price of the user's own, in what it was booked in.
        for id in ["w", "s"] {
            paper.cancel_order(id).unwrap();
        }
        filled(send(
            &mut paper,
            ("x", Side::Sell, 100),
            &vod,
            OrderType::Market,
            dec!(1.3),
            &none,
        ));
        assert!(
            paper.currency_conflict(&changed).unwrap().is_some(),
            "still blocked"
        );
        paper.accept_unit(&changed).unwrap();
        assert_eq!(paper.currency_conflict(&changed).unwrap(), None);
        assert!(paper.currency_conflict(&vod).unwrap().is_some());
    }
}

struct OldAccount(PathBuf);

impl OldAccount {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-format5-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Connection::open(dir.join("paper.db"))
            .unwrap()
            .execute_batch(include_str!("fixtures/paper_format_5.sql"))
            .unwrap();
        Self(dir)
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.0.join("paper.db")).unwrap()
    }
}

impl Drop for OldAccount {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn an_account_from_before_keeps_its_holdings_and_books_no_loss_of_99_percent() {
    let old = OldAccount::new("keeps");
    let path = old.0.join("paper.db");
    let format = || -> i64 {
        let db = Connection::open(&path).unwrap();
        db.query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    };
    // Looking alone does not change the file.
    let look = PaperBackplane::open_read_only(&path);
    assert!(matches!(
        look.err(),
        Some(EngineError::OlderPaperLedger { found: 5, .. })
    ));
    assert_eq!(format(), 5);
    let pence = share("VOD.L", "GBp");
    let mut paper = old.open();
    // A program that would book pence as pounds cannot open it any more.
    assert_eq!(format(), 7);
    assert_eq!(paper.saved_unit(&pence).unwrap(), None);
    assert_eq!(paper.positions().unwrap().len(), 2);
    assert_eq!(paper.open_orders().unwrap().len(), 1);
    // 100 VOD.L were booked at 126.7 pounds. Today's 1.267 pounds is the same price.
    let why = paper.currency_conflict(&pence).unwrap().unwrap();
    assert!(
        why.contains("100 times") && why.contains("sell VOD.L 100"),
        "{why}"
    );
    let none = BTreeMap::new();
    let sold = send(
        &mut paper,
        ("n", Side::Sell, 100),
        &pence,
        OrderType::Market,
        dec!(1.267),
        &none,
    );
    assert!(
        matches!(sold, Err(EngineError::CurrencyChanged(_))),
        "{sold:?}"
    );
    let now_ns = WallClock::new().now_ns();
    let met = paper.on_market(&tick(&pence, dec!(1.267)), &LIMITS, &none, now_ns);
    assert!(
        met.unwrap().is_empty(),
        "the order at 120 must not fill at 1.267"
    );
    let marks = BTreeMap::from([(pence.clone(), px(dec!(1.267)))]);
    paper.look_at(&none).unwrap();
    let equity = paper.ledger().equity(Currency::GBP, &none);
    assert!(
        equity.is_err() || equity.unwrap() > dec!(90000),
        "{marks:?}"
    );

    // The user closes it at a price in the unit it was booked in.
    let vod: InstrumentId = "VOD.L".parse().unwrap();
    paper.cancel_order("cli-3").unwrap();
    let at = OrderType::Limit {
        price: px(dec!(126.7)),
    };
    let fill = filled(send(
        &mut paper,
        ("own", Side::Sell, 100),
        &vod,
        at,
        dec!(126.7),
        &none,
    ));
    assert_eq!(fill.fill_price, px(dec!(126.7)));
    let cash = paper.ledger().cash_balance(Currency::GBP).amount;
    assert!((dec!(99900)..=dec!(100000)).contains(&cash), "{cash}");
    // From here on it is booked in pounds, also after the file is opened again.
    filled(send(
        &mut paper,
        ("new", Side::Buy, 100),
        &pence,
        OrderType::Market,
        dec!(1.267),
        &none,
    ));
    drop(paper);
    let paper = old.open();
    assert_eq!(paper.saved_unit(&pence).unwrap(), pence.unit());
    assert_eq!(paper.currency_conflict(&pence).unwrap(), None);
    let held = paper.positions().unwrap();
    let vod = held.iter().find(|p| p.instrument == pence).unwrap();
    assert_eq!(vod.avg_unit_cost().unwrap(), dec!(1.268267));
    let shares = held
        .iter()
        .find(|p| p.instrument.symbol() == "AAPL")
        .unwrap();
    assert_eq!(shares.net_qty(), dec!(5));
}

#[test]
fn a_buy_in_pence_is_cut_to_the_pounds_there_are() {
    let wide = RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(1000),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };
    let mut paper = account();
    // Dollars do not pay for a share in pounds.
    let dollars = Money::new(dec!(500000), Currency::USD);
    paper.deposit(dollars).unwrap();
    let (vod, none) = (share("VOD.L", "GBp"), BTreeMap::new());
    let intent = OrderIntent::Submit {
        client_order_id: "all".into(),
        instrument: vod.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(90000)),
        order_type: OrderType::Market,
        tif: TimeInForce::Gtc,
    };
    let costs = CostModel::for_instrument(&vod);
    let decided_ns = WallClock::new().now_ns() - 1_000_000_000;
    // 90,000 at 100 pence would fit. The next price is 126.7 pence.
    let sent = paper.submit_for_next_price(
        &intent,
        px(dec!(1)),
        Currency::GBP,
        &costs,
        &wide,
        &none,
        decided_ns,
    );
    assert!(
        matches!(sent, Ok(ExecutionEvent::Accepted { .. })),
        "{sent:?}"
    );
    let now_ns = WallClock::new().now_ns();
    let events = paper
        .on_market(&tick(&vod, dec!(1.267)), &wide, &none, now_ns)
        .unwrap();
    let [ExecutionEvent::Filled(fill), rest @ ..] = &events[..] else {
        panic!("{events:?}");
    };
    assert!(!rest.is_empty(), "the rest of the order is refused");
    // One more share, with 0.1% slippage, 0.25% charges and 0.5% stamp duty, would cost more than 100,000 pounds.
    assert_eq!(fill.fill_qty.as_decimal(), dec!(78260));
    let ledger = paper.ledger();
    assert_eq!(ledger.cash_balance(Currency::GBP).amount, dec!(1.01458));
    assert_eq!(ledger.cash_balance(Currency::USD), dollars);
}

#[test]
fn another_unit_is_not_accepted_for_a_share_that_another_program_just_bought() {
    let old = OldAccount::new("accept");
    let (pence, pounds) = (share("BP.L", "GBp"), share("BP.L", "GBP"));
    let none = BTreeMap::new();
    let open = || PaperBackplane::open(&old.0.join("new.db")).unwrap();
    let (mut here, mut there) = (open(), open());
    there
        .deposit(Money::new(dec!(100000), Currency::GBP))
        .unwrap();
    filled(send(
        &mut there,
        ("theirs", Side::Buy, 100),
        &pence,
        OrderType::Market,
        dec!(5.6),
        &none,
    ));
    // `here` was opened before that and does not know of it yet.
    let accepted = here.accept_unit(&pounds);
    assert!(
        matches!(accepted, Err(EngineError::CurrencyChanged(_))),
        "{accepted:?}"
    );
    assert_eq!(here.saved_unit(&pence).unwrap(), pence.unit());
    // Sold again, it is accepted, however old the state in memory is.
    filled(send(
        &mut there,
        ("sold", Side::Sell, 100),
        &pence,
        OrderType::Market,
        dec!(5.6),
        &none,
    ));
    here.accept_unit(&pounds).unwrap();
    assert_eq!(there.saved_unit(&pence).unwrap(), pounds.unit());
}

#[test]
fn a_strategy_broker_shows_no_order_a_price_in_another_unit() {
    let old = OldAccount::new("broker");
    let mut paper = old.open();
    let held = paper.positions().unwrap();
    // 100 are held at 126.7, and an order to buy at 120 waits.
    let mut broker = PaperBroker::new(&mut paper, LIMITS, Currency::USD);
    let now_ns = WallClock::new().now_ns();
    let event = tick(&share("VOD.L", "GBp"), dec!(1.267));
    assert_eq!(broker.on_market(&event, now_ns).unwrap(), []);
    assert!(broker.last_prices().is_empty(), "nor does it value them");
    assert_eq!(paper.positions().unwrap(), held);
    assert_eq!(paper.open_orders().unwrap().len(), 1);
}

#[test]
fn a_share_that_is_no_longer_held_is_sized_in_what_it_is_quoted_in_now() {
    let mut paper = account();
    let (pounds, dollars) = (share("CSPX.L", "GBP"), share("CSPX.L", "USD"));
    let none = BTreeMap::new();
    let typed: InstrumentId = "CSPX.L".parse().unwrap();
    let clock = WallClock::new();
    let currency_of = |paper: &PaperBackplane, prices: &BTreeMap<_, _>| {
        StrategyContext::new(&clock, paper.ledger(), prices).currency_of(&typed)
    };
    let market = OrderType::Market;
    let buy = ("a", Side::Buy, 10);
    filled(send(&mut paper, buy, &pounds, market, dec!(600), &none));
    let prices = BTreeMap::from([(dollars.clone(), px(dec!(790)))]);
    assert_eq!(currency_of(&paper, &prices), Currency::GBP, "still held");
    let sell = ("b", Side::Sell, 10);
    filled(send(&mut paper, sell, &pounds, market, dec!(600), &none));
    paper.accept_unit(&dollars).unwrap();
    assert_eq!(currency_of(&paper, &prices), Currency::USD);
    // Without a price that names one, what it was booked in is the best guess.
    let more = Money::new(dec!(1), Currency::USD);
    paper.deposit(more).unwrap();
    assert_eq!(currency_of(&paper, &none), Currency::GBP);
}

#[test]
fn the_newest_price_says_what_a_share_is_quoted_in() {
    let terms = OrderTerms::PerInstrument {
        fallback: Currency::USD,
    };
    let ledger = PortfolioLedger::new();
    let mut sim = SimBroker::new(ledger, LIMITS, terms, FillTiming::NextOpen, false).unwrap();
    let clock = WallClock::new();
    for (code, currency) in [("GBP", Currency::GBP), ("USD", Currency::USD)] {
        let event = tick(&share("CSPX.L", code), dec!(700));
        sim.on_market(&event, clock.now_ns());
        let ctx = StrategyContext::new(&clock, Broker::ledger(&sim), sim.last_prices());
        assert_eq!(ctx.currency_of(&"CSPX.L".parse().unwrap()), currency);
    }
}

/// `currency = "GBX"` was once taken for a currency of its own.
#[test]
fn an_account_with_cash_in_pence_from_before_still_opens() {
    let old = OldAccount::new("gbx");
    let db = Connection::open(old.0.join("paper.db")).unwrap();
    db.execute("INSERT INTO cash VALUES ('GBX:2', '100000')", [])
        .unwrap();
    drop(db);
    assert_eq!(old.open().cash_balances().unwrap().len(), 3);
}
