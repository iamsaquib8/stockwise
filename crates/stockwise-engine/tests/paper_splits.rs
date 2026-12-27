//! Splits, bonus issues and reverse splits of shares that are held or ordered on paper.

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use stockwise_engine::{
    BookedSplit, CostModel, EngineError, PaperBackplane, PriceList, QuoteDate, SplitOutcome,
    StartPrice,
};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Price, Qty, RiskLimits, SessionState, Side, Split, SplitRatio, Tick, TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Friday 18 December 2026, 15:00 UTC, on which everything is bought.
const FRIDAY: i64 = 20_805 * DAY_NS + 15 * 3_600 * 1_000_000_000;
/// The open of the next session, from which on the new shares trade.
const MONDAY: i64 = FRIDAY + 3 * DAY_NS;

struct Account(PathBuf);

impl Account {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-splits-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.path()).unwrap()
    }

    /// Everything in the file but when a share was last looked at.
    fn content(&self) -> Vec<String> {
        let db = Connection::open(self.path()).unwrap();
        let mut all = Vec::new();
        for table in [
            "cash",
            "orders",
            "fills",
            "last_prices",
            "day_start",
            "splits",
        ] {
            let mut rows = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = rows.column_count();
            let found = rows.query_map([], |row| {
                let cells = (0..columns).map(|n| format!("{:?}", row.get_ref(n).unwrap()));
                Ok(format!("{table} {}", cells.collect::<Vec<_>>().join("|")))
            });
            all.extend(found.unwrap().map(Result::unwrap));
        }
        all
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn inst(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn px(price: Decimal) -> Price {
    Price::try_new(price).unwrap()
}

fn risk() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    }
}

fn currency(symbol: &str) -> Currency {
    inst(symbol).infer_currency(Currency::USD)
}

fn fund(paper: &mut PaperBackplane, symbol: &str) {
    let cash = Money::new(dec!(100000), currency(symbol));
    paper.deposit(cash).unwrap();
}

/// 100 for everything held.
fn marks(paper: &PaperBackplane) -> BTreeMap<InstrumentId, Price> {
    let held = paper.positions().unwrap().into_iter();
    held.map(|p| (p.instrument, px(dec!(100)))).collect()
}

/// Place an order that waits for a price from `at_ns` on, without costs.
fn place(
    paper: &mut PaperBackplane,
    symbol: &str,
    (id, side, qty, limit): (&str, Side, Decimal, Option<Decimal>),
    price: Decimal,
    at_ns: i64,
) {
    let order = OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(symbol),
        side,
        qty: Qty::new(qty),
        order_type: limit.map_or(OrderType::Market, |p| OrderType::Limit { price: px(p) }),
        tif: TimeInForce::Gtc,
    };
    let (free, marks) = (CostModel::none(), marks(paper));
    let ccy = currency(symbol);
    let event = paper
        .submit_for_next_price(&order, px(price), ccy, &free, &risk(), &marks, at_ns)
        .unwrap();
    assert!(
        matches!(event, ExecutionEvent::Accepted { .. }),
        "{event:?}"
    );
}

fn quote(paper: &mut PaperBackplane, symbol: &str, price: Decimal, ts_ns: i64) -> usize {
    let tick = Tick {
        instrument: inst(symbol),
        ts_ns,
        last: px(price),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    };
    let marks = marks(paper);
    paper.set_quote_dates(&BTreeMap::from([(
        inst(symbol),
        QuoteDate::of(&tick, None, ts_ns),
    )]));
    let event = MarketEvent::Tick(tick);
    paper
        .on_market(&event, &risk(), &marks, ts_ns)
        .unwrap()
        .len()
}

fn buy(paper: &mut PaperBackplane, symbol: &str, id: &str, qty: Decimal, price: Decimal, ts: i64) {
    place(paper, symbol, (id, Side::Buy, qty, None), price, ts);
    assert_eq!(quote(paper, symbol, price, ts), 1);
}

fn split(symbol: &str, new: i64, old: i64) -> Split {
    Split {
        instrument: inst(symbol),
        ex_ns: MONDAY,
        ratio: SplitRatio::try_new(new.into(), old.into()),
    }
}

fn booked(outcome: SplitOutcome) -> BookedSplit {
    match outcome {
        SplitOutcome::Booked(booked) => booked,
        other => panic!("{other:?}"),
    }
}

/// Quantity, average cost and cash.
fn holding(paper: &PaperBackplane, symbol: &str) -> (Decimal, Decimal, Decimal) {
    let held = paper.ledger().position(&inst(symbol)).unwrap();
    let cash = paper.ledger().cash_balance(currency(symbol)).amount;
    (held.net_qty(), held.avg_unit_cost().unwrap(), cash)
}

#[test]
fn a_holding_keeps_its_cost_and_is_corrected_once() {
    // A split, a bonus issue of one for one, a reverse split and a bonus of one for two, in the
    // United States and in India.
    for (n, (new, old, qty, cost)) in [
        (10, 1, dec!(100), dec!(80)),
        (2, 1, dec!(20), dec!(400)),
        (1, 5, dec!(2), dec!(4000)),
        (3, 2, dec!(15), dec!(533.33333333)),
    ]
    .into_iter()
    .enumerate()
    {
        for symbol in ["AAPL", "NSE:RELIANCE"] {
            let account = Account::new(&format!("once-{n}-{}", inst(symbol).symbol()));
            let mut paper = account.open();
            fund(&mut paper, symbol);
            buy(&mut paper, symbol, "a", dec!(5), dec!(700), FRIDAY);
            buy(&mut paper, symbol, "b", dec!(5), dec!(900), FRIDAY + 1);
            let (_, _, cash) = holding(&paper, symbol);
            assert_eq!(cash, dec!(92000));

            let event = split(symbol, new, old);
            booked(paper.book_split(&event, MONDAY + 1).unwrap());
            let after = holding(&paper, symbol);
            assert_eq!((after.0, after.1.round_dp(8), after.2), (qty, cost, cash));
            assert_eq!((after.0 * after.1).round_dp(12), dec!(8000), "{new}:{old}");

            // Not again: at once, after a restart, or when the venue moves the date a little.
            let moved = Split {
                ex_ns: MONDAY + DAY_NS,
                ..event.clone()
            };
            let content = account.content();
            for restart in [false, true] {
                if restart {
                    paper = account.open();
                }
                for again in [&event, &moved] {
                    let outcome = paper.book_split(again, MONDAY + 2 * DAY_NS).unwrap();
                    assert!(matches!(outcome, SplitOutcome::Nothing), "{outcome:?}");
                    assert_eq!(holding(&paper, symbol), after);
                }
            }
            assert_eq!(account.content(), content);
        }
    }
}

