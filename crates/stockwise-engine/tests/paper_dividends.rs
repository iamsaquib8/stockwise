//! Offline tests for paper-account ex-date dividend crediting and history.

use rusqlite::{Connection, params};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Currency, Dividend, InstrumentId, Money, OrderIntent, OrderType, Price, Qty, RiskLimits, Side,
    TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const BASE_DAY: i64 = 20_000; // 2024-10-04 UTC

struct TempDb(PathBuf);

impl TempDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("stockwise_div_{tag}_{}", std::process::id()));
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

    fn stamp_fill_day(&self, cid: &str, booked_ns: i64) {
        let conn = Connection::open(self.path()).unwrap();
        conn.execute(
            "UPDATE fills SET ts_ns = ?2, booked_ns = ?2 WHERE client_order_id = ?1",
            params![cid, booked_ns],
        )
        .unwrap();
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn day_ns(offset: i64) -> i64 {
    (BASE_DAY + offset) * DAY_NS
}

fn id(sym: &str) -> InstrumentId {
    sym.parse().unwrap()
}

fn risk() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(1_000_000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1_000_000),
        kill_switch_armed: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn order(
    db: &TempDb,
    paper: &mut PaperBackplane,
    cid: &str,
    sym: &str,
    side: Side,
    qty: Decimal,
    price: Decimal,
    currency: Currency,
    ts_ns: i64,
) {
    let intent = OrderIntent::Submit {
        client_order_id: cid.into(),
        instrument: id(sym),
        side,
        qty: Qty::new(qty),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    paper
        .execute_order(
            &intent,
            Price::try_new(price).unwrap(),
            currency,
            &CostModel::none(),
            &risk(),
        )
        .unwrap();
    db.stamp_fill_day(cid, ts_ns);
}

#[test]
fn credits_dividend_for_shares_held_over_prior_close_only_once() {
    let db = TempDb::new("once");
    let mut paper = db.open();
    paper
        .deposit(Money::new(dec!(10_000), Currency::USD))
        .unwrap();
    order(
        &db,
        &mut paper,
        "b1",
        "SCHD",
        Side::Buy,
        dec!(10),
        dec!(80),
        Currency::USD,
        day_ns(0),
    );

    let div = Dividend {
        instrument: id("SCHD"),
        ex_ns: day_ns(1),
        amount: dec!(0.75),
    };

    // Before ex-date: nothing credited.
    assert!(
        paper
            .credit_dividend(&div, Currency::USD, day_ns(0) + 3_600_000_000_000)
            .unwrap()
            .is_none()
    );

    // On ex-date: credited exactly 10 * 0.75 = 7.50.
    let paid = paper
        .credit_dividend(&div, Currency::USD, day_ns(1))
        .unwrap()
        .expect("dividend should be credited");
    assert_eq!(paid.qty, dec!(10));
    assert_eq!(paid.amount, dec!(0.75));
    assert_eq!(paid.cash, dec!(7.50));
    assert_eq!(
        paper.ledger().cash_balance(Currency::USD).amount,
        dec!(9_207.50)
    );

    // Calling again is strictly idempotent.
    assert!(
        paper
            .credit_dividend(&div, Currency::USD, day_ns(2))
            .unwrap()
            .is_none()
    );
    assert_eq!(paper.recorded_dividends().unwrap().len(), 1);
}

#[test]
fn buy_on_ex_date_gets_nothing_and_sell_on_ex_date_keeps_dividend() {
    let db = TempDb::new("exdate");
    let mut paper = db.open();
    paper
        .deposit(Money::new(dec!(20_000), Currency::USD))
        .unwrap();

    // Buy 5 shares on day 0, buy 3 more ON ex-date (day 1), sell 5 ON ex-date (day 1).
    order(
        &db,
        &mut paper,
        "b0",
        "KO",
        Side::Buy,
        dec!(5),
        dec!(60),
        Currency::USD,
        day_ns(0),
    );
    order(
        &db,
        &mut paper,
        "b1",
        "KO",
        Side::Buy,
        dec!(3),
        dec!(59),
        Currency::USD,
        day_ns(1),
    );
    order(
        &db,
        &mut paper,
        "s1",
        "KO",
        Side::Sell,
        dec!(5),
        dec!(59),
        Currency::USD,
        day_ns(1),
    );

    let div = Dividend {
        instrument: id("KO"),
        ex_ns: day_ns(1),
        amount: dec!(0.50),
    };
    let paid = paper
        .credit_dividend(&div, Currency::USD, day_ns(1))
        .unwrap()
        .expect("shares held over prior close keep dividend");
    assert_eq!(paid.qty, dec!(5));
    assert_eq!(paid.cash, dec!(2.50));
}

#[test]
fn batch_credit_uses_currency_map_and_persists_to_disk() {
    let db = TempDb::new("persist");
    {
        let mut paper = db.open();
        paper
            .deposit(Money::new(dec!(50_000), Currency::INR))
            .unwrap();
        order(
            &db,
            &mut paper,
            "b-reit",
            "EMBASSY.NS",
            Side::Buy,
            dec!(100),
            dec!(350),
            Currency::INR,
            day_ns(0),
        );

        let divs = vec![Dividend {
            instrument: id("EMBASSY.NS"),
            ex_ns: day_ns(1),
            amount: dec!(5.40),
        }];
        let mut currencies = BTreeMap::new();
        currencies.insert(id("EMBASSY.NS"), Currency::INR);
        let credited = paper
            .credit_dividends(&divs, &currencies, day_ns(1))
            .unwrap();
        assert_eq!(credited.len(), 1);
        assert_eq!(credited[0].cash, dec!(540.00));
    }

    // Reopen and verify persistence.
    let reopened = PaperBackplane::open_read_only(&db.path()).unwrap().unwrap();
    let recorded = reopened.recorded_dividends_for(&id("EMBASSY.NS")).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].cash, dec!(540.00));
    assert_eq!(recorded[0].currency, Currency::INR);
    assert_eq!(
        reopened.ledger().cash_balance(Currency::INR).amount,
        dec!(15_540.00)
    );
}

