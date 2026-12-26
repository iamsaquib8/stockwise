//! `compare` on what the real loop did and left behind.

use super::*;
use crate::cli::run_compare::{Account, Args, Prices, choose, compare};
use crate::cli::run_log::{Past, Settings as Kept};
use serde_json::Value;
use stockwise_engine::TomlStrategySpec;

const SMA: &str = "name = \"sma\"\nkind = \"sma_cross\"\norder_qty = \"3\"\nfast = 2\nslow = 5\n";

fn spec(text: &str, bars: &[Bar]) -> TomlStrategySpec {
    let ids = bars.iter().map(|b| b.instrument.clone()).collect();
    let spec: TomlStrategySpec = toml::from_str(text).unwrap();
    spec.with_symbols(&InstrumentId::one_per_listing(ids))
}

/// One start of `run` with the strategy in `text`, and the file it leaves.
async fn start(db: &Db, session: &Session1, text: &str, from_ns: i64, to_ns: i64) -> Past {
    let spec = spec(text, &session.bars);
    let kept = Kept {
        started_ns: from_ns,
        strategy: "./mine.toml".into(),
        name: spec.name.clone(),
        file: Some(text.into()),
        params: spec.params_label(),
        size: None,
        symbols: spec.symbols.iter().map(ToString::to_string).collect(),
        resolution: "1d".into(),
        risk: limits(),
    };
    let strategy = spec.build().unwrap();
    session.run(db, strategy, from_ns, to_ns).await;
    let mut lines = vec![Line::Start(kept)];
    lines.extend(session.kept.take());
    lines.push(Line::Stop { at_ns: to_ns });
    // Through JSON, as in the file.
    let lines = lines.iter().map(|l| serde_json::to_string(l).unwrap());
    Past::of(lines.map(|l| serde_json::from_str(&l).unwrap())).unwrap()
}

fn compared(db: &Db, starts: Vec<Past>, bars: &[Bar]) -> Value {
    let paper = db.open();
    let account = Account {
        ledger: paper.ledger().clone(),
        waiting: paper
            .open_orders()
            .unwrap()
            .into_iter()
            .map(|o| o.client_order_id)
            .collect(),
    };
    let args = Args {
        strategy: starts[0].settings.name.clone(),
        ..Args::default()
    };
    let chosen = choose(starts, &args, &account).unwrap();
    let ids = bars.iter().map(|b| b.instrument.clone()).collect();
    let prices = InstrumentId::one_per_listing(ids)
        .into_iter()
        .map(|id| Prices {
            bars: bars
                .iter()
                .filter(|b| b.instrument == id)
                .cloned()
                .collect(),
            id,
            dividends: Vec::new(),
            complete: true,
        })
        .collect();
    let out = compare(&chosen, &account, prices, Currency::USD).unwrap();
    serde_json::to_value(out).unwrap()
}

fn list<'a>(market: &'a Value, key: &str) -> Vec<&'a Value> {
    market[key].as_array().unwrap().iter().collect()
}

