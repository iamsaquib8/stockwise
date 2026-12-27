//! A share is one position whatever name an order gives it, also in accounts from before that.

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, EngineError, PaperBackplane};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, SessionState, Side, Tick, TimeInForce,
};

fn inst(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn px(price: Decimal) -> Price {
    Price::try_new(price).unwrap()
}

fn now() -> i64 {
    WallClock::new().now_ns()
}

fn order(id: &str, name: &str, side: Side, qty: i64, order_type: OrderType) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(name),
        side,
        qty: Qty::new(qty.into()),
        order_type,
        tif: TimeInForce::Gtc,
    }
}

const LIMITS: RiskLimits = RiskLimits {
    max_order_notional: dec!(20000),
    max_position_weight_pct: dec!(25),
    max_daily_loss: dec!(1500),
    kill_switch_armed: false,
};

/// xorshift; good enough to mix orders and repeatable.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n).unwrap()
    }
}

/// An event without the time the clock gave it.
fn timeless(event: ExecutionEvent) -> ExecutionEvent {
    match event {
        ExecutionEvent::Filled(mut fill) => {
            fill.ts_ns = 0;
            ExecutionEvent::Filled(fill)
        }
        other => other,
    }
}

const SHARES: [&[&str]; 2] = [
    &[
        "INFY.NS",
        "NSE:INFY",
        "YAHOO:INFY.NS",
        "NSE_EQ:INFY",
        "NSE:INFY.NS",
    ],
    &["RELIANCE.BO", "BSE:RELIANCE", "YAHOO:RELIANCE.BO"],
];

#[test]
fn any_mix_of_names_gives_the_account_of_one_name() {
    let (inr, free) = (Currency::INR, CostModel::none());
    let (mut fills, mut refused, mut shorts) = (0, 0, 0);
    for seed in 1..=60_u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        // The first account hears one name for each share, the second any of them.
        let mut papers = [(); 2].map(|()| PaperBackplane::open_in_memory().unwrap());
        for paper in &mut papers {
            paper.deposit(Money::new(dec!(100000), inr)).unwrap();
            paper.set_allow_short(seed % 2 == 0);
        }
        let mut prices = [dec!(100), dec!(250)];
        let start = now();
        for step in 0..40 {
            let share = random.below(2);
            prices[share] += Decimal::from(random.below(21)) - dec!(10);
            prices[share] = prices[share].max(dec!(20));
            let price = prices[share];
            let kind = random.below(10);
            let side = [Side::Buy, Side::Sell][random.below(2)];
            let qty = i64::try_from(random.below(160)).unwrap() + 1;
            let near = price + Decimal::from(random.below(21)) - dec!(10);
            let order_type = if random.below(2) == 0 {
                OrderType::Market
            } else {
                OrderType::Limit {
                    price: px(near.max(dec!(1))),
                }
            };
            let cancelled = random.below(step + 1);
            let at = now().max(start + i64::try_from(step).unwrap());
            let mut name = |share: usize| SHARES[share][random.below(SHARES[share].len() as u64)];
            let typed = [name(share), name(0), name(1)];
            let results = [0, 1].map(|account| {
                let [target, a, b] = if account == 0 {
                    [SHARES[share][0], SHARES[0][0], SHARES[1][0]]
                } else {
                    typed
                };
                let paper = &mut papers[account];
                let marks = BTreeMap::from([(inst(a), px(prices[0])), (inst(b), px(prices[1]))]);
                let out = match kind {
                    0..=6 => paper
                        .execute_order_with_marks(
                            &order(&step.to_string(), target, side, qty, order_type),
                            px(price),
                            inr,
                            &free,
                            &LIMITS,
                            &marks,
                        )
                        .map(|event| vec![event]),
                    7 => paper.cancel_order(&cancelled.to_string()).map(|e| vec![e]),
                    _ => {
                        let tick = Tick {
                            instrument: inst(target),
                            ts_ns: at,
                            last: px(price),
                            size: Qty::new(dec!(1)),
                            bid: None,
                            ask: None,
                            session: SessionState::Regular,
                        };
                        paper.on_market(&MarketEvent::Tick(tick), &LIMITS, &marks, at)
                    }
                };
                let out = out.map(|events| events.into_iter().map(timeless).collect::<Vec<_>>());
                let lost = paper.ledger().today_pnl(inr, |id| marks.get(id).copied());
                let open: Vec<_> = paper
                    .open_orders()
                    .unwrap()
                    .into_iter()
                    .map(|o| (o.client_order_id, o.instrument, o.side, o.qty))
                    .collect();
                let held: Vec<_> = paper
                    .positions()
                    .unwrap()
                    .into_iter()
                    .map(|p| (p.net_qty(), p.avg_unit_cost(), p.realized_pnl, p.instrument))
                    .collect();
                (
                    out.map_err(|e| e.to_string()),
                    paper.cash_balances().unwrap(),
                    held,
                    open,
                    lost.map_err(|e| e.to_string()),
                )
            });
            let [one, mixed] = results;
            assert_eq!(one, mixed, "seed {seed}, step {step}, {typed:?}");
            for event in one.0.iter().flatten() {
                fills += usize::from(matches!(event, ExecutionEvent::Filled(_)));
                refused += usize::from(matches!(event, ExecutionEvent::Rejected { .. }));
            }
            shorts += one.2.iter().filter(|p| p.0 < Decimal::ZERO).count();
        }
    }
    // The comparison is only worth something if all of this happened.
    assert!(
        fills > 200 && refused > 200 && shorts > 50,
        "{fills} {refused} {shorts}"
    );
}

