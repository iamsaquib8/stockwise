//! `run --once --wait`: a start that ends although a few shares have no closing price.

use super::*;
use crate::cli::error::{CliError, exit_code};

const NOW: Duration = Duration::ZERO;

/// AAPL, MSFT and NVDA on `days`.
fn three(days: &[Bar]) -> Vec<Bar> {
    let opens: Vec<_> = days.iter().map(|b| b.open_ts_ns).collect();
    let mut bars = days.to_vec();
    for (symbol, seed) in [("MSFT", 21), ("NVDA", 5)] {
        bars.extend(walk(symbol, seed, opens.iter().copied(), 13 * HOUR_NS / 2));
    }
    bars
}

/// A start with `--wait` at a venue whose bars of `late` come three hours after the close.
fn hurried(bars: &[Bar], late: &str, wait: Duration) -> Session1 {
    let mut once = session(bars, false);
    once.wait = Some(wait);
    once.late_share = Some((inst(late), 3 * HOUR_NS));
    once
}

/// What a start could not do: the shares without a price, those not decided on, those that are done and the
/// exit code.
fn lacks(ended: Result<()>) -> (Vec<String>, Vec<String>, Vec<String>, u8, String) {
    let e = ended.unwrap_err();
    let code = exit_code(&e);
    match e.downcast::<CliError>().unwrap() {
        CliError::PricesMissing {
            message,
            missing,
            not_decided,
            decided,
            ..
        } => (missing, not_decided, decided, code, message),
        other => panic!("{other}"),
    }
}

fn names(shares: &[&str]) -> Vec<String> {
    shares.iter().map(|s| format!("AUTO:{s}")).collect()
}

fn ordered(db: &Db) -> Vec<String> {
    let open = db.open().open_orders().unwrap();
    let mut shares: Vec<_> = open.iter().map(|o| o.instrument.to_string()).collect();
    shares.sort();
    shares
}

/// Buys one of each share and keeps it.
fn buys_all() -> Box<dyn Strategy> {
    from_file(
        "name='all'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close < 1']",
        &[AAPL, "MSFT", "NVDA"],
    )
}

#[test]
fn a_wait_is_a_number_with_its_unit() {
    let seconds = |text| parse_wait(text).map(|wait| wait.as_secs());
    for (text, want) in [
        ("0s", 0),
        ("90s", 90),
        ("10m", 600),
        ("1h", 3600),
        ("24h", 86400),
    ] {
        assert_eq!(seconds(text), Ok(want), "{text}");
    }
    for text in [
        "",
        "0",
        "10",
        "m",
        "-1m",
        "1.5h",
        "1d",
        "25h",
        "99999999999999999999h",
    ] {
        assert!(seconds(text).is_err(), "{text}");
    }
    assert!(Wait::of(false, Some(NOW)).is_none());
}

#[test]
fn a_wait_belongs_to_once() {
    use clap::Parser;
    let parse = |more: &[&str]| {
        let line = ["stockwise", "run", "sma-cross", "--symbols", "AAPL"];
        crate::cli::Cli::try_parse_from(line.iter().chain(more))
    };
    assert!(parse(&["--once", "--wait", "0s"]).is_ok());
    for refused in [
        &["--wait", "0s"][..],
        &["--once", "--wait", "soon"],
        &["--once", "--wait"],
    ] {
        assert!(parse(refused).is_err(), "{refused:?}");
    }
}