#[tokio::test(start_paused = true)]
async fn a_run_that_was_always_on_made_the_same_trades() {
    let bars = us_days(30);
    let db = Db::new("compare-same");
    let session = Session1::daily(&bars);
    let first = start(&db, &session, SMA, after(&bars, 4), after(&bars, 15)).await;
    let second = start(&db, &session, SMA, after(&bars, 15), after(&bars, 29)).await;
    let out = compared(&db, vec![first, second], &bars);
    let market = &out["markets"][0];
    assert_eq!(out["starts"], 2);
    assert_eq!(
        (&out["bars"], &out["bars_traded"]),
        (&25.into(), &25.into())
    );
    assert!(market["in_both"].as_u64().unwrap() > 3, "{out:#}");
    assert_eq!(market["in_both"], db.fills().len());
    assert_eq!(market["run"]["trades"], market["backtest"]["trades"]);
    assert_eq!(market["run"]["charges"], market["backtest"]["charges"]);
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
    let gap = market["run"]["return_pct"].as_f64().unwrap()
        - market["backtest"]["return_pct"].as_f64().unwrap();
    assert!(gap.abs() < 0.02, "{out:#}");
    // The money is that of the account.
    let paper = db.open();
    let last = BTreeMap::from([(inst(AAPL), bars[29].close)]);
    let worth = paper.ledger().equity(Currency::USD, &last).unwrap();
    let value: Decimal = market["run"]["final_value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(value, worth);
    assert_eq!(market["enough_trades"], false);
}

#[tokio::test(start_paused = true)]
async fn trades_of_a_close_without_run_say_so() {
    let bars = us_days(30);
    let all = Db::new("compare-all");
    start(
        &all,
        &Session1::daily(&bars),
        SMA,
        after(&bars, 4),
        after(&bars, 29),
    )
    .await;
    let fills = trades(&all.fills(), &bars);
    // The bar before the one the first buy filled on gave the signal.
    let bought = bars
        .iter()
        .position(|b| b.open_ts_ns == fills[0].0)
        .unwrap();
    assert_eq!(fills[0].1, Side::Buy);

    let db = Db::new("compare-off");
    let session = Session1::daily(&bars);
    let off = bars[bought - 1].close_ts_ns - 2 * HOUR_NS;
    let first = start(&db, &session, SMA, after(&bars, 4), off).await;
    let on = bars[bought].open_ts_ns - HOUR_NS;
    let second = start(&db, &session, SMA, on, after(&bars, 29)).await;
    let out = compared(&db, vec![first, second], &bars);
    let only = list(&out["markets"][0], "only_backtest");
    assert_eq!(
        only[0]["reason"], "`run` was not on at the close",
        "{out:#}"
    );
    assert_eq!(only[0]["side"], "Buy");
    // Without that buy there was nothing to sell.
    assert_eq!(only[1]["side"], "Sell");
    assert_eq!(only[1]["reason"], "the paper account held none to sell");
    assert_eq!(out["bars_traded"], 24);
    assert!(list(&out["markets"][0], "only_run").is_empty(), "{out:#}");
}

#[tokio::test(start_paused = true)]
async fn a_computer_that_slept_and_a_refusal_are_named() {
    let bars = us_days(30);
    let from = after(&bars, 4);
    let mut session = Session1::daily(&bars);
    session.sleep = Some((HOUR_NS, bars[20].close_ts_ns + HOUR_NS - from));
    let db = Db::new("compare-slept");
    let past = start(&db, &session, SMA, from, from + 12 * HOUR_NS).await;
    // The clock of the test went on during the sleep.
    let past = Past {
        stopped_ns: Some(after(&bars, 21)),
        ..past
    };
    let out = compared(&db, vec![past], &bars);
    let only = list(&out["markets"][0], "only_backtest");
    assert!(!only.is_empty());
    let why = only[0]["reason"].as_str().unwrap();
    assert!(why.contains("too late to trade on it"), "{out:#}");

    let mut session = Session1::daily(&bars);
    session.risk = Some(Arc::new(|| {
        Ok(RiskLimits {
            kill_switch_armed: true,
            ..limits()
        })
    }));
    let db = Db::new("compare-refused");
    let past = start(&db, &session, SMA, from, after(&bars, 29)).await;
    let out = compared(&db, vec![past], &bars);
    let only = list(&out["markets"][0], "only_backtest");
    let why = only[0]["reason"].as_str().unwrap();
    assert!(why.starts_with("the paper account refused it: "), "{out:#}");
    assert_eq!(out["markets"][0]["run"]["trades"], 0);
}

#[tokio::test(start_paused = true)]
async fn each_currency_is_compared_on_its_own() {
    let mut bars = us_days(30);
    let opens: Vec<_> = bars
        .iter()
        .map(|b| b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS + 225 * MINUTE_NS)
        .collect();
    let us = bars.clone();
    bars.extend(walk(RELIANCE, 21, opens.into_iter(), 25 * HOUR_NS / 4));
    let db = Db::new("compare-two");
    db.open()
        .ensure_currency_cash(Money::new(dec!(100000), Currency::INR))
        .unwrap();
    let session = Session1::daily(&bars);
    let past = start(&db, &session, SMA, after(&us, 4), after(&us, 29)).await;
    let out = compared(&db, vec![past], &bars);
    let markets = list(&out, "markets");
    let currencies: Vec<_> = markets.iter().map(|m| m["currency"].clone()).collect();
    assert_eq!(currencies, ["USD", "INR"]);
    for market in markets {
        assert!(market["in_both"].as_u64().unwrap() > 2, "{out:#}");
        assert!(list(market, "only_run").is_empty(), "{out:#}");
        assert!(list(market, "only_backtest").is_empty(), "{out:#}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_basket_that_rebalances_after_a_restart_says_why() {
    let text = "name = \"basket\"\nkind = \"rebalance\"\nevery = \"quarter\"\nmin_trade = \"0.01%\"\n\
                [weights]\nAAPL = \"15%\"\nMSFT = \"15%\"\n";
    let (days, mut bars) = (us_days(25), two_shares());
    // One share rises by a third while `run` is off, so its weight is off as well.
    for bar in bars[13..25].iter_mut() {
        for price in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *price = px(price.as_decimal() * dec!(4) / dec!(3));
        }
    }
    let db = Db::new("compare-basket");
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let first = start(&db, &session, text, after(&days, 9), after(&days, 12)).await;
    let bought = db.fills().len();
    let second = start(&db, &session, text, after(&days, 14), after(&days, 20)).await;
    assert!(db.fills().len() > bought, "it did not rebalance again");
    let out = compared(&db, vec![first, second], &bars);
    let market = &out["markets"][0];
    assert_eq!(market["in_both"], 2, "{out:#}");
    let only = list(market, "only_run");
    let why = only[0]["reason"].as_str().unwrap();
    assert!(why.contains("after each start"), "{out:#}");
}
