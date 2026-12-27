//! Looking at the paper account must change nothing, and must say what an order would be judged by.

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use stockwise_engine::{CostModel, EngineError, PaperBackplane};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Price, Qty, RiskLimits,
    Side, TimeInForce,
};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sw-look-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn everything_in(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let files = std::fs::read_dir(dir).unwrap().map(Result::unwrap);
    files
        .map(|f| {
            let name = f.file_name().into_string().unwrap();
            (name, std::fs::read(f.path()).unwrap())
        })
        .collect()
}

fn aapl() -> InstrumentId {
    "ALPACA:AAPL".parse().unwrap()
}

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn prices(v: Decimal) -> BTreeMap<InstrumentId, Price> {
    BTreeMap::from([(aapl(), px(v))])
}

fn buy(
    paper: &mut PaperBackplane,
    id: &str,
    price: Decimal,
    max_daily_loss: Decimal,
) -> Result<ExecutionEvent, EngineError> {
    let order = OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: aapl(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Limit { price: px(price) },
        tif: TimeInForce::Day,
    };
    let limits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss,
        kill_switch_armed: false,
    };
    paper.execute_order_with_marks(
        &order,
        px(price),
        Currency::USD,
        &CostModel::none(),
        &limits,
        &prices(price),
    )
}

/// An account that bought 1 AAPL at 100.
fn account(dir: &Path) -> PathBuf {
    let path = dir.join("paper.db");
    let mut paper = PaperBackplane::open(&path).unwrap();
    paper
        .deposit(Money::new(dec!(1000), Currency::USD))
        .unwrap();
    buy(&mut paper, "first", dec!(100), dec!(500)).unwrap();
    path
}

fn lost(paper: &PaperBackplane, price: Decimal) -> Decimal {
    let prices = prices(price);
    let today = paper
        .ledger()
        .today_pnl(Currency::USD, |i| prices.get(i).copied());
    -today.unwrap().0
}

#[test]
fn a_look_leaves_every_file_as_it_was() {
    let dir = folder("unchanged");
    let path = account(&dir);
    let before = everything_in(&dir);
    assert_eq!(before.keys().collect::<Vec<_>>(), ["paper.db"]);
    let mut look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    look.look_at(&prices(dec!(90))).unwrap();
    assert_eq!(look.positions().unwrap().len(), 1);
    assert_eq!(lost(&look, dec!(90)), dec!(10));
    assert!(look.open_orders().unwrap().is_empty());
    drop(look);
    assert!(
        before == everything_in(&dir),
        "{:?}",
        everything_in(&dir).keys()
    );
}

#[test]
fn a_look_can_not_trade_or_deposit() {
    let dir = folder("refused");
    let path = account(&dir);
    let before = everything_in(&dir);
    let mut look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    assert!(buy(&mut look, "second", dec!(100), dec!(500)).is_err());
    assert!(look.deposit(Money::new(dec!(1), Currency::USD)).is_err());
    drop(look);
    assert!(before == everything_in(&dir));
}

#[test]
fn no_account_stays_no_account() {
    let dir = folder("none");
    let path = dir.join("inner").join("paper.db");
    assert!(PaperBackplane::open_read_only(&path).unwrap().is_none());
    assert!(everything_in(&dir).is_empty());
}