#[test]
fn a_split_is_no_loss_of_today_and_a_sale_of_all_leaves_nothing() {
    let account = Account::new("loss");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(10), dec!(1000), FRIDAY);
    // The last price before the split is that of Friday's close.
    quote(
        &mut paper,
        "AAPL",
        dec!(1000),
        FRIDAY + 6 * 3_600_000_000_000,
    );
    booked(paper.book_split(&split("AAPL", 10, 1), MONDAY + 1).unwrap());
    quote(&mut paper, "AAPL", dec!(99), MONDAY + 1);
    let price = |_: &InstrumentId| Some(px(dec!(99)));
    let (today, _) = paper.ledger().today_pnl(Currency::USD, price).unwrap();
    assert_eq!(today, dec!(-100));
    // A limit of 500 lets another buy through, which a loss of 9,010 would not.
    let another = OrderIntent::Submit {
        client_order_id: "b".into(),
        instrument: inst("AAPL"),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Gtc,
    };
    let tight = RiskLimits {
        max_daily_loss: dec!(500),
        ..risk()
    };
    let (free, usd, none) = (CostModel::none(), Currency::USD, BTreeMap::new());
    let sent = paper.submit_for_next_price(
        &another,
        px(dec!(99)),
        usd,
        &free,
        &tight,
        &none,
        MONDAY + 2,
    );
    assert!(
        matches!(sent, Ok(ExecutionEvent::Accepted { .. })),
        "{sent:?}"
    );
    assert_eq!(quote(&mut paper, "AAPL", dec!(99), MONDAY + 3), 1);

    place(
        &mut paper,
        "AAPL",
        ("c", Side::Sell, dec!(101), None),
        dec!(99),
        MONDAY + 4,
    );
    assert_eq!(quote(&mut paper, "AAPL", dec!(99), MONDAY + 5), 1);
    for paper in [&paper, &account.open()] {
        assert!(paper.positions().unwrap().is_empty());
        assert_eq!(
            paper.ledger().cash_balance(Currency::USD).amount,
            dec!(99900)
        );
    }
}

#[test]
fn only_what_was_held_before_the_split_is_corrected() {
    let account = Account::new("later-fills");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    // Three thirds that do not divide evenly, sold again before the split, leave nothing behind.
    for (n, side, qty) in [
        (0, Side::Buy, dec!(1)),
        (1, Side::Buy, dec!(1)),
        (2, Side::Sell, dec!(2)),
    ] {
        let id = format!("early-{n}");
        place(
            &mut paper,
            "AAPL",
            (&id, side, qty, None),
            dec!(900),
            FRIDAY - 10 + n,
        );
        quote(&mut paper, "AAPL", dec!(900), FRIDAY - 10 + n);
    }
    buy(&mut paper, "AAPL", "a", dec!(6), dec!(900), FRIDAY);
    // Bought and sold at the new price before anybody noticed.
    buy(&mut paper, "AAPL", "b", dec!(9), dec!(1350), MONDAY + 1);
    place(
        &mut paper,
        "AAPL",
        ("c", Side::Sell, dec!(1), None),
        dec!(1350),
        MONDAY + 2,
    );
    quote(&mut paper, "AAPL", dec!(1350), MONDAY + 2);

    booked(paper.book_split(&split("AAPL", 2, 3), MONDAY + 3).unwrap());
    // 6 at 900 became 4 at 1350, then 9 more came and 1 went.
    let (qty, cost, _) = holding(&paper, "AAPL");
    assert_eq!((qty, cost), (dec!(12), dec!(1350)));

    // Nothing was held or ordered of this one before its split.
    buy(&mut paper, "MSFT", "m", dec!(1), dec!(100), MONDAY + 4);
    let outcome = paper.book_split(&split("MSFT", 2, 1), MONDAY + 5).unwrap();
    assert!(matches!(outcome, SplitOutcome::Nothing), "{outcome:?}");
    assert_eq!(holding(&paper, "MSFT").0, dec!(1));
}

#[test]
fn a_short_position_is_corrected_too() {
    let account = Account::new("short");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    place(
        &mut paper,
        "AAPL",
        ("s", Side::Sell, dec!(8), None),
        dec!(100),
        FRIDAY,
    );
    quote(&mut paper, "AAPL", dec!(100), FRIDAY);
    booked(paper.book_split(&split("AAPL", 1, 8), MONDAY + 1).unwrap());
    assert_eq!(holding(&paper, "AAPL"), (dec!(-1), dec!(800), dec!(100800)));
}

#[test]
fn waiting_orders_are_corrected_or_cancelled_and_named() {
    for (symbol, name) in [("AAPL", "AAPL"), ("NSE:RELIANCE", "RELIANCE")] {
        let account = Account::new(&format!("orders-{name}"));
        let mut paper = account.open();
        fund(&mut paper, symbol);
        buy(&mut paper, symbol, "a", dec!(3), dec!(100), FRIDAY);
        for (id, side, qty, limit) in [
            ("even", Side::Buy, dec!(4), Some(dec!(90))),
            ("odd", Side::Buy, dec!(5), Some(dec!(80))),
            ("exit", Side::Sell, dec!(3), Some(dec!(150))),
        ] {
            place(
                &mut paper,
                symbol,
                (id, side, qty, limit),
                dec!(100),
                FRIDAY + 2,
            );
        }
        // Sent when the new shares traded already.
        place(
            &mut paper,
            symbol,
            ("new", Side::Buy, dec!(5), Some(dec!(170))),
            dec!(200),
            MONDAY + 1,
        );

        let report = booked(paper.book_split(&split(symbol, 1, 2), MONDAY + 2).unwrap());
        let open = paper.open_orders().unwrap();
        let open: Vec<_> = open
            .iter()
            .map(|o| (o.client_order_id.as_str(), o.qty.as_decimal(), o.order_type))
            .collect();
        let limit = |p| OrderType::Limit { price: px(p) };
        assert_eq!(
            open,
            [
                ("even", dec!(2), limit(dec!(180))),
                // All of what is held, a fraction included, can still be sold.
                ("exit", dec!(1.5), limit(dec!(300))),
                ("new", dec!(5), limit(dec!(170))),
            ]
        );
        let text = report.to_string();
        for part in [
            name,
            "1 for 2",
            "even",
            "exit",
            "odd",
            "cancelled",
            "180",
            "300",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("order new"), "{text}");
        let again = paper.book_split(&split(symbol, 1, 2), MONDAY + 3).unwrap();
        assert!(matches!(again, SplitOutcome::Nothing));
        assert_eq!(paper.open_orders().unwrap().len(), 3);

        // 200 is a price of a new share, far above the old limit of 90 and that of the exit.
        assert_eq!(quote(&mut paper, symbol, dec!(200), MONDAY + 4), 0);
        assert_eq!(quote(&mut paper, symbol, dec!(300), MONDAY + 5), 1);
        assert!(paper.positions().unwrap().is_empty());
    }
}