struct TempDb(PathBuf);

impl TempDb {
    fn new(tag: &str, sql: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("sw_names_{tag}_{}_{}", std::process::id(), now()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Self(dir);
        Connection::open(db.path())
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        db
    }

    fn path(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let conn = Connection::open(self.path()).unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const FILLS: &str = "SELECT id || client_order_id || side || fill_price || fill_qty || fee_amount || ts_ns FROM fills ORDER BY id";
const CASH: &str = "SELECT currency || amount FROM cash ORDER BY currency";

/// Made by the program that wrote format 4: INFY and AAPL bought under two names, TCS bought under
/// one and sold short under the other, and one order still waiting.
#[test]
fn an_account_with_a_share_under_two_names_opens_with_one_position() {
    let db = TempDb::new("v4", include_str!("fixtures/paper_format_4.sql"));
    let before = (db.rows(FILLS), db.rows(CASH));
    for _ in 0..2 {
        let paper = PaperBackplane::open(&db.path()).unwrap();
        let held: Vec<_> = paper
            .positions()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p.instrument.to_string(),
                    p.net_qty(),
                    p.lots.len(),
                    p.realized_pnl,
                )
            })
            .collect();
        assert_eq!(
            held,
            [
                ("AUTO:AAPL".to_string(), dec!(5), 2, dec!(0)),
                ("AUTO:INFY.NS".to_string(), dec!(15), 2, dec!(0)),
                // Bought 4 at 2501.25 and sold 6 at 2498.75: 4 closed at a loss of 2.50 each, with
                // the fee of 23.67 and two thirds of 49.16.
                ("AUTO:TCS.NS".to_string(), dec!(-2), 1, dec!(-66.44)),
            ]
        );
        assert_eq!(
            paper.open_orders().unwrap()[0].instrument.to_string(),
            "AUTO:INFY.NS"
        );
    }
    assert_eq!((db.rows(FILLS), db.rows(CASH)), before);
    assert_eq!(
        db.rows("SELECT instrument FROM last_prices ORDER BY 1")
            .len(),
        3
    );
    assert_eq!(
        db.rows("SELECT instrument FROM day_start ORDER BY 1").len(),
        3
    );
    assert_eq!(
        db.rows("SELECT CAST(user_version AS TEXT) FROM pragma_user_version"),
        ["7"]
    );
}

#[test]
fn names_that_an_older_open_program_wrote_are_merged_at_the_next_start() {
    let db = TempDb::new("older", include_str!("fixtures/paper_format_4.sql"));
    let older = rusqlite::Connection::open(db.path()).unwrap();
    drop(PaperBackplane::open(&db.path()).unwrap());
    older
        .execute_batch(
            "UPDATE last_prices SET price = '7', ts_ns = 5 WHERE instrument = 'AUTO:AAPL';
             INSERT INTO last_prices VALUES ('NASDAQ:AAPL', '9', 20000, 6);
             INSERT INTO last_prices VALUES ('YAHOO:AAPL', '8', 20000, 4);
             INSERT INTO fills VALUES (99, 'x', 'p', 'NASDAQ:AAPL', 'SELL', '300', '5', '0', 'USD:2', 1798020607685532001, 1798020607685532001);",
        )
        .unwrap();
    let paper = PaperBackplane::open(&db.path()).unwrap();
    assert!(
        paper
            .ledger()
            .position(&inst("AAPL"))
            .unwrap()
            .net_qty()
            .is_zero()
    );
    assert_eq!(
        db.rows("SELECT instrument || ' ' || price FROM last_prices WHERE instrument LIKE '%AAPL'"),
        ["AUTO:AAPL 9"]
    );
    assert_eq!(
        db.rows("SELECT instrument FROM fills WHERE id = 99"),
        ["AUTO:AAPL"]
    );
}