#[test]
fn an_old_format_is_named_and_not_migrated() {
    let dir = folder("old");
    let path = account(&dir);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA user_version = 2;").unwrap();
    drop(conn);
    let before = everything_in(&dir);
    let err = PaperBackplane::open_read_only(&path).err().unwrap();
    assert!(
        matches!(err, EngineError::OlderPaperLedger { found: 2, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("stockwise order positions"));
    assert!(before == everything_in(&dir));
}

#[test]
fn an_account_in_use_is_read_with_its_latest_trades() {
    let dir = folder("busy");
    let path = account(&dir);
    let mut writer = PaperBackplane::open(&path).unwrap();
    buy(&mut writer, "second", dec!(100), dec!(500)).unwrap();
    assert!(dir.join("paper.db-wal").exists());
    let look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    assert_eq!(look.positions().unwrap()[0].net_qty(), dec!(2));
    drop(look);
    buy(&mut writer, "third", dec!(100), dec!(500)).unwrap();
    let look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    assert_eq!(look.positions().unwrap()[0].net_qty(), dec!(3));
}

#[test]
fn the_loss_shown_is_the_loss_an_order_is_refused_for() {
    let dir = folder("agree");
    let path = account(&dir);
    let mut look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    look.look_at(&prices(dec!(80))).unwrap();
    let shown = lost(&look, dec!(80));
    assert_eq!(shown, dec!(20));
    drop(look);
    let mut paper = PaperBackplane::open(&path).unwrap();
    let refused = |event: ExecutionEvent| match event {
        ExecutionEvent::Rejected { reason, .. } => Some(reason),
        _ => None,
    };
    let at = refused(buy(&mut paper, "at", dec!(80), shown).unwrap());
    assert!(at.unwrap().contains("daily loss limit of 20"));
    let above = buy(&mut paper, "above", dec!(80), shown + dec!(0.01)).unwrap();
    assert_eq!(refused(above), None);
}

#[test]
fn a_trade_made_while_looking_is_noticed() {
    let dir = folder("torn");
    let path = account(&dir);
    let look = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    assert!(look.is_current());
    let mut writer = PaperBackplane::open(&path).unwrap();
    assert!(!look.is_current(), "a writer is there");
    buy(&mut writer, "second", dec!(100), dec!(500)).unwrap();
    drop(writer);
    assert!(!look.is_current(), "a writer was there");
    let again = PaperBackplane::open_read_only(&path).unwrap().unwrap();
    assert!(again.is_current());
    assert_eq!(again.positions().unwrap()[0].net_qty(), dec!(2));
}

#[cfg(unix)]
#[test]
fn an_account_behind_a_link_shows_its_latest_trades() {
    let dir = folder("link");
    let path = account(&dir);
    let link = folder("link-to").join("paper.db");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let mut writer = PaperBackplane::open(&path).unwrap();
    buy(&mut writer, "second", dec!(100), dec!(500)).unwrap();
    let look = PaperBackplane::open_read_only(&link).unwrap().unwrap();
    assert_eq!(look.positions().unwrap()[0].net_qty(), dec!(2));
}

#[test]
fn a_look_shows_an_older_account_and_leaves_its_file_alone() {
    let dir = folder("older");
    let path = dir.join("paper.db");
    assert!(PaperBackplane::look(&path).unwrap().is_none());
    assert!(everything_in(&dir).is_empty());

    let sql = include_str!("fixtures/paper_format_5.sql");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(sql).unwrap();
    drop(conn);
    let before = everything_in(&dir);
    let mut look = PaperBackplane::look(&path).unwrap().unwrap();
    let seen = (look.positions().unwrap(), look.cash_balances().unwrap());
    let fills = look.recent_fills(100).unwrap();
    assert!(look.deposit(Money::new(dec!(1), Currency::USD)).is_err());
    assert!(before == everything_in(&dir));

    // The same as after the format has changed.
    let account = PaperBackplane::open(&path).unwrap();
    assert!(!fills.is_empty());
    assert_eq!(
        seen,
        (
            account.positions().unwrap(),
            account.cash_balances().unwrap()
        )
    );
    assert_eq!(fills, account.recent_fills(100).unwrap());
}

#[test]
fn a_look_while_another_program_trades_has_its_latest_trades() {
    let dir = folder("look-busy");
    let path = account(&dir);
    // It stays open, so its trades are in the write-ahead log.
    let mut other = PaperBackplane::open(&path).unwrap();
    buy(&mut other, "second", dec!(100), dec!(500)).unwrap();
    let look = PaperBackplane::look(&path).unwrap().unwrap();
    assert_eq!(look.recent_fills(9).unwrap().len(), 2);
    assert_eq!(look.positions().unwrap(), other.positions().unwrap());
}