#[test]
fn a_corrected_order_keeps_the_charges_it_was_placed_with() {
    let account = Account::new("charges");
    let mut paper = account.open();
    let (symbol, inr) = ("RELIANCE.NS", Currency::INR);
    fund(&mut paper, symbol);
    let order = OrderIntent::Submit {
        client_order_id: "w".into(),
        instrument: inst(symbol),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Limit {
            price: px(dec!(90)),
        },
        tif: TimeInForce::Gtc,
    };
    let (costs, none) = (
        PriceList::Zerodha.for_instrument(&inst(symbol)),
        BTreeMap::new(),
    );
    paper
        .submit_for_next_price(&order, px(dec!(100)), inr, &costs, &risk(), &none, FRIDAY)
        .unwrap();
    booked(paper.book_split(&split(symbol, 5, 1), MONDAY + 1).unwrap());
    assert_eq!(quote(&mut paper, symbol, dec!(18), MONDAY + 2), 1);
    let fills = paper.recent_fills(9).unwrap();
    assert_eq!(fills[0].fill_qty.as_decimal(), dec!(50));
    // Of 900 at Zerodha: no brokerage, STT 0.9, exchange 0.02763, SEBI 0.0009, GST, stamp 0.135.
    assert_eq!(fills[0].fee, Money::new(dec!(1.07), inr));
}

/// A price from before the split may be one of an old share.
#[test]
fn a_corrected_order_does_not_fill_on_a_price_from_before_the_split() {
    let account = Account::new("old-price");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(1), dec!(100), FRIDAY);
    let exit = ("exit", Side::Sell, dec!(1), Some(dec!(150)));
    place(&mut paper, "AAPL", exit, dec!(100), FRIDAY + 1);
    booked(paper.book_split(&split("AAPL", 10, 1), MONDAY + 1).unwrap());
    // 100 is above the new limit of 15, and was not above the old one.
    assert_eq!(quote(&mut paper, "AAPL", dec!(100), MONDAY - 1), 0);
    assert_eq!(quote(&mut paper, "AAPL", dec!(15), MONDAY + 2), 1);
}

#[test]
fn without_a_clear_ratio_nothing_changes() {
    let account = Account::new("unclear");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(10), dec!(100), FRIDAY);
    let waits = ("w", Side::Buy, dec!(1), Some(dec!(90)));
    place(&mut paper, "AAPL", waits, dec!(100), FRIDAY + 1);
    let refused = |paper: &mut PaperBackplane, event: &Split| {
        // Only from when on the waiting order sees prices may change.
        let content = || {
            let all = account.content().into_iter();
            all.filter(|row| !row.starts_with("orders"))
                .collect::<Vec<_>>()
        };
        let before = (
            content(),
            holding(paper, "AAPL"),
            paper.open_orders().unwrap(),
        );
        let outcome = paper.book_split(event, MONDAY + 1).unwrap();
        let SplitOutcome::Unclear(why) = outcome else {
            panic!("{outcome:?}");
        };
        let after = (
            content(),
            holding(paper, "AAPL"),
            paper.open_orders().unwrap(),
        );
        assert_eq!(after, before);
        assert!(
            why.contains("AAPL") && why.contains("nothing was changed"),
            "{why}"
        );
    };
    refused(&mut paper, &split("AAPL", 1281, 1000));
    // The venue restated Friday's prices for it, so they do not reach the buy at 90. Monday's do.
    assert_eq!(quote(&mut paper, "AAPL", dec!(78), FRIDAY + 2), 0);
    // Booked as 2 for 1, and now the venue says 4 for 1.
    booked(paper.book_split(&split("AAPL", 2, 1), MONDAY + 1).unwrap());
    refused(&mut paper, &split("AAPL", 4, 1));
    // Not before it takes effect.
    let next = Split {
        ex_ns: MONDAY + 40 * DAY_NS,
        ..split("AAPL", 4, 1)
    };
    let outcome = paper.book_split(&next, MONDAY + 2).unwrap();
    assert!(matches!(outcome, SplitOutcome::Nothing), "{outcome:?}");
    // The next one counts from the quantity after the first.
    booked(paper.book_split(&next, next.ex_ns + 1).unwrap());
    assert_eq!(holding(&account.open(), "AAPL").0, dec!(80));
}

#[test]
fn two_programs_correct_a_split_once() {
    let account = Account::new("race");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(10), dec!(100), FRIDAY);
    let done: usize = std::thread::scope(|s| {
        let tries: Vec<_> = (0..6)
            .map(|_| {
                s.spawn(|| {
                    let outcome = account.open().book_split(&split("AAPL", 10, 1), MONDAY + 1);
                    usize::from(matches!(outcome, Ok(SplitOutcome::Booked(_))))
                })
            })
            .collect();
        tries.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert_eq!(done, 1);
    assert_eq!(holding(&account.open(), "AAPL").0, dec!(100));
}

/// Splits are looked for from the purchase or the order on, and not again within a quarter of an hour:
/// sessions open on one.
#[test]
fn each_share_is_looked_up_once_in_a_quarter_of_an_hour() {
    let account = Account::new("checks");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(1), dec!(100), FRIDAY);
    buy(&mut paper, "BTC-USD", "coin", dec!(1), dec!(100), FRIDAY);
    place(
        &mut paper,
        "MSFT",
        ("m", Side::Buy, dec!(1), Some(dec!(9))),
        dec!(10),
        FRIDAY + 5,
    );
    let due = |paper: &PaperBackplane, now_ns| -> Vec<_> {
        let checks = paper.split_checks(now_ns).unwrap();
        checks
            .into_iter()
            .map(|c| (c.instrument.symbol().to_string(), c.since_ns))
            .collect()
    };
    // The one with a waiting order first.
    let both = [
        ("MSFT".to_string(), FRIDAY + 5),
        ("AAPL".to_string(), FRIDAY),
    ];
    assert_eq!(due(&paper, MONDAY - 1), both);
    paper.note_split_check(&inst("AAPL"), MONDAY - 1).unwrap();
    assert_eq!(due(&paper, MONDAY - 1), both[..1]);
    // 15:00 has come.
    assert_eq!(due(&account.open(), MONDAY + 1), both);
}