/// The others are ordered at once. The late share is decided on once, with its real close, and the others not again.
#[tokio::test(start_paused = true)]
async fn a_short_wait_trades_the_others_and_the_late_share_later() {
    let days = us_days(16);
    let bars = three(&days);
    for (minutes, want) in [(0, "does not wait"), (10, "within 10 minutes")] {
        let db = Db::new(&format!("wait-{minutes}"));
        let wait = Duration::from_secs(minutes * 60);
        let mut once = hurried(&bars, "MSFT", wait);
        let began = tokio::time::Instant::now();
        let at = after(&days, 6);
        let (ended, said) = start(&mut once, &db, buys_all, at).await;
        let took = began.elapsed();
        assert!(
            took >= wait && took < wait + Duration::from_secs(60),
            "{took:?}"
        );
        let (missing, open, done, code, message) = lacks(ended);
        assert_eq!((missing, open), (names(&["MSFT"]), names(&["MSFT"])));
        assert_eq!((done, code), (names(&[AAPL, "NVDA"]), 3));
        assert!(
            message.contains("no closing price of AUTO:MSFT for") && message.contains(want),
            "{message}"
        );
        assert_eq!(ordered(&db), names(&[AAPL, "NVDA"]), "{said:#?}");

        // Still not there: nothing new, and the same answer.
        let (ended, said) = start(&mut once, &db, buys_all, at + HOUR_NS).await;
        let (missing, _, done, code, _) = lacks(ended);
        assert_eq!((missing, code), (names(&["MSFT"]), 3));
        assert_eq!(done, names(&[AAPL, "NVDA"]));
        assert_eq!(count(&said, " close "), 0, "{said:#?}");

        let later = days[6].close_ts_ns + 4 * HOUR_NS;
        let said = starts(&mut once, &db, buys_all, &[later, later + HOUR_NS]).await;
        assert_eq!(count(&said, " close "), 1, "{said:#?}");
        let close = bars
            .iter()
            .find(|b| b.instrument == inst("MSFT") && b.open_ts_ns == days[6].open_ts_ns);
        let close = close.unwrap().close.as_decimal().round_dp(4).normalize();
        assert_eq!(
            count(&said, &format!("AUTO:MSFT close {close}")),
            1,
            "{said:#?}"
        );
        assert_eq!(ordered(&db), names(&[AAPL, "MSFT", "NVDA"]));
    }
}

/// The close comes after the next open. Then that day is missed: no order is placed on it.
#[tokio::test(start_paused = true)]
async fn a_skipped_share_whose_close_comes_too_late_is_not_ordered() {
    let days = us_days(16);
    let db = Db::new("wait-too-late");
    let mut once = hurried(&three(&days), "MSFT", NOW);
    let (ended, _) = start(&mut once, &db, buys_all, after(&days, 6)).await;
    assert_eq!(lacks(ended).3, 3);
    once.late_share = None;
    let said = starts(&mut once, &db, buys_all, &[days[7].open_ts_ns + HOUR_NS]).await;
    assert_eq!(count(&said, "missed"), 1, "{said:#?}");
    assert!(!ordered(&db).contains(&"AUTO:MSFT".into()), "{said:#?}");
    assert!(db.fills().iter().all(|f| f.instrument != inst("MSFT")));
}

