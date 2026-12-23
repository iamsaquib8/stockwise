use super::*;
use crate::cli::dashboard::facts::tests::{NOW, config, rows};
use std::path::PathBuf;
use stockwise_engine::CostModel;
use stockwise_types::{Money, OrderIntent, OrderType, RiskLimits, TimeInForce};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sw-limits-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The clock of these tests is the real one, because the engine dates trades by it.
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn order(paper: &mut PaperBackplane, symbol: &str, qty: Decimal, limit: Decimal, price: Decimal) {
    let instrument: InstrumentId = symbol.parse().unwrap();
    let price = Price::try_new(price).unwrap();
    let intent = OrderIntent::Submit {
        client_order_id: format!("{symbol}-{qty}-{limit}"),
        instrument: instrument.clone(),
        side: Side::Buy,
        qty: Qty::new(qty),
        order_type: OrderType::Limit {
            price: Price::try_new(limit).unwrap(),
        },
        tif: TimeInForce::Gtc,
    };
    let limits = RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    };
    let marks = BTreeMap::from([(instrument, price)]);
    paper
        .execute_order_with_marks(
            &intent,
            price,
            Currency::USD,
            &CostModel::none(),
            &limits,
            &marks,
        )
        .unwrap();
}

/// 100,000 dollars, of which 20 NVDA were bought at 100.
fn bought(name: &str) -> PathBuf {
    let path = folder(name).join("paper.db");
    let mut paper = PaperBackplane::open(&path).unwrap();
    paper
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    order(&mut paper, "NVDA", dec!(20), dec!(100), dec!(100));
    path
}

fn nvda(last: Decimal) -> Vec<Row> {
    let id: InstrumentId = "NVDA".parse().unwrap();
    vec![Row {
        id: id.to_string(),
        symbol: "NVDA".into(),
        venue: "yahoo".into(),
        last: Some(last),
        ts_ns: Some(now() * NS_PER_SEC),
        fetched_at: now(),
        ..Row::default()
    }]
}

fn settings(loss: &str, weight: &str) -> WorkspaceConfig {
    WorkspaceConfig::load_from_str(&format!(
        "[risk]\nmax_daily_loss = \"{loss}\"\nmax_position_weight_pct = \"{weight}\"\n"
    ))
    .unwrap()
}

fn shown(path: &Path, cfg: &WorkspaceConfig, rows: &[Row]) -> Paper {
    match account(path, cfg, rows, now()) {
        Account::Open(paper) => *paper,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_account_far_from_its_limits() {
    let paper = shown(&bought("calm"), &settings("5000", "25"), &nvda(dec!(110)));
    assert_eq!(paper.answer, "Yes. Nothing is close to a limit.");
    assert_eq!(paper.fact.lost_today, Some(dec!(0)));
    assert_eq!(paper.positions[0].name, "NVDA, 20");
    assert_eq!(paper.positions[0].value.as_deref(), Some("$2,200"));
    assert_eq!(paper.positions[0].gain.as_ref().unwrap().0, dec!(200));
    assert_eq!(paper.cash, ["$98,000"]);
    let (symbol, share) = paper.fact.largest.unwrap();
    // 2,200 of 100,200.
    assert_eq!((symbol.as_str(), share.round_dp(2)), ("NVDA", dec!(2.20)));
}

#[test]
fn a_loss_close_to_its_limit_says_so_and_then_that_it_is_reached() {
    let path = bought("loss");
    // 20 shares, 40 each: 800 lost today.
    let close = shown(&path, &settings("1000", "25"), &nvda(dec!(60)));
    assert_eq!(close.fact.lost_today, Some(dec!(800)));
    assert_eq!(
        close.answer,
        "Yes, but close. The paper loss is at 80% of its limit."
    );
    let calm = shown(&path, &settings("1001", "25"), &nvda(dec!(60)));
    assert_eq!(calm.answer, "Yes. Nothing is close to a limit.");
    let hit = shown(&path, &settings("800", "25"), &nvda(dec!(60)));
    assert_eq!(
        hit.answer,
        "No. Today\u{2019}s paper loss has reached its limit."
    );
}

#[test]
fn a_position_close_to_its_limit_is_named() {
    let path = bought("size");
    let close = shown(&path, &settings("5000", "2.4"), &nvda(dec!(100)));
    assert_eq!(
        close.answer,
        "Yes, but close. NVDA is at 83% of the limit for one position."
    );
    let over = shown(&path, &settings("5000", "1.5"), &nvda(dec!(100)));
    assert_eq!(
        over.answer,
        "No. NVDA is larger than the limit for one position."
    );
}

#[test]
fn without_a_current_price_the_answer_is_not_yes() {
    let path = bought("waiting");
    let mut old = nvda(dec!(100));
    old[0].stale = true;
    old[0].fetched_at = now() - 600;
    for rows in [Vec::new(), old] {
        let paper = shown(&path, &settings("5000", "25"), &rows);
        assert_eq!(
            paper.answer,
            "Checking. Your open position needs a current price first."
        );
        assert_eq!(paper.fact.lost_today, None);
        assert_eq!(paper.fact.largest, None);
        assert_eq!(paper.positions[0].value, None);
    }
}

#[test]
fn the_stop_switch_is_said_first() {
    let cfg = WorkspaceConfig::load_from_str("[risk]\nkill_switch_armed = true\n").unwrap();
    let paper = shown(&bought("stop"), &cfg, &nvda(dec!(100)));
    assert!(paper.answer.starts_with("The stop switch is on"));
}

#[test]
fn an_order_that_waits_is_listed_and_not_filled() {
    let path = bought("order");
    let mut paper = PaperBackplane::open(&path).unwrap();
    order(&mut paper, "NVDA", dec!(5), dec!(90), dec!(100));
    drop(paper);
    let before = std::fs::read(&path).unwrap();
    // The price is now below the limit of the waiting order.
    let paper = shown(&path, &settings("5000", "25"), &nvda(dec!(80)));
    assert_eq!(paper.waiting, ["Buy 5 NVDA"]);
    assert_eq!(paper.positions[0].name, "NVDA, 20");
    assert!(before == std::fs::read(&path).unwrap());
}

#[test]
fn an_account_that_cannot_be_read_gives_its_reason() {
    let path = folder("damaged").join("paper.db");
    assert!(matches!(
        account(&path, &config(), &rows(), NOW),
        Account::None
    ));
    std::fs::write(&path, "not a database, but long enough to look at").unwrap();
    assert!(matches!(
        account(&path, &config(), &rows(), NOW),
        Account::Unreadable(_)
    ));
    assert!(wanted(&path).is_empty());
}