/// The tables that version 7 added, taken out again.
#[test]
fn an_account_of_format_6_keeps_everything_and_an_old_split_is_corrected_then() {
    let account = Account::new("format-6");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(10), dec!(100), FRIDAY);
    let waits = ("w", Side::Buy, dec!(1), Some(dec!(40)));
    place(&mut paper, "AAPL", waits, dec!(100), FRIDAY + 1);
    // Bought after the split, when the program did not know of it.
    buy(&mut paper, "AAPL", "b", dec!(5), dec!(50), MONDAY + 1);
    let before = holding(&paper, "AAPL");
    drop(paper);
    let content = account.content();
    let raw = Connection::open(account.path()).unwrap();
    raw.execute_batch(
        "DROP TABLE splits; DROP TABLE split_checks; DROP TABLE split_notes; PRAGMA user_version = 6;",
    )
    .unwrap();
    drop(raw);
    assert!(PaperBackplane::open_read_only(&account.path()).is_err());

    let mut paper = account.open();
    assert_eq!(holding(&paper, "AAPL"), before);
    assert_eq!(account.content(), content);
    booked(paper.book_split(&split("AAPL", 2, 1), MONDAY + 2).unwrap());
    // 20 at 50 and 5 at 50.
    let (qty, cost, cash) = holding(&account.open(), "AAPL");
    assert_eq!((qty, cost, cash), (dec!(25), dec!(50), before.2));
    // A look without writing sees the same.
    let look = PaperBackplane::open_read_only(&account.path())
        .unwrap()
        .unwrap();
    assert_eq!(holding(&look, "AAPL"), (qty, cost, cash));
    // What was traded stays on record as it was.
    let first = paper.recent_fills(9).unwrap().pop().unwrap();
    assert_eq!(
        (first.fill_qty.as_decimal(), first.fill_price),
        (dec!(10), px(dec!(100)))
    );
}

/// A fill can be stored after a later one, when an order meets prices that nobody watched.
#[test]
fn a_fill_from_before_the_split_counts_as_such_wherever_it_is_stored() {
    let account = Account::new("late-fill");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    buy(&mut paper, "AAPL", "a", dec!(10), dec!(100), FRIDAY);
    buy(&mut paper, "AAPL", "b", dec!(5), dec!(50), MONDAY + 1);
    buy(&mut paper, "AAPL", "late", dec!(2), dec!(100), FRIDAY + 2);
    booked(paper.book_split(&split("AAPL", 2, 1), MONDAY + 2).unwrap());
    // Ten and two old shares, and five new ones.
    assert_eq!(holding(&paper, "AAPL").0, dec!(29));
    // One stored after the correction is in new shares, whatever its date.
    buy(&mut paper, "AAPL", "later", dec!(1), dec!(50), FRIDAY + 3);
    assert_eq!(holding(&account.open(), "AAPL").0, dec!(30));
}

/// `run --once` goes by the time at which an order was placed to see which day it belongs to.
#[test]
fn hiding_old_prices_does_not_change_when_an_order_was_placed() {
    let account = Account::new("placed");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    let order = ("waits", Side::Buy, dec!(1), None);
    place(&mut paper, "AAPL", order, dec!(100), FRIDAY);
    paper.hide_prices_before(&inst("AAPL"), MONDAY).unwrap();
    // The prices are hidden ...
    assert_eq!(quote(&mut paper, "AAPL", dec!(100), FRIDAY + 1), 0);
    // ... and the order is still one of Friday.
    let placed = paper.orders_after(FRIDAY - 1).unwrap();
    assert_eq!(placed, [("waits".to_string(), inst("AAPL"), FRIDAY)]);
    assert_eq!(quote(&mut paper, "AAPL", dec!(100), MONDAY), 1);
}

/// "Sell 10" was meant for ten old shares. Another program corrects the account to 2 before it is placed.
#[test]
fn an_order_for_old_shares_is_refused_when_another_program_has_booked_the_split() {
    let file = Account::new("meanwhile");
    let mut ours = file.open();
    fund(&mut ours, "AAPL");
    let buy = ("buy", Side::Buy, dec!(10), None);
    place(&mut ours, "AAPL", buy, dec!(100), FRIDAY);
    assert_eq!(quote(&mut ours, "AAPL", dec!(100), FRIDAY + 1), 1);
    let aapl = inst("AAPL");
    let known = ours.last_split(&aapl).unwrap();
    assert_eq!(known, None);

    let split = Split {
        instrument: aapl.clone(),
        ex_ns: MONDAY,
        ratio: SplitRatio::try_new(dec!(1), dec!(5)),
    };
    file.open().book_split(&split, MONDAY + 1).unwrap();

    // The quote that comes with the order is from after the split.
    ours.set_quote_time(aapl.clone(), MONDAY + 1);
    let mut sell = |id: &str, qty: Decimal, known| {
        let order = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        ours.expect_split(&aapl, known);
        let (free, none) = (CostModel::none(), BTreeMap::new());
        let price = px(dec!(500));
        let event =
            ours.execute_order_with_marks(&order, price, Currency::USD, &free, &risk(), &none);
        let held = ours.ledger().position(&aapl).map(|p| p.net_qty());
        (event.unwrap(), held.unwrap_or_default())
    };
    let (event, held) = sell("old", dec!(10), known);
    let ExecutionEvent::Rejected { reason, .. } = event else {
        panic!("{event:?}");
    };
    assert!(
        reason.contains("split 1 for 5") && reason.contains("you hold 2"),
        "{reason}"
    );
    assert_eq!(held, dec!(2));
    // Sent again by somebody who knows of it.
    let (event, _) = sell("new", dec!(2), Some((MONDAY, split.ratio.unwrap())));
    assert!(
        !matches!(event, ExecutionEvent::Rejected { .. }),
        "{event:?}"
    );
}