/// Without `--wait` a start waits for an hour, as before, and its exit code is the one that scripts know.
#[tokio::test(start_paused = true)]
async fn without_the_option_nothing_changes() {
    let days = us_days(16);
    let db = Db::new("wait-usual");
    let mut once = hurried(&three(&days), "MSFT", NOW);
    once.wait = None;
    let began = tokio::time::Instant::now();
    let (ended, said) = start(&mut once, &db, buys_all, after(&days, 6)).await;
    assert!(began.elapsed() >= Duration::from_secs(3600));
    let (missing, _, done, code, message) = lacks(ended);
    assert_eq!((missing, code), (names(&["MSFT"]), 1));
    assert_eq!(done, names(&[AAPL, "NVDA"]));
    assert!(message.contains("within an hour"), "{message}");
    assert_eq!(count(&said, "waiting up to an hour"), 1, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn nothing_decided_is_a_failure() {
    let days = us_days(16);
    // The only share has no price.
    let db = Db::new("wait-only-one");
    let mut once = hurried(&days, AAPL, NOW);
    let (ended, _) = start(&mut once, &db, always_in_and_out, after(&days, 6)).await;
    let (missing, open, done, code, _) = lacks(ended);
    assert_eq!((missing, open), (names(&[AAPL]), names(&[AAPL])));
    assert_eq!((done.len(), code), (0, 1));

    // A basket needs the prices of all.
    let db = Db::new("wait-basket");
    let mut once = hurried(&with_second(&days), "MSFT", NOW);
    once.basket = true;
    let (ended, said) = start(&mut once, &db, weekly, after(&days, 6)).await;
    let (missing, open, done, code, _) = lacks(ended);
    assert_eq!((missing, open), (names(&["MSFT"]), names(&[AAPL, "MSFT"])));
    assert_eq!((done.len(), code), (0, 1));
    assert_eq!(count(&said, " close "), 0, "{said:#?}");
}

/// Room for one share, and the one that ranks highest has no price yet.
#[tokio::test(start_paused = true)]
async fn max_positions_does_not_choose_without_all_prices() {
    fn best_one() -> Box<dyn Strategy> {
        from_file(
            "name='best'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close < 50']\n\
             max_positions=1\nrank_by='close'",
            &[AAPL, "MSFT", "NVDA"],
        )
    }
    let days = us_days(16);
    let path = |price: i64| vec![(price, price); days.len()];
    let mut bars = priced(AAPL, &days, &path(100), 0);
    bars.extend(priced("MSFT", &days, &path(300), 0));
    bars.extend(priced("NVDA", &days, &path(200), 0));
    let db = Db::new("wait-room");
    let mut once = hurried(&bars, "MSFT", NOW);
    once.picks = true;
    let at = after(&days, 6);
    let (ended, said) = start(&mut once, &db, best_one, at).await;
    let (missing, open, done, code, message) = lacks(ended);
    assert_eq!(missing, names(&["MSFT"]));
    assert_eq!(open, names(&[AAPL, "MSFT", "NVDA"]));
    assert_eq!((done.len(), code), (0, 1));
    assert!(message.contains("max_positions"), "{message}");
    assert!(ordered(&db).is_empty(), "{said:#?}");
    let later = days[6].close_ts_ns + 4 * HOUR_NS;
    let said = starts(&mut once, &db, best_one, &[later]).await;
    assert_eq!(ordered(&db), names(&["MSFT"]), "{said:#?}");
}

/// What is held can be sold without the prices of the others, and a held share without a price takes its place
/// anyway, so the choice between the others is the same without it.
#[tokio::test(start_paused = true)]
async fn max_positions_sells_without_all_prices() {
    fn two() -> Box<dyn Strategy> {
        from_file(
            "name='two'\nkind='rules'\norder_qty='1'\nentry=['close > 150']\nexit=['close < 150']\n\
             max_positions=2\nrank_by='close'",
            &[AAPL, "MSFT", "NVDA"],
        )
    }
    let days = us_days(16);
    let path = |price: &dyn Fn(usize) -> i64| -> Vec<_> {
        let each = 0..days.len();
        each.map(|n| (price(n), price(n))).collect()
    };
    // AAPL is bought on day 5 and is to be sold on day 7.
    let mut bars = priced(AAPL, &days, &path(&|n| if n < 7 { 200 } else { 100 }), 0);
    bars.extend(priced(
        "MSFT",
        &days,
        &path(&|n| if n < 7 { 100 } else { 300 }),
        0,
    ));
    bars.extend(priced(
        "NVDA",
        &days,
        &path(&|n| if n < 7 { 100 } else { 250 }),
        0,
    ));
    for (late, sent, left) in [
        ("MSFT", vec![AAPL], vec!["MSFT", "NVDA"]),
        (AAPL, vec!["MSFT"], vec![AAPL]),
    ] {
        let db = Db::new(&format!("wait-sells-{late}"));
        let mut once = hurried(&bars, late, NOW);
        (once.picks, once.late_share) = (true, None);
        starts(&mut once, &db, two, &[after(&days, 5)]).await;
        starts(&mut once, &db, two, &[after(&days, 6)]).await;
        assert_eq!(db.fills().len(), 1);
        once.late_share = Some((inst(late), 3 * HOUR_NS));
        let (ended, said) = start(&mut once, &db, two, after(&days, 7)).await;
        let (_, open, _, code, _) = lacks(ended);
        assert_eq!((open, code), (names(&left), 3), "{said:#?}");
        assert_eq!(ordered(&db), names(&sent), "{said:#?}");
        // The place of AAPL is free on the day after its sale, as in a backtest.
        let later = days[7].close_ts_ns + 4 * HOUR_NS;
        starts(&mut once, &db, two, &[later]).await;
        assert_eq!(ordered(&db), names(&[AAPL, "MSFT"]));
    }
}

/// The rules look at a share without a price. A short wait does not decide with the day before.
#[tokio::test(start_paused = true)]
async fn a_share_looked_at_is_not_taken_at_its_old_price() {
    let days = us_days(16);
    let looks: Build = || {
        let text = "name='looks'\nkind='rules'\norder_qty='1'\nentry=['close of MSFT > 0']\nexit=['close < 1']";
        let spec: TomlStrategySpec = toml::from_str(text).unwrap();
        let spec = spec.with_symbols(&[inst(AAPL)]);
        spec.with_references(Vec::new()).build().unwrap()
    };
    let db = Db::new("wait-look");
    let mut once = session(&days, false);
    once.wait = Some(NOW);
    let opens = days.iter().map(|b| b.open_ts_ns + MINUTE_NS);
    once.references = walk("MSFT", 6, opens, 13 * HOUR_NS / 2);
    once.late = Some((once.references[6].open_ts_ns, 4 * HOUR_NS));
    // Soon after the close, and later than `run` itself waits for such a share.
    for hours in [0, 3] {
        let at = after(&days, 6) + hours * HOUR_NS;
        let (ended, said) = start(&mut once, &db, looks, at).await;
        let (missing, open, _, code, message) = lacks(ended);
        assert_eq!((missing, open), (names(&["MSFT"]), names(&[AAPL])));
        assert_eq!(code, 1, "{message}");
        assert!(ordered(&db).is_empty(), "{said:#?}");
    }
    starts(&mut once, &db, looks, &[after(&days, 6) + 5 * HOUR_NS]).await;
    assert_eq!(ordered(&db), names(&[AAPL]));
}

/// The share looked at had a holiday that no list has. Within an hour of the close its bar can still come.
#[tokio::test(start_paused = true)]
async fn a_closed_market_of_a_share_looked_at_is_named_within_the_first_hour() {
    let days = us_days(16);
    let looks: Build = || {
        let text = "name='looks'\nkind='rules'\norder_qty='1'\nentry=['close of MSFT > 0']\nexit=['close < 1']";
        let spec: TomlStrategySpec = toml::from_str(text).unwrap();
        let spec = spec.with_symbols(&[inst(AAPL)]);
        spec.with_references(Vec::new()).build().unwrap()
    };
    let db = Db::new("wait-look-closed");
    let mut once = session(&days, false);
    once.wait = Some(NOW);
    let opens = days.iter().map(|b| b.open_ts_ns);
    once.references = walk("MSFT", 6, opens, 13 * HOUR_NS / 2);
    once.references.remove(6);
    let (ended, said) = start(&mut once, &db, looks, after(&days, 6)).await;
    let (missing, open, _, code, message) = lacks(ended);
    assert_eq!((missing, open), (names(&["MSFT"]), names(&[AAPL])));
    assert!(
        code == 1 && message.contains("the rules look at AUTO:MSFT"),
        "{message}"
    );
    assert!(ordered(&db).is_empty(), "{said:#?}");
    starts(&mut once, &db, looks, &[after(&days, 6) + HOUR_NS]).await;
    assert_eq!(ordered(&db), names(&[AAPL]));
}

/// The cash pays for two of three buys. The share that was skipped is ordered last, so it is the one that gets
/// none, and the account never spends more than it has.
#[tokio::test(start_paused = true)]
async fn a_skipped_share_comes_last_when_the_cash_is_short() {
    fn large() -> Box<dyn Strategy> {
        from_file(
            "name='large'\nkind='rules'\norder_qty='400'\nentry=['close > 0']\nexit=['close < 1']",
            &[AAPL, "MSFT", "NVDA"],
        )
    }
    let days = us_days(16);
    let path = vec![(100, 100); days.len()];
    let bars: Vec<_> = [AAPL, "MSFT", "NVDA"]
        .iter()
        .flat_map(|symbol| priced(symbol, &days, &path, 0))
        .collect();
    let db = Db::new("wait-cash");
    let mut once = hurried(&bars, AAPL, NOW);
    let wide = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        ..limits()
    };
    once.risk = Some(Arc::new(move || Ok(wide)));
    let (ended, _) = start(&mut once, &db, large, after(&days, 6)).await;
    assert_eq!(lacks(ended).3, 3);
    let later = days[6].close_ts_ns + 4 * HOUR_NS;
    starts(&mut once, &db, large, &[later]).await;
    assert_eq!(ordered(&db).len(), 3);
    once.late_share = None;
    starts(&mut once, &db, large, &[after(&days, 7)]).await;
    let bought = |symbol: &str| -> Decimal {
        let fills = db.fills().into_iter();
        let own = fills.filter(|f| f.instrument == inst(symbol));
        own.map(|f| f.fill_qty.as_decimal()).sum()
    };
    assert_eq!([bought("MSFT"), bought("NVDA")], [dec!(400); 2]);
    assert!(bought(AAPL) < dec!(400), "{}", bought(AAPL));
    let cash = db.open().ledger().cash_balance(Currency::USD).amount;
    assert!(cash >= Decimal::ZERO, "{cash}");
}
