//! `pause` and `resume` on a paper account with a waiting purchase and a waiting sale. The real program,
//! offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Currency, ExecutionEvent, Money, OrderIntent, OrderType, Price, Qty, RiskLimits, Side,
    TimeInForce,
};

fn order(id: &str, symbol: &str, side: Side, qty: i64) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: symbol.parse().unwrap(),
        side,
        qty: Qty::new(Decimal::from(qty)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    }
}

/// A purchase of AAPL that waits for its next price.
fn buy_later(paper: &mut PaperBackplane, id: &str, qty: i64) {
    let price = Price::try_new(Decimal::from(100)).unwrap();
    let marks: BTreeMap<_, _> = ["AAPL", "MSFT"].map(|s| (s.parse().unwrap(), price)).into();
    let (intent, none) = (order(id, "AAPL", Side::Buy, qty), CostModel::none());
    paper
        .submit_for_next_price(&intent, price, Currency::USD, &none, &limits(), &marks, 5)
        .unwrap();
}

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: Decimal::from(100_000),
        max_position_weight_pct: Decimal::from(25),
        max_daily_loss: Decimal::from(5_000),
        kill_switch_armed: false,
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("stockwise-pause-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    /// `run` has traded `quick` from a file and `sma-cross`. Both have a purchase that waits, and `quick` a sale.
    fn with_orders(self) -> Self {
        let mut paper = PaperBackplane::open(&self.0.join("paper.db")).unwrap();
        let cash = Money::new(Decimal::from(100_000), Currency::USD);
        paper.ensure_currency_cash(cash).unwrap();
        let price = Price::try_new(Decimal::from(100)).unwrap();
        let order = |id: &str, symbol: &str, side| order(id, symbol, side, 2);
        let (none, usd) = (CostModel::none(), Currency::USD);
        let held = order("run-1-quick-1", "MSFT", Side::Buy);
        paper
            .execute_order(&held, price, usd, &none, &limits())
            .unwrap();
        let marks: BTreeMap<_, _> = ["AAPL", "MSFT"].map(|s| (s.parse().unwrap(), price)).into();
        for intent in [
            order("run-1-quick-2", "AAPL", Side::Buy),
            order("run-1-quick-3", "MSFT", Side::Sell),
            order("run-2-sma-cross-1", "AAPL", Side::Buy),
        ] {
            paper
                .submit_for_next_price(&intent, price, usd, &none, &limits(), &marks, 5)
                .unwrap();
        }
        let history = self.0.join("run-history");
        std::fs::create_dir_all(&history).unwrap();
        let file =
            "name = \"quick\"\nkind = \"sma_cross\"\norder_qty = \"2\"\nfast = 2\nslow = 5\n";
        std::fs::write(self.0.join("mine.toml"), file).unwrap();
        for (n, strategy, name, text, params) in [
            (1, "./mine.toml", "quick", json!(file), "fast=2 slow=5"),
            (2, "sma-cross", "sma-cross", Value::Null, "fast=10 slow=30"),
        ] {
            let start = json!({ "start": {
                "started_ns": n, "strategy": strategy, "name": name, "file": text, "params": params,
                "size": null, "symbols": ["AUTO:AAPL", "AUTO:MSFT"], "resolution": "1d", "risk": limits(),
            } });
            std::fs::write(history.join(format!("{n}-1.jsonl")), format!("{start}\n")).unwrap();
        }
        self
    }

    fn output(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", &self.0)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.output(args);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {errors}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn waiting(&self) -> Vec<String> {
        let paper = PaperBackplane::open(&self.0.join("paper.db")).unwrap();
        let open = paper.open_orders().unwrap().into_iter();
        open.map(|order| order.client_order_id).collect()
    }
}

#[test]
fn a_pause_says_and_cancels_the_waiting_purchases_of_that_strategy_only() {
    let home = Home::new("cancels").with_orders();
    assert_eq!(home.waiting().len(), 3);
    // By the file, which has another name than the strategy in it.
    let said = home.run(&["pause", "./mine.toml"]);
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(
        lines[0],
        "The waiting purchases of `quick` are cancelled now:"
    );
    assert_eq!(lines[1], "  BUY 2 AAPL");
    assert!(lines[2].starts_with("`quick` is paused since "), "{said}");
    assert!(
        said.contains("Sales, stops and other exits go on."),
        "{said}"
    );
    assert_eq!(home.waiting(), ["run-1-quick-3", "run-2-sma-cross-1"]);

    let again = home.run(&["pause", "quick"]);
    assert!(
        again.starts_with("`quick` was paused already, since "),
        "{again}"
    );
    let resumed = home.run(&["resume", "quick"]);
    assert!(resumed.starts_with("`quick` goes on."), "{resumed}");
    assert_eq!(home.run(&["resume", "quick"]), "`quick` is not paused.\n");
    // Nothing comes back.
    assert_eq!(home.waiting().len(), 2);
}