/// Format 2 by hand: no table for the day yet, and orders without `closes_only`.
fn format_2(second_currency: &str) -> String {
    format!(
        r#"
CREATE TABLE cash (currency TEXT PRIMARY KEY, amount TEXT NOT NULL);
CREATE TABLE orders (
    client_order_id TEXT PRIMARY KEY, venue_order_id TEXT NOT NULL, instrument TEXT NOT NULL,
    side TEXT NOT NULL, qty TEXT NOT NULL, order_type TEXT NOT NULL, tif TEXT NOT NULL,
    status TEXT NOT NULL, ts_ns INTEGER NOT NULL, currency TEXT, cost_model TEXT,
    eligible_ns INTEGER, first_day INTEGER, limits_checked INTEGER
);
CREATE TABLE fills (
    id INTEGER PRIMARY KEY AUTOINCREMENT, client_order_id TEXT NOT NULL,
    venue_order_id TEXT NOT NULL, instrument TEXT NOT NULL, side TEXT NOT NULL,
    fill_price TEXT NOT NULL, fill_qty TEXT NOT NULL, fee_amount TEXT NOT NULL,
    fee_currency TEXT NOT NULL, ts_ns INTEGER NOT NULL, booked_ns INTEGER
);
INSERT INTO cash VALUES ('EUR:2', '97900');
INSERT INTO fills VALUES (1, 'a', 'paper-1', 'XETRA:SAP', 'BUY', '200', '10', '0', 'EUR:2', 1, 1);
INSERT INTO fills VALUES (2, 'b', 'paper-2', 'SAP.DE', 'SELL', '210', '10', '0', '{second_currency}', 2, 2);
INSERT INTO fills VALUES (3, 'c', 'paper-3', 'AUTO:SAP.DE', 'BUY', '220', '10', '0', '{second_currency}', 3, 3);
PRAGMA user_version = 2;
"#
    )
}

#[test]
fn a_long_and_a_short_of_one_share_net_out_as_their_fills_do() {
    let db = TempDb::new("v2", &format_2("EUR:2"));
    let before = (db.rows(FILLS), db.rows(CASH));
    let paper = PaperBackplane::open(&db.path()).unwrap();
    let position = paper.ledger().position(&inst("ETR:SAP")).unwrap();
    assert_eq!(position.net_qty(), dec!(10));
    assert_eq!(position.avg_unit_cost(), Some(dec!(220)));
    assert_eq!(position.realized_pnl, dec!(100));
    assert_eq!((db.rows(FILLS), db.rows(CASH)), before);
}

#[test]
fn a_share_held_in_two_currencies_is_not_merged_and_the_file_is_left_alone() {
    let db = TempDb::new("mixed", &format_2("USD:2"));
    let names = "SELECT instrument FROM fills ORDER BY id";
    let before = db.rows(names);
    let Err(err @ EngineError::InvalidParameter { .. }) = PaperBackplane::open(&db.path()) else {
        panic!("two currencies became one position");
    };
    assert!(err.to_string().contains("the same share"), "{err}");
    assert_eq!(db.rows(names), before);
    assert_eq!(
        db.rows("SELECT CAST(user_version AS TEXT) FROM pragma_user_version"),
        ["2"]
    );
}

#[test]
fn an_exit_passes_beside_a_holding_without_a_price_and_a_buy_does_not() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let (inr, free) = (Currency::INR, CostModel::none());
    paper.deposit(Money::new(dec!(100000), inr)).unwrap();
    let mut send = |id: &str, name: &str, side, marks: &[&str]| {
        let marks = marks.iter().map(|m| (inst(m), px(dec!(100)))).collect();
        let order = order(id, name, side, 10, OrderType::Market);
        paper.execute_order_with_marks(&order, px(dec!(100)), inr, &free, &LIMITS, &marks)
    };
    send("a", "INFY.NS", Side::Buy, &["INFY.NS"]).unwrap();
    send("b", "TATAMOTORS.NS", Side::Buy, &["INFY.NS"]).unwrap();
    let more = send("c", "INFY.NS", Side::Buy, &["INFY.NS"]);
    assert!(
        matches!(more, Err(EngineError::UnpricedHolding { .. })),
        "{more:?}"
    );
    let why = more.unwrap_err().to_string();
    let command = "`stockwise order sell TATAMOTORS.NS 10 --limit PRICE`";
    assert!(why.contains(command), "{why}");
    let exit = send("d", "NSE:INFY", Side::Sell, &["INFY.NS"]);
    assert!(matches!(exit, Ok(ExecutionEvent::Filled(_))), "{exit:?}");
    // Nothing is left of it, so this would open a short.
    let short = send("e", "INFY.NS", Side::Sell, &["INFY.NS"]);
    assert!(
        matches!(short, Err(EngineError::UnpricedHolding { .. })),
        "{short:?}"
    );
}