#[test]
fn deduplicates_shifted_ex_ns_within_same_utc_day() {
    let db = TempDb::new("sameday");
    let mut paper = db.open();
    paper
        .deposit(Money::new(dec!(10_000), Currency::USD))
        .unwrap();
    order(
        &db,
        &mut paper,
        "b1",
        "VTI",
        Side::Buy,
        dec!(10),
        dec!(200),
        Currency::USD,
        day_ns(0),
    );

    let first = Dividend {
        instrument: id("VTI"),
        ex_ns: day_ns(1),
        amount: dec!(1.25),
    };
    let shifted_same_day = Dividend {
        instrument: id("VTI"),
        ex_ns: day_ns(1) + 14 * 3_600 * 1_000_000_000,
        amount: dec!(1.25),
    };
    let paid = paper
        .credit_dividend(&first, Currency::USD, day_ns(1))
        .unwrap()
        .expect("first dividend should credit");
    assert_eq!(paid.cash, dec!(12.50));
    assert!(
        paper
            .credit_dividend(&shifted_same_day, Currency::USD, day_ns(2))
            .unwrap()
            .is_none()
    );
    assert_eq!(paper.recorded_dividends().unwrap().len(), 1);
    assert_eq!(
        paper.ledger().cash_balance(Currency::USD).amount,
        dec!(8_012.50)
    );
}

#[test]
fn split_after_ex_date_does_not_restate_dividend_qty() {
    use stockwise_types::{Split, SplitRatio};

    let db = TempDb::new("split_after_ex");
    let mut paper = db.open();
    paper
        .deposit(Money::new(dec!(10_000), Currency::USD))
        .unwrap();
    // Buy 10 shares on day 0.
    order(
        &db,
        &mut paper,
        "b1",
        "AAPL",
        Side::Buy,
        dec!(10),
        dec!(200),
        Currency::USD,
        day_ns(0),
    );
    // Split 2-for-1 on day 10 (AFTER the dividend ex-date on day 5), booked on day 11.
    let split = Split {
        instrument: id("AAPL"),
        ex_ns: day_ns(10),
        ratio: SplitRatio::try_new(dec!(2), dec!(1)),
    };
    paper.book_split(&split, day_ns(11)).unwrap();

    // Credit dividend whose ex-date was day 5 (before the split).
    let pre_split_div = Dividend {
        instrument: id("AAPL"),
        ex_ns: day_ns(5),
        amount: dec!(1.00),
    };
    let paid = paper
        .credit_dividend(&pre_split_div, Currency::USD, day_ns(12))
        .unwrap()
        .expect("pre-split dividend should credit");
    // Must use pre-split 10 shares, NOT post-split 20 shares!
    assert_eq!(paid.qty, dec!(10));
    assert_eq!(paid.cash, dec!(10.00));
    assert_eq!(
        paper.ledger().cash_balance(Currency::USD).amount,
        dec!(8_010.00)
    );

    // A later dividend whose ex-date is day 15 (after the split) uses post-split 20 shares.
    let post_split_div = Dividend {
        instrument: id("AAPL"),
        ex_ns: day_ns(15),
        amount: dec!(0.50),
    };
    let paid_after = paper
        .credit_dividend(&post_split_div, Currency::USD, day_ns(16))
        .unwrap()
        .expect("post-split dividend should credit");
    assert_eq!(paid_after.qty, dec!(20));
    assert_eq!(paid_after.cash, dec!(10.00));
    assert_eq!(
        paper.ledger().cash_balance(Currency::USD).amount,
        dec!(8_020.00)
    );
}