/// A caller can still hand in what a share was worth when the day began, per old share: it read that
/// before the split.
#[test]
fn a_start_of_the_day_from_before_a_split_counts_no_more() {
    const CLOSE: i64 = FRIDAY + 6 * 3_600_000_000_000;
    for (new, old, now, lost) in [
        // Friday's 1,000 are 100 now, and nothing was lost.
        (10, 1, dec!(100), dec!(0)),
        // Friday's 1,000 are 10,000 now, so 7,000 is a loss and no gain.
        (1, 10, dec!(7000), dec!(-3000)),
    ] {
        let account = Account::new(&format!("old-start-{new}"));
        let mut paper = account.open();
        fund(&mut paper, "AAPL");
        buy(&mut paper, "AAPL", "a", dec!(10), dec!(1000), FRIDAY);
        quote(&mut paper, "AAPL", dec!(1000), CLOSE);
        let given = |made_ns, price| QuoteDate {
            ts_ns: Some(made_ns),
            start: Some(StartPrice {
                price: px(price),
                day: MONDAY.div_euclid(DAY_NS),
                made_ns,
            }),
        };
        // Any price brings the account to now.
        let today = |paper: &mut PaperBackplane, at_ns| {
            let tick = Tick {
                instrument: inst("MSFT"),
                ts_ns: at_ns,
                last: px(dec!(50)),
                size: Qty::new(dec!(1)),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            };
            let marks = BTreeMap::from([(inst("AAPL"), px(now))]);
            paper
                .on_market(&MarketEvent::Tick(tick), &risk(), &marks, at_ns)
                .unwrap();
            let price = |_: &InstrumentId| Some(px(now));
            paper.ledger().today_pnl(Currency::USD, price).unwrap().0
        };
        let before = BTreeMap::from([(inst("AAPL"), given(CLOSE, dec!(1000)))]);
        paper.set_quote_dates(&before);
        let other = &mut account.open();
        other.set_quote_dates(&before);
        booked(
            paper
                .book_split(&split("AAPL", new, old), MONDAY + 1)
                .unwrap(),
        );
        // The one that booked it, one that hands in the same again, and one that knows nothing of it.
        assert_eq!(today(&mut paper, MONDAY + 2), lost);
        paper.set_quote_dates(&before);
        for paper in [&mut paper, &mut *other] {
            assert_eq!(today(paper, MONDAY + 3), lost);
            assert!(paper.needs_quote_date(&inst("AAPL")).unwrap());
        }
        // What was read since then counts.
        for paper in [&mut paper, other] {
            paper.set_quote_date(inst("AAPL"), given(MONDAY + 1, now + dec!(1)));
            assert!(!paper.needs_quote_date(&inst("AAPL")).unwrap());
            let held = dec!(10) * Decimal::from(new) / Decimal::from(old);
            assert_eq!(today(paper, MONDAY + 4), -held);
        }
    }
}