#[test]
fn machines_get_the_same_and_the_kill_switch_is_named() {
    let home = Home::new("json").with_orders();
    let read = |args: &[&str]| -> Value { serde_json::from_str(&home.run(args)).unwrap() };
    let paused = read(&["--json", "pause", "sma-cross"]);
    assert_eq!(
        (&paused["strategy"], &paused["paused"]),
        (&json!("sma-cross"), &json!(true))
    );
    let cancelled = paused["cancelled_orders"].as_array().unwrap();
    assert_eq!(cancelled.len(), 1, "{paused}");
    assert_eq!(cancelled[0]["client_order_id"], "run-2-sma-cross-1");
    assert_eq!(read(&["--json", "resume", "sma-cross"])["was_paused"], true);
    assert_eq!(
        read(&["--json", "resume", "sma-cross"])["was_paused"],
        false
    );
    assert!(!home.output(&["--csv", "pause", "quick"]).status.success());

    home.run(&["pause", "quick"]);
    std::fs::write(
        home.0.join("stockwise.toml"),
        "[risk]\nkill_switch_armed = true\n",
    )
    .unwrap();
    let said = home.run(&["resume", "quick"]);
    assert!(
        said.contains("Your kill switch still refuses every purchase"),
        "{said}"
    );
}

#[test]
fn a_strategy_that_never_ran_cannot_be_paused_by_mistake() {
    let home = Home::new("unknown");
    let refused = |home: &Home, name: &str| {
        let out = home.output(&["--json", "pause", name]);
        assert!(!out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    let none = refused(&home, "quick");
    assert!(
        none.contains("invalid_input") && none.contains("not traded any"),
        "{none}"
    );
    assert!(!home.0.join("paper.db").exists(), "looking made an account");
    let home = home.with_orders();
    let typo = refused(&home, "quikc");
    assert!(typo.contains("it knows `quick`, `sma-cross`"), "{typo}");
    assert!(!home.0.join("paused.json").exists());
}

/// `sma` with a stop names it `sma-stop-<number>`, as another strategy called `sma-stop` names its purchases.
#[test]
fn a_purchase_of_a_strategy_whose_name_ends_in_stop_is_its_own() {
    let home = Home::new("stop").with_orders();
    let mut paper = PaperBackplane::open(&home.0.join("paper.db")).unwrap();
    buy_later(&mut paper, "run-3-quick-stop-1", 2);
    home.run(&["pause", "quick"]);
    assert_eq!(
        home.waiting(),
        ["run-1-quick-3", "run-2-sma-cross-1", "run-3-quick-stop-1"]
    );
}

/// A person sold two shares short. What closes that short is an exit, and what goes beyond it is a purchase.
#[test]
fn a_purchase_that_closes_a_short_stays_and_a_larger_one_is_cancelled() {
    for (qty, more, left) in [(2, None, 1), (3, None, 0), (1, Some(1), 2), (1, Some(2), 1)] {
        let home = Home::new(&format!("short-{qty}-{}", more.unwrap_or(0))).with_orders();
        let mut paper = PaperBackplane::open(&home.0.join("paper.db")).unwrap();
        for id in ["run-1-quick-2", "run-2-sma-cross-1"] {
            paper.cancel_order(id).unwrap();
        }
        let price = Price::try_new(Decimal::from(100)).unwrap();
        let marks: BTreeMap<_, _> = ["AAPL", "MSFT"].map(|s| (s.parse().unwrap(), price)).into();
        let (none, usd) = (CostModel::none(), Currency::USD);
        let short = order("cli-9", "AAPL", Side::Sell, 2);
        let sold = paper.execute_order_with_marks(&short, price, usd, &none, &limits(), &marks);
        assert!(matches!(sold.unwrap(), ExecutionEvent::Filled(_)));
        for (n, qty) in (5..).zip([Some(qty), more].into_iter().flatten()) {
            buy_later(&mut paper, &format!("run-1-quick-{n}"), qty);
        }
        home.run(&["pause", "quick"]);
        let mut waiting = home.waiting();
        waiting.retain(|id| id != "run-1-quick-3");
        assert_eq!(waiting.len(), left, "{qty} {more:?}: {waiting:?}");
    }
}
