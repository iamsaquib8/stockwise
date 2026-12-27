use super::*;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use stockwise_engine::CostModel;
use stockwise_types::{
    ExecutionEvent, MarketEvent, Money, OrderIntent, OrderType, Price, Qty, RiskLimits,
    SessionState, Split, SplitRatio, Tick, TimeInForce,
};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
const DAY_NS: i64 = 24 * HOUR_NS;
/// Friday 1 January 2027, 05:00 UTC: 10:30 in India.
const NEW_YEAR: i64 = 20_819 * DAY_NS + 5 * HOUR_NS;

/// A paper account in a folder of its own.
struct Account(PathBuf);

impl Account {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sw-trades-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let account = Self(dir);
        let mut paper = account.open();
        for currency in [Currency::INR, Currency::USD] {
            paper.deposit(Money::new(dec!(100000), currency)).unwrap();
        }
        account
    }

    fn path(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.path()).unwrap()
    }

    /// Fill an order at `price` on the day `day` of January, with Zerodha's charges in India.
    fn trade(&self, id: &str, day: i64, side: Side, symbol: &str, qty: Decimal, price: Decimal) {
        let mut paper = self.open();
        let instrument: InstrumentId = symbol.parse().unwrap();
        let at = NEW_YEAR + (day - 1) * DAY_NS;
        let costs = CostModel::zerodha(&instrument, false).unwrap_or_else(CostModel::none);
        let costs = CostModel {
            slippage_bps: Decimal::ZERO,
            ..costs
        };
        let limits = RiskLimits {
            max_order_notional: dec!(1000000),
            max_position_weight_pct: dec!(1000),
            max_daily_loss: dec!(1000000),
            kill_switch_armed: false,
        };
        let order = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: instrument.clone(),
            side,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let currency = instrument.infer_currency(Currency::USD);
        let price = Price::try_new(price).unwrap();
        let held = paper.positions().unwrap().into_iter();
        let marks: BTreeMap<_, _> = held.map(|p| (p.instrument, price)).collect();
        let sent =
            paper.submit_for_next_price(&order, price, currency, &costs, &limits, &marks, at);
        assert!(
            matches!(sent, Ok(ExecutionEvent::Accepted { .. })),
            "{sent:?}"
        );
        let tick = Tick {
            instrument,
            ts_ns: at,
            last: price,
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        let filled = paper
            .on_market(&MarketEvent::Tick(tick), &limits, &marks, at)
            .unwrap();
        assert!(
            matches!(filled[..], [ExecutionEvent::Filled(_)]),
            "{filled:?}"
        );
    }

    fn list(&self, filter: &Filter) -> Trades {
        read(&self.path(), filter).unwrap().unwrap()
    }

    /// The results fit cash and holdings of the account to the last digit.
    fn agrees(&self) -> Trades {
        let found = self.list(&Filter::default());
        let paper = self.open();
        for currency in [Currency::INR, Currency::USD] {
            let mut cash = dec!(100000);
            for row in found.trades.iter().filter(|r| r.of == currency) {
                let sign = if row.side == "long" {
                    dec!(1)
                } else {
                    dec!(-1)
                };
                cash += row.result.unwrap_or(-row.entry_value * sign - row.charges);
            }
            let booked = paper.ledger().cash_balance(currency).amount;
            assert_eq!(
                cash.round_dp(12),
                booked.round_dp(12),
                "{}",
                currency.code()
            );
        }
        for (id, position) in &paper.ledger().positions {
            let rows = || found.trades.iter().filter(|r| r.symbol == plain_name(id));
            let results: Decimal = rows().filter_map(|r| r.result).sum();
            // What `order positions` calls realized.
            assert_eq!(
                results.round_dp(12),
                position.realized_pnl.round_dp(12),
                "{id}"
            );
            let held: Decimal = rows()
                .filter(|r| r.status == "open")
                .map(|r| {
                    if r.side == "long" {
                        r.quantity
                    } else {
                        -r.quantity
                    }
                })
                .sum();
            assert_eq!(held, position.net_qty(), "{id}");
        }
        found
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn filter(strategy: Option<&str>, symbols: &[&str], from: &str, to: &str) -> Filter {
    let symbols: Vec<String> = symbols.iter().map(ToString::to_string).collect();
    let day = |raw: &str| (!raw.is_empty()).then(|| raw.to_string());
    let (from, to) = (day(from), day(to));
    Filter::new((strategy, &symbols), from.as_deref(), to.as_deref()).unwrap()
}

/// Two strategies and a person, two currencies, a short sale and an open rest.
fn busy(tag: &str) -> Account {
    let a = Account::new(tag);
    use Side::{Buy, Sell};
    a.trade("run-1-trend-1", 4, Buy, "INFY.NS", dec!(10), dec!(1000));
    a.trade("run-1-trend-2", 5, Buy, "INFY.NS", dec!(5), dec!(1100));
    a.trade(
        "run-1-trend-stop-1",
        8,
        Sell,
        "INFY.NS",
        dec!(15),
        dec!(1200),
    );
    a.trade("run-1-trend-3", 11, Buy, "SBIN.NS", dec!(10), dec!(800));
    a.trade("cli-1", 12, Sell, "SBIN.NS", dec!(4), dec!(850));
    a.trade("cli-2", 12, Sell, "AAPL", dec!(3), dec!(200));
    a.trade("cli-3", 14, Buy, "AAPL", dec!(3), dec!(190));
    a.trade("run-1-dip-1", 15, Buy, "AAPL", dec!(2), dec!(195));
    a
}

#[test]
fn each_row_says_what_a_trade_earned_and_whose_it_was() {
    let account = busy("rows");
    let found = account.agrees();
    let row = |n: usize| &found.trades[n];
    let short = |r: &Row| (r.symbol.clone(), r.status, r.side, r.traded_by.join("+"));
    let of = |s: &str, status, side, by: &str| (s.to_string(), status, side, by.to_string());
    let all: Vec<_> = found.trades.iter().map(short).collect();
    assert_eq!(
        all,
        [
            of("INFY.NS", "closed", "long", "trend"),
            of("SBIN.NS", "part_closed", "long", "you+trend"),
            of("AAPL", "closed", "short", "you"),
            of("SBIN.NS", "open", "long", "you+trend"),
            of("AAPL", "open", "long", "dip"),
        ]
    );

    let infy = row(0);
    assert_eq!(infy.first_day.to_string(), "2027-01-04");
    assert_eq!(infy.last_day.unwrap().to_string(), "2027-01-08");
    assert_eq!((infy.days_held, infy.quantity), (Some(4), dec!(15)));
    assert_eq!(
        (infy.entry_value, infy.exit_value),
        (dec!(15500), Some(dec!(18000)))
    );
    assert_eq!(infy.entry_price, Some(dec!(1033.33333333)));
    // Zerodha takes 0.1% STT and 0.00307% for NSE, 0.0001% for SEBI and 18% GST on those two, 0.015% stamp
    // duty on a buy and 15.34 on a sale: 11.87 of 10,000, 6.53 of 5,500 and 34.01 of 18,000.
    assert_eq!(infy.charges, dec!(52.41));
    assert_eq!(infy.result, Some(dec!(2447.59)));
    assert_eq!(infy.result_pct, Some(dec!(15.79)));
    assert!(!infy.shared);

    let apple = row(2);
    assert_eq!(
        (apple.entry_price, apple.exit_price),
        (Some(dec!(200)), Some(dec!(190)))
    );
    assert_eq!(
        (apple.result, apple.currency.as_str()),
        (Some(dec!(30)), "USD")
    );
    assert!(row(1).shared && row(3).shared);
    assert_eq!(
        (row(3).quantity, row(3).result, row(3).last_day),
        (dec!(6), None, None)
    );
}

#[test]
fn currencies_have_their_own_totals() {
    let account = busy("totals");
    let found = account.list(&Filter::default());
    let sum = |code: &str| {
        let rows = found.trades.iter().filter(|r| r.currency == code);
        rows.filter_map(|r| r.result).sum::<Decimal>()
    };
    let totals: Vec<_> = (found.totals.iter())
        .map(|t| (t.currency.as_str(), t.trades, t.result))
        .collect();
    assert_eq!(totals, [("INR", 2, sum("INR")), ("USD", 1, dec!(30))]);
    let text = table(&found);
    assert!(
        text.contains("Result in USD: +30.00 from 1 trade, after"),
        "{text}"
    );
    assert!(text.contains("more than one traded this share"), "{text}");
}

#[test]
fn the_list_can_be_narrowed() {
    let account = busy("filter");
    let rows = |filter: Filter| {
        let found = account.list(&filter);
        let names = found
            .trades
            .iter()
            .map(|r| format!("{} {}", r.symbol, r.status));
        (
            names.collect::<Vec<_>>(),
            found.totals.len(),
            found.not_in_totals,
        )
    };
    let (trend, totals, apart) = rows(filter(Some("trend"), &[], "", ""));
    assert_eq!(
        trend,
        ["INFY.NS closed", "SBIN.NS part_closed", "SBIN.NS open"]
    );
    // What was sold of SBIN.NS may have been either's, so it is in no total of the strategy.
    assert_eq!((totals, apart), (1, 1));
    let result = account.list(&filter(Some("trend"), &[], "", "")).totals[0].result;
    assert_eq!(result, dec!(2447.59));

    // Any name of a share is good.
    assert_eq!(
        rows(filter(None, &["NSE:INFY"], "", "")).0,
        ["INFY.NS closed"]
    );
    let days = rows(filter(None, &[], "2027-01-08", "2027-01-12")).0;
    assert_eq!(
        days,
        ["INFY.NS closed", "SBIN.NS part_closed", "SBIN.NS open"]
    );
    assert_eq!(rows(filter(None, &[], "2027-01-15", "")).0, ["AAPL open"]);
    assert!(rows(filter(None, &[], "2028-01-01", "")).0.is_empty());

    let wrong = read(&account.path(), &filter(Some("trned"), &[], "", "")).unwrap_err();
    assert!(
        wrong.to_string().contains("these traded: dip, trend, you"),
        "{wrong}"
    );
    for (from, to) in [("4 January", ""), ("2027-01-05", "2027-01-04")] {
        let to = (!to.is_empty()).then_some(to);
        assert!(Filter::new((None, &[]), Some(from), to).is_err());
    }
}

#[test]
fn a_split_and_a_reverse_split_change_no_result() {
    for (tag, new, old, qty, price) in [
        ("split", 10, 1, dec!(40), dec!(110)),
        ("reverse", 1, 2, dec!(2), dec!(2200)),
    ] {
        let account = Account::new(tag);
        account.trade("a", 4, Side::Buy, "INFY.NS", dec!(6), dec!(1000));
        account.trade("b", 5, Side::Buy, "INFY.NS", dec!(4), dec!(1050));
        let split = Split {
            instrument: "INFY.NS".parse().unwrap(),
            ex_ns: NEW_YEAR + 6 * DAY_NS,
            ratio: SplitRatio::try_new(new.into(), old.into()),
        };
        let mut paper = account.open();
        paper.book_split(&split, NEW_YEAR + 6 * DAY_NS + 1).unwrap();
        drop(paper);
        // Four tenths of the shares of today, for 10% more than 1000 before the split.
        account.trade("c", 8, Side::Sell, "INFY.NS", qty, price);
        let found = account.agrees();
        // The first buy, of six for 1000 each, in the shares of today.
        let fills = account.open().all_fills().unwrap();
        let ratio = Decimal::from(new) / Decimal::from(old);
        let first = (
            fills[0].fill_qty.as_decimal(),
            fills[0].fill_price.as_decimal(),
        );
        assert_eq!(first, (dec!(6) * ratio, dec!(1000) / ratio), "{tag}");
        assert_eq!(fills.len(), 3);
        let sold = &found.trades[0];
        // Four of the first six: 4,000 and two thirds of 7.12, sold for 4,400 with 20.24.
        assert_eq!((sold.status, sold.quantity), ("part_closed", qty), "{tag}");
        assert_eq!(sold.entry_value.round_dp(10), dec!(4000), "{tag}");
        assert_eq!(sold.exit_value, Some(dec!(4400)), "{tag}");
        let gross = sold.result.unwrap() + sold.charges;
        assert_eq!(gross.round_dp(10), dec!(400), "{tag}");
    }
}

#[test]
fn json_and_csv_have_every_row() {
    let account = Account::new("all");
    for day in 1..=30 {
        account.trade(
            &format!("b{day}"),
            day,
            Side::Buy,
            "AAPL",
            dec!(1),
            dec!(100),
        );
        account.trade(
            &format!("s{day}"),
            day,
            Side::Sell,
            "AAPL",
            dec!(1),
            dec!(101),
        );
    }
    let found = account.agrees();
    assert_eq!(found.trades.len(), 30);
    assert_eq!(found.totals[0].result, dec!(30));
    let csv = csv(&found);
    let columns: BTreeSet<usize> = csv.lines().map(|l| l.split(',').count()).collect();
    assert_eq!((csv.lines().count(), columns), (31, BTreeSet::from([21])));
    let json = serde_json::to_value(&found).unwrap();
    assert_eq!(json["trades"].as_array().unwrap().len(), 30);
    assert_eq!(json["trades"][0]["result"], "1");
    assert_eq!(json["totals"][0]["currency"], "USD");
}

#[test]
fn reading_changes_nothing_and_makes_no_account() {
    let account = busy("read");
    let running = account.open();
    let names = || {
        let files = std::fs::read_dir(&account.0).unwrap();
        files
            .map(|f| f.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let before = (names(), std::fs::read(account.path()).unwrap());
    // Also while a `run` has the account open.
    assert_eq!(account.list(&Filter::default()).trades.len(), 5);
    assert!(before == (names(), std::fs::read(account.path()).unwrap()));
    drop(running);

    let none = account.0.join("none").join("paper.db");
    assert!(read(&none, &Filter::default()).unwrap().is_none());
    assert!(!none.parent().unwrap().exists());
}

#[test]
fn a_trade_shows_the_notes_on_its_orders() {
    let account = busy("notes");
    let paper = account.open();
    paper
        .set_note("cli-3", "covered, the news were good")
        .unwrap();
    paper.set_note("cli-2", "short after the results").unwrap();
    paper.set_reason("run-1-dip-1", "rsi(14) < 30").unwrap();
    drop(paper);
    let found = account.list(&Filter::default());
    let notes = &found.trades[2].notes;
    assert_eq!(
        notes[..],
        ["short after the results", "covered, the news were good"]
    );
    assert_eq!(found.trades[4].reasons, ["rsi(14) < 30"]);
    assert!(found.trades[0].notes.is_empty());
    assert!(table(&found).contains("\n    note: short after the results\n"));
    assert!(csv(&found).contains("\"short after the results | covered, the news were good\""));
}