/// 10 AAPL bought at 1,000 and a buy of MSFT that waits. A price that belongs to another number of AAPL than are
/// held would be a loss or a gain that never happened, and end the buy or hide what was lost.
#[test]
fn a_price_of_other_shares_than_are_held_values_nothing() {
    let tight = RiskLimits {
        max_daily_loss: dec!(5000),
        ..risk()
    };
    let waits = |tag: &str| {
        let account = Account::new(&format!("other-shares-{tag}"));
        let mut paper = account.open();
        fund(&mut paper, "AAPL");
        buy(&mut paper, "AAPL", "a", dec!(10), dec!(1000), FRIDAY);
        let order = ("waits", Side::Buy, dec!(1), Some(dec!(60)));
        place(&mut paper, "MSFT", order, dec!(70), FRIDAY + 1);
        (account, paper)
    };
    let meets = |paper: &mut PaperBackplane, aapl: Decimal, at_ns| {
        let tick = Tick {
            instrument: inst("MSFT"),
            ts_ns: at_ns,
            last: px(dec!(50)),
            size: Qty::new(dec!(10)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        let marks = BTreeMap::from([(inst("AAPL"), px(aapl))]);
        let events = paper.on_market(&MarketEvent::Tick(tick), &tight, &marks, at_ns);
        match &events.unwrap()[..] {
            [] => "waits",
            [ExecutionEvent::Filled(_)] => "filled",
            [ExecutionEvent::Cancelled { .. }] => "ended",
            other => panic!("{other:?}"),
        }
    };
    // Not known whether it was split: a price that fits counts, and so does any once there is an answer.
    let (_one, mut paper) = waits("unknown");
    paper.set_split_unknown(inst("AAPL"));
    assert_eq!(meets(&mut paper, dec!(100), MONDAY + 1), "waits");
    let (_two, mut paper) = waits("fits");
    paper.set_split_unknown(inst("AAPL"));
    assert_eq!(meets(&mut paper, dec!(900), MONDAY + 1), "filled");
    let (_three, mut paper) = waits("answered");
    paper.set_split_unknown(inst("AAPL"));
    paper.note_split_check(&inst("AAPL"), MONDAY + 1).unwrap();
    assert_eq!(meets(&mut paper, dec!(100), MONDAY + 2), "ended");

    // Its session opened after the look.
    let (_four, mut paper) = waits("opened");
    paper.set_looked_for_splits(MONDAY - 1);
    let date = QuoteDate {
        ts_ns: Some(MONDAY + 1),
        start: None,
    };
    paper.set_quote_date(inst("AAPL"), date);
    assert_eq!(meets(&mut paper, dec!(100), MONDAY + 2), "waits");

    // The account noted 1,000 long ago. What counts is the price from just before the doubt.
    for (before, want) in [(Some(px(dec!(2000))), "filled"), (None, "waits")] {
        let (_five, mut paper) = waits(&format!("long-ago-{want}"));
        paper.set_unknown_splits(BTreeMap::from([(inst("AAPL"), before)]));
        assert_eq!(meets(&mut paper, dec!(2100), MONDAY + 1), want);
    }

    // Another program booked the split, and this one still has the price of an old share. When it was made
    // settles that, however far the share has moved since the account noted its price.
    let made = |ts_ns| QuoteDate {
        ts_ns: Some(ts_ns),
        start: None,
    };
    for (new, old, before, now) in [
        (10, 1, dec!(1200), dec!(120)),
        (1, 10, dec!(1200), dec!(12000)),
        (2, 1, dec!(2000), dec!(1000)),
    ] {
        let (account, mut paper) = waits(&format!("made-{new}-{old}"));
        booked(
            account
                .open()
                .book_split(&split("AAPL", new, old), MONDAY + 1)
                .unwrap(),
        );
        paper.set_quote_date(inst("AAPL"), made(MONDAY - 1));
        assert_eq!(meets(&mut paper, before, MONDAY + 2), "waits");
        // Nor does an order in the share itself use it.
        let own = OrderIntent::Submit {
            client_order_id: "own".into(),
            instrument: inst("AAPL"),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let (free, usd, none) = (CostModel::none(), Currency::USD, BTreeMap::new());
        let sent = paper.execute_order_with_marks(&own, px(before), usd, &free, &tight, &none);
        let sent = format!("{sent:?}");
        assert!(sent.contains("from before its split"), "{sent}");
        paper.set_quote_time(inst("AAPL"), MONDAY + 1);
        assert_eq!(meets(&mut paper, now, MONDAY + 3), "filled");
    }
    // Without a time only its size tells.
    for (new, old, now) in [(10, 1, dec!(100)), (1, 10, dec!(10000))] {
        let (account, mut paper) = waits(&format!("booked-{new}"));
        paper.set_quote_dates(&BTreeMap::new());
        booked(
            account
                .open()
                .book_split(&split("AAPL", new, old), MONDAY + 1)
                .unwrap(),
        );
        assert_eq!(meets(&mut paper, dec!(1000), MONDAY + 2), "waits");
        assert_eq!(meets(&mut paper, now, MONDAY + 3), "filled");
    }
}

/// A holding is compared with the price of the last look, or with that of its last trade. A split restates both.
#[test]
fn without_an_answer_a_price_is_compared_with_the_last_one_known() {
    let account = Account::new("look-price");
    let mut paper = account.open();
    fund(&mut paper, "AAPL");
    // Bought by an order that waited, so no price was noted.
    buy(&mut paper, "AAPL", "b", dec!(2), dec!(1000), FRIDAY);
    let db = Connection::open(account.path()).unwrap();
    db.execute_batch("DELETE FROM last_prices").unwrap();
    let id = inst("AAPL");
    let doubted = |paper: &mut PaperBackplane, price: Decimal| {
        paper.set_split_unknown(id.clone());
        assert_eq!(paper.unknown_holdings(), std::slice::from_ref(&id));
        paper.set_quote_time(id.clone(), MONDAY + 2);
        let marks = BTreeMap::from([(id.clone(), px(price))]);
        let doubts = paper.doubts(&marks, MONDAY + 2).unwrap();
        assert!(doubts.iter().all(|d| *d == (id.clone(), Currency::USD)));
        !doubts.is_empty()
    };
    let note = |paper: &PaperBackplane, price, ts_ns, sure| {
        paper
            .note_look_price(&id, (px(price), ts_ns), sure)
            .unwrap();
    };
    assert!(doubted(&mut paper, dec!(100)) && !doubted(&mut paper, dec!(1010)));
    // One that can be of new shares counts only when nothing newer than ten days is known.
    note(&paper, dec!(130), MONDAY, false);
    assert!(!doubted(&mut paper, dec!(1010)));
    note(&paper, dec!(1290), FRIDAY + 11 * DAY_NS, false);
    assert!(!doubted(&mut paper, dec!(1310)) && doubted(&mut paper, dec!(1000)));
    db.execute_batch("DELETE FROM split_look_prices").unwrap();
    // A later look says 1,300, and an older one that arrives after it changes nothing.
    note(&paper, dec!(1300), FRIDAY + 2, true);
    note(&paper, dec!(900), FRIDAY + 1, true);
    let mut paper = account.open();
    assert!(!doubted(&mut paper, dec!(1310)) && doubted(&mut paper, dec!(1000)));
    note(&paper, dec!(130), MONDAY, false);
    assert!(!doubted(&mut paper, dec!(1310)) && doubted(&mut paper, dec!(131)));
    let splits = paper.book_split(&split("AAPL", 10, 1), MONDAY + 1);
    booked(splits.unwrap());
    assert!(!doubted(&mut paper, dec!(101)) && doubted(&mut paper, dec!(1010)));
    note(&paper, dec!(130), MONDAY, true);
    note(&paper, dec!(200), MONDAY + 11 * DAY_NS, false);
    assert!(!doubted(&mut paper, dec!(201)) && doubted(&mut paper, dec!(131)));
    paper.note_split_check(&id, MONDAY + 2).unwrap();
    assert!(paper.unknown_holdings().is_empty());
}

/// A share that has a new symbol: nothing but the name changes, and a split of that day still counts once.
#[test]
fn a_renamed_share_keeps_its_cost_its_orders_and_its_splits() {
    let (old, new) = ("NSE:OLDNAME", "NSE:NEWNAME");
    let account = Account::new("renamed");
    let mut paper = account.open();
    fund(&mut paper, old);
    buy(&mut paper, old, "a", dec!(10), dec!(1000), FRIDAY);
    let limit = ("wait", Side::Buy, dec!(2), Some(dec!(900)));
    place(&mut paper, old, limit, dec!(1000), FRIDAY + 1);
    let before = holding(&paper, old);
    drop(paper);

    // An older program opens the file as before: no table or column is new. Of an order only the symbol
    // changes, so what is saved with it stays, such as how much of the volume it may take.
    let shape = || {
        let db = Connection::open(account.path()).unwrap();
        let mut found = db.prepare("SELECT sql FROM sqlite_master").unwrap();
        let sql = found.query_map([], |r| r.get::<_, Option<String>>(0));
        let sql: Vec<_> = sql.unwrap().map(Result::unwrap).collect();
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        (version, sql)
    };
    let size = "UPDATE orders SET cost_model = json_set(cost_model, '$.later', 7) WHERE client_order_id = 'wait'";
    let db = Connection::open(account.path()).unwrap();
    assert_eq!(db.execute(size, []).unwrap(), 1);
    drop(db);
    // As text, unlike `content`, so that the names can be read.
    let rows = || {
        let db = Connection::open(account.path()).unwrap();
        let mut all = String::new();
        for table in [
            "cash",
            "orders",
            "fills",
            "last_prices",
            "day_start",
            "listings",
            "splits",
        ] {
            let mut rows = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = rows.column_count();
            let mut rows = rows.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let cell = |n| row.get::<_, rusqlite::types::Value>(n).unwrap();
                let cells: Vec<_> = (0..columns).map(cell).collect();
                all.push_str(&format!("{table} {cells:?}\n"));
            }
        }
        all
    };
    let mut paper = account.open();
    let (shape_before, content_before) = (shape(), rows());
    let held = paper.rename(&inst(old), &inst(new)).unwrap();
    assert_eq!(held, dec!(10));
    assert_eq!(shape(), shape_before);
    let (was, is) = (inst(old).canonical(), inst(new).canonical());
    let sorted = |text: &str| {
        let mut lines: Vec<String> = text.lines().map(Into::into).collect();
        lines.sort();
        lines
    };
    let want = content_before.replace(was.symbol(), is.symbol());
    assert!(want != content_before && want.contains("later"));
    assert_eq!(sorted(&rows()), sorted(&want));

    paper = account.open();
    assert_eq!(holding(&paper, new), before);
    assert!(paper.ledger().position(&inst(old)).is_none());
    // The feed names a split of that day under the new symbol only, so it is looked for at once.
    assert_eq!(paper.split_checks(MONDAY + 1).unwrap().len(), 1);
    booked(paper.book_split(&split(new, 5, 1), MONDAY + 1).unwrap());
    let after = holding(&paper, new);
    assert_eq!(after, (dec!(50), dec!(200), before.2));
    // It was 2 at 900.
    let order = &paper.open_orders().unwrap()[0];
    let limit = OrderType::Limit {
        price: px(dec!(180)),
    };
    assert_eq!(order.instrument, inst(new));
    assert_eq!((order.qty, order.order_type), (Qty::new(dec!(10)), limit));

    // A second new symbol takes the split along, and it is not booked again.
    let third = "NSE:THIRD";
    paper.rename(&inst(new), &inst(third)).unwrap();
    assert_eq!(holding(&paper, third), after);
    let again = paper.book_split(&split(third, 5, 1), MONDAY + 3).unwrap();
    assert!(matches!(again, SplitOutcome::Nothing), "{again:?}");
}

/// Somebody can name a symbol by mistake that they also hold. No order of the trades in time shows that.
#[test]
fn a_symbol_that_is_held_ordered_or_traded_itself_is_not_joined() {
    let (old, new) = ("NSE:OLDNAME", "NSE:NEWNAME");
    let sell = |paper: &mut PaperBackplane, symbol: &str, qty, at_ns| {
        place(
            paper,
            symbol,
            ("sale", Side::Sell, qty, None),
            dec!(210),
            at_ns,
        );
        assert_eq!(quote(paper, symbol, dec!(210), at_ns), 1);
    };
    for case in ["held", "ordered", "sold again"] {
        let account = Account::new(&format!("own-{}", case.replace(' ', "-")));
        let mut paper = account.open();
        fund(&mut paper, old);
        buy(&mut paper, old, "a", dec!(10), dec!(100), FRIDAY);
        if case == "ordered" {
            let limit = ("b", Side::Buy, dec!(5), Some(dec!(90)));
            place(&mut paper, new, limit, dec!(200), FRIDAY + 1);
        } else {
            buy(&mut paper, new, "b", dec!(5), dec!(200), FRIDAY + 1);
        }
        if case == "sold again" {
            sell(&mut paper, new, dec!(5), FRIDAY + 2);
        }
        let content = account.content();
        let check = paper.check_rename(&inst(old), &inst(new)).unwrap_err();
        assert!(check.to_string().contains("Nothing was changed"), "{check}");
        assert!(paper.rename(&inst(old), &inst(new)).is_err(), "{case}");
        assert_eq!(account.content(), content, "{case}");
        assert_eq!(holding(&paper, old).0, dec!(10), "{case}");
    }
}

/// The new symbol was only ordered, and its split is booked without any fill to correct. That must not undo or
/// prevent the split of the shares that come under it.
#[test]
fn a_split_of_an_order_that_was_cancelled_does_not_touch_the_holding() {
    let (old, new) = ("NSE:OLDNAME", "NSE:NEWNAME");
    for old_is_split in [true, false] {
        let account = Account::new(&format!("cancelled-{old_is_split}"));
        let mut paper = account.open();
        fund(&mut paper, old);
        buy(&mut paper, old, "a", dec!(10), dec!(100), FRIDAY);
        let limit = ("b", Side::Buy, dec!(5), Some(dec!(90)));
        place(&mut paper, new, limit, dec!(100), FRIDAY + 1);
        booked(paper.book_split(&split(new, 2, 1), MONDAY + 1).unwrap());
        paper.cancel_order("b").unwrap();
        if old_is_split {
            booked(paper.book_split(&split(old, 2, 1), MONDAY + 1).unwrap());
        }
        let before = holding(&paper, old);
        paper.rename(&inst(old), &inst(new)).unwrap();
        paper = account.open();
        assert_eq!(holding(&paper, new), before);
        // Found now for the first time, or not again.
        paper.book_split(&split(new, 2, 1), MONDAY + 2).unwrap();
        let (qty, cost, _) = holding(&paper, new);
        assert_eq!((qty, cost), (dec!(20), dec!(50)), "{old_is_split}");
    }
}

#[test]
fn closed_trades_of_both_symbols_and_their_split_add_up_to_the_same() {
    let (old, new) = ("NSE:OLDNAME", "NSE:NEWNAME");
    let sell = |paper: &mut PaperBackplane, symbol: &str, id: &str, (qty, price), at_ns| {
        place(paper, symbol, (id, Side::Sell, qty, None), price, at_ns);
        assert_eq!(quote(paper, symbol, price, at_ns), 1);
    };
    let (ten, fifty) = ((dec!(10), dec!(110)), (dec!(50), dec!(22)));
    // The new symbol was held over the split, or the old one was, when the new one was only ordered.
    for new_was_held in [true, false] {
        let account = Account::new(&format!("closed-{new_was_held}"));
        let mut paper = account.open();
        fund(&mut paper, old);
        buy(&mut paper, old, "b0", dec!(10), dec!(100), FRIDAY);
        if new_was_held {
            sell(&mut paper, old, "s0", ten, FRIDAY + 1);
            buy(&mut paper, new, "b1", dec!(10), dec!(100), FRIDAY + 2);
            booked(paper.book_split(&split(new, 5, 1), MONDAY + 1).unwrap());
        } else {
            let limit = ("w", Side::Buy, dec!(5), Some(dec!(90)));
            place(&mut paper, new, limit, dec!(100), FRIDAY + 1);
            for symbol in [old, new] {
                booked(paper.book_split(&split(symbol, 5, 1), MONDAY + 1).unwrap());
            }
            paper.cancel_order("w").unwrap();
            sell(&mut paper, old, "s0", fifty, MONDAY + 2);
            buy(&mut paper, new, "b1", dec!(50), dec!(20), MONDAY + 3);
        }
        sell(&mut paper, new, "s1", fifty, MONDAY + 4);
        let sums = |paper: &PaperBackplane| {
            let positions = paper.ledger().positions.values();
            let gained: Decimal = positions.map(|p| p.realized_pnl).sum();
            let held: Decimal = paper.ledger().positions.values().map(|p| p.net_qty()).sum();
            let cash = paper.ledger().cash_balance(currency(old)).amount;
            (gained, held, cash)
        };
        let before = sums(&paper);
        assert_eq!(before, (dec!(200), dec!(0), dec!(100200)));
        paper.rename(&inst(old), &inst(new)).unwrap();
        paper = account.open();
        assert_eq!(sums(&paper), before, "{new_was_held}");
        assert!(paper.ledger().position(&inst(old)).is_none());
    }
}

/// The price at which the day began decides about the loss of today. The row that has it stays.
#[test]
fn the_start_of_the_day_is_that_of_the_shares_that_were_held() {
    let (old, new) = (inst("NSE:OLDNAME"), inst("NSE:NEWNAME"));
    // Price and whether it is sure, for the old and the new symbol, and the price that has to stay.
    for (n, (of_old, of_new, want)) in [
        ((Some("150"), 1), (None, 1), Some("150")),
        ((None, 1), (Some("70"), 1), Some("70")),
        ((Some("150"), 0), (Some("70"), 1), Some("70")),
        ((Some("150"), 1), (Some("70"), 1), Some("150")),
        ((None, 0), (None, 1), None),
    ]
    .into_iter()
    .enumerate()
    {
        let account = Account::new(&format!("day-start-{n}"));
        drop(account.open());
        let db = Connection::open(account.path()).unwrap();
        for (id, (price, known)) in [(&old, of_old), (&new, of_new)] {
            db.execute(
                "INSERT INTO day_start (day, instrument, price, known) VALUES (20808, ?1, ?2, ?3)",
                rusqlite::params![id.canonical().to_string(), price, known],
            )
            .unwrap();
        }
        account.open().rename(&old, &new).unwrap();
        let rows: Vec<(String, Option<String>)> = db
            .prepare("SELECT instrument, price FROM day_start")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let want = (new.canonical().to_string(), want.map(Into::into));
        assert_eq!(rows, [want], "{n}");
    }
}

#[test]
fn two_shares_do_not_become_one() {
    let account = Account::new("not-one");
    let mut paper = account.open();
    fund(&mut paper, "NSE:OLDNAME");
    fund(&mut paper, "AAPL");
    buy(&mut paper, "NSE:NEWNAME", "a", dec!(1), dec!(100), FRIDAY);
    let next = FRIDAY + 1;
    buy(&mut paper, "NSE:OLDNAME", "b", dec!(1), dec!(100), next);
    buy(&mut paper, "AAPL", "c", dec!(1), dec!(100), next + 1);
    let content = account.content();
    for (old, new) in [
        ("NSE:OLDNAME", "NSE:NEWNAME"),
        ("NSE:OLDNAME", "AAPL"),
        ("NSE:OLDNAME", "OLDNAME.NS"),
        ("NSE:OLDNAME", "BTC-USD"),
    ] {
        let (old, new) = (inst(old), inst(new));
        assert!(paper.check_rename(&old, &new).is_err(), "{old} {new}");
        assert!(paper.rename(&old, &new).is_err(), "{old} {new}");
    }
    assert_eq!(account.content(), content);
}

#[test]
fn an_old_symbol_that_another_company_has_now_is_a_holding_of_its_own() {
    let (old, new) = ("NSE:OLDNAME", "NSE:NEWNAME");
    let account = Account::new("reused");
    let mut paper = account.open();
    fund(&mut paper, old);
    buy(&mut paper, old, "a", dec!(10), dec!(1000), FRIDAY);
    paper.rename(&inst(old), &inst(new)).unwrap();
    buy(&mut paper, old, "b", dec!(3), dec!(40), MONDAY + 1);
    paper = account.open();
    let of = |symbol| {
        let (qty, cost, _) = holding(&paper, symbol);
        (qty, cost)
    };
    assert_eq!(of(new), (dec!(10), dec!(1000)));
    assert_eq!(of(old), (dec!(3), dec!(40)));
}

/// A desk or a `run` that is open during a rename has the price of the holding under its old symbol only. Without a
/// price of what is held nobody knows today's loss, so an order for the next price is cancelled and a limit waits.
#[test]
fn an_order_of_another_share_meets_a_renamed_holding_without_a_price() {
    let (old, new, other) = ("NSE:OLDNAME", "NSE:NEWNAME", "NSE:OTHER");
    for limit in [None, Some(dec!(100))] {
        let account = Account::new(&format!("no-price-{}", limit.is_some()));
        let mut paper = account.open();
        fund(&mut paper, old);
        buy(&mut paper, old, "a", dec!(10), dec!(100), FRIDAY);
        let order = ("o", Side::Buy, dec!(1), limit);
        place(&mut paper, other, order, dec!(101), FRIDAY + 1);
        account.open().rename(&inst(old), &inst(new)).unwrap();
        quote(&mut paper, other, dec!(100), FRIDAY + 2);
        let waits = paper.open_orders().unwrap().len();
        assert_eq!(waits, usize::from(limit.is_some()));
        assert!(paper.ledger().position(&inst(other)).is_none());
        assert_eq!(holding(&paper, new), (dec!(10), dec!(100), dec!(99000)));
        // From then on the program knows the new symbol.
        assert_eq!(quote(&mut paper, other, dec!(100), FRIDAY + 3), waits);
        buy(&mut paper, other, "next", dec!(1), dec!(100), FRIDAY + 4);
    }
}

#[test]
fn programs_that_rename_and_trade_at_once_lose_nothing() {
    let (old, new) = ("NSE:OLDNAME", "NSE:NEWNAME");
    let account = Account::new("at-once");
    let mut paper = account.open();
    fund(&mut paper, old);
    buy(&mut paper, old, "a", dec!(10), dec!(100), FRIDAY);
    drop(paper);
    let path = account.path();
    let rename = || {
        let mut paper = PaperBackplane::open(&path).unwrap();
        paper.rename(&inst(old), &inst(new)).is_ok()
    };
    // Like the desk or a `run` on another share. It still knows the holding by the old symbol, so one order can be
    // refused or cancelled for want of a price. With the next price it knows the new one, and goes on.
    let lost = AtomicUsize::new(0);
    let cancelled = AtomicUsize::new(0);
    let lose_one = || assert_eq!(lost.fetch_add(1, Ordering::Relaxed), 0, "only once");
    let trade = || {
        let mut paper = PaperBackplane::open(&path).unwrap();
        let other = "NSE:OTHER";
        for n in 0..10 {
            let order = OrderIntent::Submit {
                client_order_id: format!("o{n}"),
                instrument: inst(other),
                side: Side::Buy,
                qty: Qty::new(dec!(1)),
                order_type: OrderType::Market,
                tif: TimeInForce::Gtc,
            };
            let (free, at_ns) = (CostModel::none(), FRIDAY + n);
            loop {
                let (price, marks) = (px(dec!(100)), marks(&paper));
                let ccy = currency(other);
                let sent =
                    paper.submit_for_next_price(&order, price, ccy, &free, &risk(), &marks, at_ns);
                match sent {
                    Ok(_) => break,
                    Err(EngineError::UnpricedHolding { instrument, .. }) => {
                        assert_eq!(instrument, inst(new));
                        lose_one();
                        quote(&mut paper, other, dec!(100), at_ns);
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            assert_eq!(quote(&mut paper, other, dec!(100), at_ns), 1);
            let filled = |f: &Fill| f.client_order_id == format!("o{n}");
            if !paper.ledger().fills.iter().any(filled) {
                lose_one();
                cancelled.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    std::thread::scope(|threads| {
        let both = [threads.spawn(rename), threads.spawn(rename)];
        threads.spawn(trade);
        let done = both.map(|one| one.join().unwrap());
        assert_eq!(done.iter().filter(|ok| **ok).count(), 1, "one of the two");
    });
    let paper = account.open();
    let bought = Decimal::from(10 - cancelled.into_inner());
    let cash = dec!(99000) - bought * dec!(100);
    assert_eq!(holding(&paper, new), (dec!(10), dec!(100), cash));
    assert_eq!(holding(&paper, "NSE:OTHER").0, bought);
    assert!(paper.ledger().position(&inst(old)).is_none());
}
