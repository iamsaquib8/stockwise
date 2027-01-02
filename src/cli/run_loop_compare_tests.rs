//! `compare` on what the real loop did and left behind.

use super::*;
use crate::cli::run_compare::{Account, Args, Loaded, Prices, choose, compare};
use crate::cli::run_log::{Asked, Past, Settings as Kept};
use serde_json::Value;
use stockwise_engine::{ReasonKind, TomlStrategySpec};

const SMA: &str = "name = \"sma\"\nkind = \"sma_cross\"\norder_qty = \"3\"\nfast = 2\nslow = 5\n";

fn spec(text: &str, bars: &[Bar]) -> TomlStrategySpec {
    let ids = bars.iter().map(|b| b.instrument.clone()).collect();
    let spec: TomlStrategySpec = toml::from_str(text).unwrap();
    spec.with_symbols(&InstrumentId::one_per_listing(ids))
}

/// One start of `run` with the strategy in `text`, and the file it leaves.
async fn start(db: &Db, session: &Session1, text: &str, from_ns: i64, to_ns: i64) -> Past {
    let (settings, strategy) = settings(session, text, from_ns);
    session.run(db, strategy(), from_ns, to_ns).await;
    left(settings, session.kept.take(), to_ns)
}

/// The same for one that meets the split of `session`, and starts its strategy anew as the command does.
async fn start_split(
    db: &Db,
    session: &mut Session1,
    text: &str,
    from_ns: i64,
    to_ns: i64,
) -> Past {
    let (settings, strategy) = settings(session, text, from_ns);
    let said = session.run(db, strategy(), from_ns, to_ns).await;
    let at_ns = go_on(session, &said, from_ns);
    session.kept.borrow_mut().push(Line::Anew { at_ns });
    session.run(db, strategy(), at_ns, to_ns).await;
    left(settings, session.kept.take(), to_ns)
}

fn settings(
    session: &Session1,
    text: &str,
    from_ns: i64,
) -> (Kept, impl Fn() -> Box<dyn Strategy> + use<>) {
    let spec = spec(text, &session.bars);
    let kept = Kept {
        started_ns: from_ns,
        strategy: "./mine.toml".into(),
        name: spec.name.clone(),
        file: Some(text.into()),
        params: spec.params_label(),
        size: None,
        symbols: spec.symbols.iter().map(ToString::to_string).collect(),
        resolution: session.frame.unwrap_or(TimeFrame::D1).name().into(),
        risk: limits(),
        once: session.once,
        last_fill: None,
        charges: session.charges,
        by_volume: true,
        price_limits: true,
        renamed: Vec::new(),
        max_drawdown_pct: spec.max_drawdown().unwrap(),
    };
    let spec = spec.with_references(Vec::new());
    (kept, move || spec.clone().build().unwrap())
}

fn left(settings: Kept, more: Vec<Line>, to_ns: i64) -> Past {
    let mut lines = vec![Line::Start(Box::new(settings))];
    lines.extend(more);
    lines.push(Line::Stop { at_ns: to_ns });
    // Through JSON, as in the file.
    let lines = lines.iter().map(|l| serde_json::to_string(l).unwrap());
    Past::of(lines.map(|l| serde_json::from_str(&l).unwrap())).unwrap()
}

fn compared(db: &Db, starts: Vec<Past>, bars: &[Bar]) -> Value {
    compared_with(db, starts, bars, Loaded::default())
}

/// With the splits and references of `more`.
fn compared_with(db: &Db, starts: Vec<Past>, bars: &[Bar], more: Loaded) -> Value {
    let paper = db.open();
    let account = Account {
        starting_cash: Default::default(),
        ledger: paper.ledger().clone(),
        made: db.fills(),
        waiting: paper
            .open_orders()
            .unwrap()
            .into_iter()
            .map(|o| o.client_order_id)
            .collect(),
        paper_dividends: Vec::new(),
    };
    let args = Args {
        strategy: starts[0].settings.name.clone(),
        ..Args::default()
    };
    let mut chosen = choose(starts, &args, &account).unwrap();
    chosen.pauses = db.pauses().of(&args.strategy).unwrap();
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
    let loaded = Loaded { prices, ..more };
    let out = compare(&chosen, &account, loaded, Currency::USD).unwrap();
    serde_json::to_value(out).unwrap()
}

/// The orders of `starts` with the reasons that `run` wrote down, in the order of the bars.
fn reasons(starts: &[Past]) -> Vec<(Side, ReasonKind, String)> {
    let orders = starts.iter().flat_map(|s| &s.bars).flat_map(|b| &b.orders);
    let told = |o: &Asked| {
        let reason = o
            .reason
            .clone()
            .unwrap_or_else(|| panic!("no reason: {o:?}"));
        (o.side, reason.kind, reason.text)
    };
    orders.map(told).collect()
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

/// A coin and two shares have other charges, but the account can spend its dollars only once.
#[tokio::test(start_paused = true)]
async fn symbols_with_other_charges_share_the_cash_of_their_currency() {
    let text = "name = \"rise\"\nkind = \"rules\"\norder_qty = \"4\"\n\
                entry = [\"close > open\"]\nexit = [\"close < 1\"]\n";
    let days = us_days(15);
    let first = days[0].open_ts_ns.div_euclid(DAY_NS) * DAY_NS;
    let whole = walk("BTC-USD", 1, (0..21).map(|d| first + d * DAY_NS), DAY_NS);
    let rise_on = |n: usize, len: usize| {
        let mut prices = vec![(100, 100); len];
        prices[n] = (99, 100);
        prices
    };
    // Each buys for 400 of the 1,000 dollars, one after the other, so the last one gets 1 of 4 shares.
    let mut bars = priced("BTC-USD", &whole, &rise_on(8, 21), 0);
    bars.extend(priced(AAPL, &days, &rise_on(8, 15), 0));
    bars.extend(priced("MSFT", &days, &rise_on(10, 15), 0));
    for bar in &mut bars {
        bar.volume = dec!(1000000);
    }
    let db = Db::new("compare-shared-cash");
    db.open()
        .ensure_currency_cash(Money::new(dec!(1000), Currency::USD))
        .unwrap();
    let session = Session1::daily(&bars);
    let past = start(&db, &session, text, after(&days, 4), after(&days, 14)).await;
    let bought: Vec<_> = (db.fills().into_iter())
        .map(|f| (f.instrument, f.fill_qty.as_decimal()))
        .collect();
    let want = [("BTC-USD", dec!(4)), (AAPL, dec!(4)), ("MSFT", dec!(1))];
    assert_eq!(bought, want.map(|(symbol, qty)| (inst(symbol), qty)));

    let out = compared(&db, vec![past], &bars);
    let markets = list(&out, "markets");
    assert_eq!(markets.len(), 1, "{out:#}");
    let market = markets[0];
    assert_eq!(market["in_both"], 3, "{out:#}");
    assert_eq!(market["different_quantity"], 0, "{out:#}");
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
    // The coin pays 0.1%, and the share nothing.
    let charges = |who: &str| -> Decimal {
        let text = market[who]["charges"].as_str().unwrap();
        text.parse().unwrap()
    };
    assert_eq!(charges("run").round_dp(2), dec!(0.40), "{out:#}");
    assert_eq!(charges("backtest").round_dp(2), dec!(0.40), "{out:#}");
}

/// The coin moves on weekends too, on which the basket decides nothing. Both make the same orders at the same
/// charges.
#[tokio::test(start_paused = true)]
async fn a_basket_of_a_coin_and_a_share_trades_as_its_backtest() {
    let text = "name = \"mix\"\nkind = \"rebalance\"\nevery = \"week\"\ndrift = \"0.3%\"\nmin_trade = \"0.01%\"\n\
                [weights]\nAAPL = \"15%\"\n\"BTC-USD\" = \"15%\"\n";
    let days = us_days(25);
    let first = days[0].open_ts_ns.div_euclid(DAY_NS) * DAY_NS;
    let mut bars = walk("BTC-USD", 3, (0..35).map(|d| first + d * DAY_NS), DAY_NS);
    bars.extend(days.iter().cloned());
    for bar in &mut bars {
        bar.volume = dec!(1_000_000_000);
    }
    let db = Db::new("compare-coin-basket");
    let mut session = Session1::daily(&bars);
    session.basket = true;
    // On a Monday morning, when the days of both are over. Between two closes a backtest lacks the price of one.
    let from_ns = first + 7 * DAY_NS + HOUR_NS;
    let past = start(&db, &session, text, from_ns, after(&days, 24)).await;
    let weekend = |ts_ns: i64| (ts_ns.div_euclid(DAY_NS) + 3) % 7 >= 5;
    for fill in db.fills() {
        // What was decided on Friday fills when the coin's Saturday begins.
        let saturday = weekend(fill.ts_ns) && !weekend(fill.ts_ns - DAY_NS);
        assert!(!weekend(fill.ts_ns) || saturday, "{fill:?}");
        let whole = fill.fill_qty.as_decimal().fract().is_zero();
        assert_eq!(whole, fill.instrument == inst(AAPL), "{fill:?}");
    }
    let out = compared(&db, vec![past], &bars);
    let market = &out["markets"][0];
    assert!(market["in_both"].as_u64().unwrap() > 8, "{out:#}");
    assert_eq!(market["different_quantity"], 0, "{out:#}");
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
    assert_eq!(
        market["run"]["charges"], market["backtest"]["charges"],
        "{out:#}"
    );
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

/// `run` buys three old shares before the split, and the prices of the backtest are those of new ones.
async fn through_a_split(tag: &str, (new, old): (i64, i64), held: bool) {
    let mut bars = us_days(30);
    for bar in &mut bars {
        // So much that the size of an order does not move the price.
        bar.volume = dec!(100000000);
    }
    let want = backtest(sma(), &bars);
    // Between a buy and its sale, or between a sale and the next buy. The day must be after the start.
    let before = if held { Side::Buy } else { Side::Sell };
    let pair = want.windows(2).find(|w| {
        let days = |ns| bars.iter().position(|b| b.open_ts_ns == ns).unwrap();
        w[0].1 == before && days(w[0].0) > 5 && days(w[1].0) > days(w[0].0) + 1
    });
    let traded_ns = pair.unwrap()[0].0;
    let day = bars.iter().position(|b| b.open_ts_ns == traded_ns).unwrap() + 1;
    let split = Split {
        instrument: inst(AAPL),
        ex_ns: bars[day].open_ts_ns,
        ratio: SplitRatio::try_new(new.into(), old.into()),
    };
    let mut session = Session1::daily(&bars);
    session.split = Some(split.clone());
    let db = Db::new(&format!("compare-split-{tag}"));
    let past = start_split(&db, &mut session, SMA, after(&bars, 4), after(&bars, 29)).await;
    let made = db.fills();
    assert!(
        made.iter().any(|f| f.ts_ns < split.ex_ns) && made.iter().any(|f| f.ts_ns > split.ex_ns)
    );

    let with = |splits| Loaded {
        splits,
        ..Loaded::default()
    };
    let out = compared_with(&db, vec![past.clone()], &bars, with(vec![split]));
    let market = &out["markets"][0];
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
    assert_eq!(market["in_both"], made.len());
    assert_eq!(market["different_quantity"], 0, "{out:#}");
    let number = |side: &str, key: &str| market[side][key].as_f64().unwrap();
    let gap = number("run", "return_pct") - number("backtest", "return_pct");
    assert!(gap.abs() < 0.02, "{out:#}");
    let price = |side: &str| -> Decimal {
        let price = &market[side]["average_prices"][0]["buy"];
        price.as_str().unwrap().parse().unwrap()
    };
    let gap = (price("run") - price("backtest")).abs();
    assert!(gap < dec!(1), "{out:#}");
    let notes = out["notes"].to_string();
    assert!(
        notes.contains(&format!("was split {new} for {old}")),
        "{notes}"
    );

    // Not knowing the split would make it a difference.
    let out = compared_with(&db, vec![past], &bars, with(Vec::new()));
    let market = &out["markets"][0];
    if held {
        assert_ne!(market["different_quantity"], 0, "{out:#}");
    } else {
        // The account has old shares at old prices.
        let paid = &market["run"]["average_prices"][0]["buy"];
        let paid: Decimal = paid.as_str().unwrap().parse().unwrap();
        assert!(paid > dec!(1500), "{out:#}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_split_of_what_run_holds_is_no_difference() {
    through_a_split("held", (5, 1), true).await;
}

#[tokio::test(start_paused = true)]
async fn a_reverse_split_of_what_run_holds_is_no_difference() {
    through_a_split("reverse", (1, 2), true).await;
}

/// The paper account does not follow this one, because there is nothing to correct in it.
#[tokio::test(start_paused = true)]
async fn a_split_between_two_holdings_is_no_difference() {
    through_a_split("flat", (5, 1), false).await;
}

#[tokio::test(start_paused = true)]
async fn rules_that_look_at_another_symbol_are_tested_with_its_prices() {
    let text = "name = \"follow\"\nkind = \"rules\"\norder_qty = \"3\"\n\
                entry = [\"close of NVDA > sma(2) of NVDA\"]\n\
                exit = [\"close of NVDA < sma(2) of NVDA\"]\n";
    let days = us_days(30);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("NVDA", 6, opens, 13 * HOUR_NS / 2);
    let session = Session1 {
        references: other.clone(),
        ..Session1::daily(&days)
    };
    let db = Db::new("compare-other");
    let past = start(&db, &session, text, after(&days, 4), after(&days, 29)).await;
    let more = Loaded {
        references: other,
        ..Loaded::default()
    };
    let out = compared_with(&db, vec![past], &days, more);
    let market = &out["markets"][0];
    assert!(market["in_both"].as_u64().unwrap() > 3, "{out:#}");
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
}

/// A start of `run --once` just after the close of each of `evenings`, and the file each one leaves.
async fn evenings(db: &Db, session: &mut Session1, text: &str, evenings: &[i64]) -> Vec<Past> {
    session.once = true;
    let mut starts = Vec::new();
    for from_ns in evenings {
        (session.loading_ns, session.decided, session.current) = (0, BTreeMap::new(), false);
        starts.push(start(db, session, text, *from_ns, from_ns + 5 * HOUR_NS).await);
    }
    starts
}

#[path = "stop_order_tests.rs"]
mod stop_orders;

/// The first start decides on a day that ended before it. That day counts as well.
#[tokio::test(start_paused = true)]
async fn starts_once_a_day_made_the_same_trades() {
    const EACH: &str = "name = \"each\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                        exit = [\"close < 1\"]\nexit_after_bars = 2\n";
    let bars = us_days(20);
    let db = Db::new("compare-once");
    let mut session = Session1::daily(&bars);
    let every: Vec<_> = (6..20).map(|n| after(&bars, n)).collect();
    let starts = evenings(&db, &mut session, EACH, &every).await;
    let out = compared(&db, starts, &bars);
    let market = &out["markets"][0];
    assert_eq!(
        (&out["bars"], &out["bars_traded"]),
        (&14.into(), &14.into())
    );
    assert_eq!(market["in_both"], db.fills().len(), "{out:#}");
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
}

#[path = "new_charge_tests.rs"]
mod new_charge;

/// Two evenings without a start.
#[tokio::test(start_paused = true)]
async fn a_day_that_run_once_missed_is_named_as_late() {
    const EACH: &str = "name = \"each\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                        exit = [\"close < 1\"]\nexit_after_bars = 1\n";
    let bars = us_days(20);
    let db = Db::new("compare-once-missed");
    let mut session = Session1::daily(&bars);
    let some = (6..20).filter(|n| ![10, 11].contains(n));
    let some: Vec<_> = some.map(|n| after(&bars, n)).collect();
    let starts = evenings(&db, &mut session, EACH, &some).await;
    let out = compared(&db, starts, &bars);
    assert_eq!(
        (&out["bars"], &out["bars_traded"]),
        (&14.into(), &12.into())
    );
    let missed = list(&out["markets"][0], "only_backtest");
    assert!(!missed.is_empty(), "{out:#}");
    let late = |t: &&Value| {
        t["reason"]
            .as_str()
            .is_some_and(|r| r.contains("too late to trade"))
    };
    assert!(missed.iter().any(late), "{out:#}");
}

/// A run that is started again knows what was paid and when it last sold.
#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_stop_and_the_wait_after_a_sale() {
    const FIXED: &str = "name = \"fixed\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                         exit = [\"close < 1\"]\nstop_loss_pct = \"5\"\ntake_profit_pct = \"10\"\n\
                         wait_after_exit = 3\n";
    let days = us_days(20);
    let mut prices = vec![(100, 100); 20];
    // Bought on day 7, at 100 and the slippage. Day 8 is above the target, so it is sold on day 9.
    prices[8] = (100, 111);
    // Days 9, 10 and 11 do not count, so the next buy is on day 13. Day 15 breaks its stop.
    prices[15] = (100, 94);
    let bars = priced(AAPL, &days, &prices, 0);
    let session = Session1::daily(&bars);
    let want = [7, 9, 13, 16].map(|day| days[day].open_ts_ns);
    // With a start after every day, and with one that stays on.
    for (tag, starts) in [("each", (5..19).collect::<Vec<_>>()), ("one", vec![5])] {
        let db = Db::new(&format!("compare-fixed-{tag}"));
        let mut past = Vec::new();
        for (n, from) in starts.iter().enumerate() {
            let to = starts.get(n + 1).copied().unwrap_or(19);
            past.push(start(&db, &session, FIXED, after(&days, *from), after(&days, to)).await);
        }
        let fills = db.fills();
        let sides: Vec<_> = fills.iter().map(|f| f.side).collect();
        assert_eq!(
            sides,
            [Side::Buy, Side::Sell, Side::Buy, Side::Sell],
            "{tag}"
        );
        for (fill, day) in fills.iter().zip(want) {
            let late = fill.ts_ns - day;
            assert!((0..DAY_NS).contains(&late), "{tag}: {fill:?}");
        }
        let entry = (Side::Buy, ReasonKind::Entry, "close > 0".to_string());
        let sale = |kind, text: &str| (Side::Sell, kind, text.to_string());
        let told = [
            entry.clone(),
            sale(ReasonKind::TakeProfit, "take profit 10%"),
            entry,
            sale(ReasonKind::StopLoss, "stop loss 5%"),
        ];
        // One more buy was asked for on the last day.
        assert_eq!(reasons(&past)[..4], told, "{tag}");
        let out = compared(&db, past, &bars);
        let market = &out["markets"][0];
        assert_eq!(market["in_both"], 4, "{tag}: {out:#}");
        assert!(list(market, "only_run").is_empty(), "{tag}: {out:#}");
        assert!(list(market, "only_backtest").is_empty(), "{tag}: {out:#}");
    }
}

/// A rule on daily bars that looks at weeks, of the share and of the index. Weeks end on a Thursday, begin on a
/// Tuesday or have one day only, and `run` is on all the time, started again within a week, or each evening.
async fn with_weekly_values(tag: &str) {
    const WEEKS: &str = "name = \"weeks\"\nkind = \"rules\"\norder_qty = \"1\"\n\
                         entry = [\"close > close on 1w\", \"close of MSFT > low[1] on 1w of MSFT\"]\n\
                         exit = [{ any_of = [\"close < sma(2) on 1w\", \"close of MSFT < low on 1w of MSFT\"] }]\n";
    let all = us_days(45);
    // The third week lacks its Friday, the fifth its Monday, and of the seventh only the Wednesday is left.
    let holidays = [14, 20, 30, 31, 33, 34];
    let days: Vec<Bar> = (0..)
        .zip(&all)
        .filter(|(n, _)| !holidays.contains(n))
        .map(|(_, b)| b.clone())
        .collect();
    let last = days.len() - 1;
    let other = walk(
        "MSFT",
        11,
        days.iter().map(|b| b.open_ts_ns),
        13 * HOUR_NS / 2,
    );
    let more = || Loaded {
        references: other.clone(),
        ..Loaded::default()
    };
    let db = Db::new(&format!("compare-weeks-{tag}"));
    let mut session = Session1::daily(&days);
    session.references = other.clone();
    let starts = match tag {
        "always" => {
            vec![start(&db, &session, WEEKS, after(&days, 12), after(&days, last)).await]
        }
        "again" => {
            let mut starts = Vec::new();
            for (from, to) in [(12, 16), (16, 23), (23, 28), (28, last)] {
                starts
                    .push(start(&db, &session, WEEKS, after(&days, from), after(&days, to)).await);
            }
            starts
        }
        _ => {
            let every: Vec<_> = (18..last).map(|n| after(&days, n)).collect();
            evenings(&db, &mut session, WEEKS, &every).await
        }
    };
    assert!(db.fills().len() > 3, "{tag}: {:#?}", db.fills());
    let out = compared_with(&db, starts, &days, more());
    let market = &out["markets"][0];
    assert_eq!(market["in_both"], db.fills().len(), "{tag}: {out:#}");
    assert!(list(market, "only_run").is_empty(), "{tag}: {out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{tag}: {out:#}");
}

/// The share is split on `day` of the bars. The week that is still running and those before it are then all in
/// new shares: with old ones among them, the rule would not buy or not sell in the week after.
async fn weekly_values_through_a_split(day: usize) {
    const WEEKS: &str = "name = \"weeks\"\nkind = \"rules\"\norder_qty = \"1\"\n\
                         entry = [\"close > open\", \"close > 0.4 * (high on 1w + low on 1w)\"]\n\
                         exit = [\"close < open\", \"close < 0.6 * (high on 1w + low[1] on 1w)\"]\n";
    let mut bars = us_days(31);
    for bar in &mut bars {
        // So much that the size of an order does not move the price.
        bar.volume = dec!(100_000_000);
    }
    let split = Split {
        instrument: inst(AAPL),
        ex_ns: bars[day].open_ts_ns,
        ratio: SplitRatio::try_new(5.into(), 1.into()),
    };
    let mut session = Session1::daily(&bars);
    session.split = Some(split.clone());
    let db = Db::new(&format!("compare-weeks-split-{day}"));
    let last = bars.len() - 1;
    let past = start_split(
        &db,
        &mut session,
        WEEKS,
        after(&bars, 14),
        after(&bars, last),
    )
    .await;
    let made = db.fills();
    let after_it = made.iter().filter(|f| f.ts_ns > split.ex_ns).count();
    assert!(after_it > 2 && made.len() > after_it, "{day}: {made:#?}");
    let splits = Loaded {
        splits: vec![split],
        ..Loaded::default()
    };
    let out = compared_with(&db, vec![past], &bars, splits);
    let market = &out["markets"][0];
    assert_eq!(market["in_both"], made.len(), "{day}: {out:#}");
    assert!(list(market, "only_run").is_empty(), "{day}: {out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{day}: {out:#}");
}

#[tokio::test(start_paused = true)]
async fn a_split_on_a_monday_changes_no_weekly_value() {
    weekly_values_through_a_split(20).await;
}

#[tokio::test(start_paused = true)]
async fn a_split_within_a_week_changes_no_weekly_value() {
    weekly_values_through_a_split(22).await;
}

#[tokio::test(start_paused = true)]
async fn a_split_on_a_friday_changes_no_weekly_value() {
    weekly_values_through_a_split(24).await;
}

#[tokio::test(start_paused = true)]
async fn a_run_with_weekly_values_that_was_always_on_trades_as_its_backtest() {
    with_weekly_values("always").await;
}

#[tokio::test(start_paused = true)]
async fn a_run_with_weekly_values_that_starts_within_a_week_trades_as_its_backtest() {
    with_weekly_values("again").await;
}

#[tokio::test(start_paused = true)]
async fn evenings_with_weekly_values_trade_as_their_backtest() {
    with_weekly_values("evenings").await;
}

/// Three shares and room for one. The best of a day can come minutes after the others, and `run` waits for it.
#[tokio::test(start_paused = true)]
async fn a_rule_with_room_for_one_share_chooses_as_its_backtest() {
    const ONE: &str = "name = \"one\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > open\"]\n\
                       exit = [\"close < open\"]\nmax_positions = 1\nrank_by = \"return(1)\"\n";
    let days = us_days(25);
    let opens: Vec<_> = days.iter().map(|b| b.open_ts_ns).collect();
    let mut bars = days.clone();
    for (symbol, seed) in [("MSFT", 21), ("NVDA", 5)] {
        bars.extend(walk(symbol, seed, opens.iter().copied(), 13 * HOUR_NS / 2));
    }
    let slow = [
        None,
        Some((AAPL, 7)),
        Some(("NVDA", 25)),
        Some(("NVDA", 50)),
    ];
    for (n, slow) in slow.into_iter().enumerate() {
        for once in [false, true] {
            let db = Db::new(&format!("compare-room-{n}-{once}"));
            let mut session = Session1::daily(&bars);
            session.picks = true;
            session.late_share = slow.map(|(symbol, by)| (inst(symbol), by * MINUTE_NS));
            let starts = if once {
                let every: Vec<_> = (4..24).map(|n| after(&days, n)).collect();
                evenings(&db, &mut session, ONE, &every).await
            } else {
                // An hour after the close every price is there, and the choice is made.
                let hour = |n| after(&days, n) + HOUR_NS;
                let mid = start(&db, &session, ONE, hour(3), hour(14)).await;
                let rest = start(&db, &session, ONE, hour(14), hour(24)).await;
                vec![mid, rest]
            };
            let fills = db.fills();
            let shares: BTreeSet<_> = fills.iter().map(|f| f.instrument.clone()).collect();
            assert!(fills.len() > 6 && shares.len() > 1, "{fills:#?}");
            let sides: Vec<_> = fills.iter().map(|f| f.side).collect();
            assert!(sides.windows(2).all(|two| two[0] != two[1]), "{sides:?}");
            // Chosen after the bars of all shares, or sold at once: both know why.
            let told = reasons(&starts);
            assert!(told.len() >= fills.len(), "{told:?}");
            for (side, kind, text) in told {
                let want = match side {
                    Side::Buy => (ReasonKind::Entry, "close > open"),
                    Side::Sell => (ReasonKind::ExitRule, "close < open"),
                };
                assert_eq!((kind, text.as_str()), want, "{slow:?} {once}");
            }
            let out = compared(&db, starts, &bars);
            let market = &out["markets"][0];
            assert!(
                list(market, "only_run").is_empty(),
                "{slow:?} {once}: {out:#}"
            );
            assert!(
                list(market, "only_backtest").is_empty(),
                "{slow:?} {once}: {out:#}"
            );
        }
    }
}

/// The price of one share comes after the hour that a start waits. The other one is ordered by then, and the next
/// start knows that from the account: its order keeps the place, and is not sent again.
#[tokio::test(start_paused = true)]
async fn the_next_start_knows_which_shares_are_ordered() {
    let days = us_days(12);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let mut bars = days.clone();
    bars.extend(walk("MSFT", 21, opens, 13 * HOUR_NS / 2));
    for (max, cancelled, want) in [
        (2, false, vec![AAPL, "MSFT"]),
        (1, false, vec![AAPL]),
        (1, true, vec!["MSFT"]),
    ] {
        let text = format!(
            "name = \"all\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
             exit = [\"close < 1\"]\nmax_positions = {max}\n"
        );
        let tag = format!("{max}-{cancelled}");
        let db = Db::new(&format!("room-again-{tag}"));
        let mut session = Session1::daily(&bars);
        (session.picks, session.once) = (true, true);
        session.late_share = Some((inst("MSFT"), 3 * HOUR_NS));
        let from = after(&days, 6);
        let build = settings(&session, &text, from).1;
        let (ended, said) = session
            .try_run(&db, build(), from, after(&days, 6) + 2 * HOUR_NS)
            .await;
        assert!(ended.is_err(), "{tag}: {said:#?}");
        let waiting = db.open().open_orders().unwrap();
        assert_eq!(waiting.len(), 1, "{tag}: {said:#?}");
        assert_eq!(waiting[0].instrument, inst(AAPL), "{tag}");
        if cancelled {
            db.open().cancel_order(&waiting[0].client_order_id).unwrap();
        }
        (session.loading_ns, session.decided, session.current) = (0, BTreeMap::new(), false);
        let again = after(&days, 6) + 3 * HOUR_NS;
        let build = settings(&session, &text, again).1;
        let said = session
            .run(&db, build(), again, after(&days, 6) + 6 * HOUR_NS)
            .await;
        let waiting = db.open().open_orders().unwrap();
        let mut ordered: Vec<_> = waiting.iter().map(|o| o.instrument.clone()).collect();
        ordered.sort();
        let want: Vec<_> = want.into_iter().map(inst).collect();
        assert_eq!(ordered, want, "{tag}: {said:#?}");
    }
}

/// The price of one share comes 40 minutes late. `run` stops before that, or finds with it that the share was split.
#[tokio::test(start_paused = true)]
async fn what_run_was_about_to_choose_is_not_lost() {
    const ALL: &str = "name = \"all\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                       exit = [\"close < 1\"]\nmax_positions = 2\n";
    let days = us_days(12);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let mut bars = days.clone();
    bars.extend(walk("MSFT", 21, opens, 13 * HOUR_NS / 2));
    let ordered = |db: &Db| {
        let waiting = db.open().open_orders().unwrap();
        let mut ordered: Vec<_> = waiting.into_iter().map(|o| o.instrument).collect();
        ordered.sort();
        ordered
    };
    let mut session = Session1::daily(&bars);
    session.late_share = Some((inst("MSFT"), 40 * MINUTE_NS));
    (session.picks, session.keeps_days) = (true, true);
    let from = after(&days, 5) + 4 * HOUR_NS;

    let db = Db::new("room-stopped");
    let build = settings(&session, ALL, from).1;
    let said = session.run(&db, build(), from, after(&days, 6)).await;
    assert_eq!(ordered(&db), [], "{said:#?}");
    let told = said
        .iter()
        .filter(|s| s.contains("nothing was bought on the signals of 2026-"));
    assert_eq!(told.count(), 1, "{said:#?}");
    // The day is still open, so `run --once` decides on it.
    let mut once = Session1::daily(&bars);
    (once.picks, once.once) = (true, true);
    let at = after(&days, 6) + 2 * HOUR_NS;
    let build = settings(&once, ALL, at).1;
    let said = once.run(&db, build(), at, at + HOUR_NS).await;
    assert_eq!(ordered(&db), [inst(AAPL), inst("MSFT")], "{said:#?}");

    let db = Db::new("room-split");
    session.no_quotes = true;
    session.split = Some(Split {
        instrument: inst("MSFT"),
        ex_ns: days[6].open_ts_ns,
        ratio: SplitRatio::try_new(5.into(), 1.into()),
    });
    let build = settings(&session, ALL, from).1;
    let said = session
        .run(&db, build(), from, after(&days, 6) + 2 * HOUR_NS)
        .await;
    assert!(said.iter().any(|s| s.starts_with("split ")), "{said:#?}");
    assert_eq!(ordered(&db), [inst(AAPL)], "{said:#?}");
}

/// The price paid is in new shares after a split, on paper and in the backtest.
#[tokio::test(start_paused = true)]
async fn a_split_moves_the_stop_and_the_target_with_the_shares() {
    const BOTH: &str = "name = \"both\"\nkind = \"rules\"\norder_qty = \"10\"\nentry = [\"close > open\"]\n\
                        exit = [\"close < 1\"]\nstop_loss_pct = \"5\"\ntake_profit_pct = \"10\"\n";
    let days = us_days(16);
    for last in [94, 111] {
        let mut prices = vec![(100, 100); 16];
        (prices[6], prices[11]) = ((99, 100), (100, last));
        let bars = priced(AAPL, &days, &prices, 0);
        let split = Split {
            instrument: inst(AAPL),
            ex_ns: bars[9].open_ts_ns,
            ratio: SplitRatio::try_new(5.into(), 1.into()),
        };
        let mut session = Session1::daily(&bars);
        session.split = Some(split.clone());
        let db = Db::new(&format!("compare-split-stop-{last}"));
        let past = start_split(&db, &mut session, BOTH, after(&bars, 4), after(&bars, 15)).await;
        let sides: Vec<_> = db.fills().iter().map(|f| f.side).collect();
        assert_eq!(sides, [Side::Buy, Side::Sell], "{last}");
        let more = Loaded {
            splits: vec![split],
            ..Loaded::default()
        };
        let out = compared_with(&db, vec![past], &bars, more);
        assert_eq!(out["markets"][0]["in_both"], 2, "{last}: {out:#}");
    }
}

const HALVES: &str = "name = \"halves\"\nkind = \"rebalance\"\nevery = \"month\"\nmin_trade = \"0.1%\"\n\
                      [weights]\nAAPL = \"15%\"\nMSFT = \"15%\"\n";

/// Only the start that could not go on is said to have rebalanced.
#[tokio::test(start_paused = true)]
async fn run_once_notes_when_its_basket_begins_again() {
    let days = us_days(16);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let bars = [&days[..], &walk("MSFT", 21, opens, 13 * HOUR_NS / 2)].concat();
    let db = Db::new("compare-anew");
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let mut starts = evenings(
        &db,
        &mut session,
        HALVES,
        &[after(&days, 6), after(&days, 7)],
    )
    .await;
    session.label = "other";
    starts.extend(
        evenings(
            &db,
            &mut session,
            HALVES,
            &[after(&days, 8), after(&days, 9)],
        )
        .await,
    );
    let anew: Vec<_> = starts.iter().map(|p| p.anew_ns.clone()).collect();
    assert_eq!(anew, [vec![], vec![], vec![days[7].open_ts_ns], vec![]]);
}

/// Half of the basket is sold by hand, and it buys that back in April. A backtest knows nothing of it.
#[tokio::test(start_paused = true)]
async fn run_once_is_not_said_to_rebalance_after_each_start() {
    let days = us_days(27);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let bars = [&days[..], &walk("MSFT", 21, opens, 13 * HOUR_NS / 2)].concat();
    let april = days
        .iter()
        .position(|b| b.open_ts_ns > at("2026-04-01T00:00:00Z"));
    let april = april.unwrap();
    for (once, said) in [(true, false), (false, true)] {
        let db = Db::new(&format!("compare-halves-{once}"));
        let mut session = Session1::daily(&bars);
        session.basket = true;
        let mut starts = if once {
            let march: Vec<_> = (6..april).map(|n| after(&days, n)).collect();
            evenings(&db, &mut session, HALVES, &march).await
        } else {
            vec![
                start(
                    &db,
                    &session,
                    HALVES,
                    after(&days, 5),
                    after(&days, april - 1),
                )
                .await,
            ]
        };
        let mut paper = db.open();
        let price = px(dec!(1000));
        let marks = BTreeMap::from([(inst(AAPL), price), (inst("MSFT"), price)]);
        for (n, symbol) in [AAPL, "MSFT"].into_iter().enumerate() {
            let mut sell = order(&format!("cli-{n}"), Side::Sell, 7, None);
            if let OrderIntent::Submit { instrument, .. } = &mut sell {
                *instrument = inst(symbol);
            }
            let (free, usd) = (CostModel::none(), Currency::USD);
            paper
                .execute_order_with_marks(&sell, price, usd, &free, &limits(), &marks)
                .unwrap();
        }
        drop(paper);
        if once {
            let rest: Vec<_> = (april..27).map(|n| after(&days, n)).collect();
            starts.extend(evenings(&db, &mut session, HALVES, &rest).await);
        } else {
            let from = after(&days, april - 1);
            starts.push(start(&db, &session, HALVES, from, after(&days, 26)).await);
        }
        let out = compared(&db, starts, &bars);
        let only = list(&out["markets"][0], "only_run");
        assert!(!only.is_empty(), "{once}: {out:#}");
        let blamed = |t: &&Value| {
            let reason = t["reason"].as_str();
            reason.is_some_and(|r| r.contains("after each start"))
        };
        assert_eq!(only.iter().any(blamed), said, "{once}: {out:#}");
    }
}

/// `run` was started with a broker's charges and later without, and the backtest pays the same.
#[tokio::test(start_paused = true)]
async fn each_start_is_tested_with_the_charges_it_paid() {
    let mut paid = Vec::new();
    for charges in [PriceList::Zerodha, PriceList::Groww] {
        paid.push(tested_with(charges).await);
    }
    // Groww takes brokerage on shares that are kept, and more for a sale.
    assert!(paid[1] > paid[0], "{paid:?}");
}

/// Compares a start with `charges` and one with the usual ones. Returns what `run` paid.
async fn tested_with(charges: PriceList) -> Decimal {
    let opens = us_days(30).into_iter();
    let opens = opens.map(|b| b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS + 225 * MINUTE_NS);
    let mut bars = walk(RELIANCE, 21, opens, 25 * HOUR_NS / 4);
    for bar in &mut bars {
        // So much that the size of an order does not move the price.
        bar.volume = dec!(100000000);
    }
    let db = Db::new(&format!("compare-{charges:?}"));
    let inr = Money::new(dec!(100000), Currency::INR);
    db.open().ensure_currency_cash(inr).unwrap();
    let mut session = Session1::daily(&bars);
    session.charges = charges;
    let first = start(&db, &session, SMA, after(&bars, 4), after(&bars, 15)).await;
    let before = db.fills().len();
    session.charges = PriceList::Usual;
    let second = start(&db, &session, SMA, after(&bars, 15), after(&bars, 29)).await;
    assert!(before > 0 && db.fills().len() > before + 1);

    let out = compared(&db, vec![first, second.clone()], &bars);
    let market = &out["markets"][0];
    assert_eq!(market["in_both"], db.fills().len(), "{out:#}");
    assert_eq!(
        market["run"]["charges"], market["backtest"]["charges"],
        "{out:#}"
    );
    let all: Decimal = db.fills().iter().map(|f| f.fee.amount).sum();
    let paid: Decimal = market["run"]["charges"].as_str().unwrap().parse().unwrap();
    assert_eq!(paid, all);
    assert!(out["notes"].to_string().contains("`charges`"), "{out:#}");
    // One list alone needs no note.
    let out = compared(&db, vec![second], &bars);
    assert!(!out["notes"].to_string().contains("`charges`"), "{out:#}");
    paid
}

/// `run --once` pays the charges in the settings, and the first evening after a change pays the new ones,
/// although its day ended before that start.
#[tokio::test(start_paused = true)]
async fn run_once_pays_the_charges_of_its_settings() {
    const EACH: &str = "name = \"each\"\nkind = \"rules\"\norder_qty = \"3\"\nentry = [\"close > 0\"]\n\
                        exit = [\"close < 1\"]\nexit_after_bars = 1\n";
    let opens = us_days(20).into_iter();
    let opens = opens.map(|b| b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS + 225 * MINUTE_NS);
    let mut bars = walk(RELIANCE, 21, opens, 25 * HOUR_NS / 4);
    for bar in &mut bars {
        bar.volume = dec!(100000000);
    }
    let db = Db::new("once-charges");
    let inr = Money::new(dec!(100000), Currency::INR);
    db.open().ensure_currency_cash(inr).unwrap();
    let mut session = Session1::daily(&bars);
    // An order goes out on every evening: buy, sell, buy ...
    let nights = |n: std::ops::Range<usize>| n.map(|n| after(&bars, n)).collect::<Vec<_>>();
    session.charges = PriceList::Zerodha;
    let mut starts = evenings(&db, &mut session, EACH, &nights(6..11)).await;
    session.charges = PriceList::Usual;
    starts.extend(evenings(&db, &mut session, EACH, &nights(11..18)).await);
    let saved = |of: PriceList| starts.iter().filter(|p| p.settings.charges == of).count();
    assert_eq!((saved(PriceList::Zerodha), saved(PriceList::Usual)), (5, 7));

    let fills = db.fills();
    assert_eq!(fills.len(), 11);
    for (n, fill) in fills.iter().enumerate() {
        let list = if n < 5 {
            PriceList::Zerodha
        } else {
            PriceList::Usual
        };
        let costs = list.for_instrument(&inst(RELIANCE));
        let value = fill.notional(Decimal::ONE).unwrap();
        let fee = costs.charges(fill.side, value).total();
        assert_eq!(fill.fee.amount, fee.round_dp(2), "fill {n}");
    }
    let out = compared(&db, starts, &bars);
    let market = &out["markets"][0];
    assert_eq!(market["in_both"], fills.len(), "{out:#}");
    assert_eq!(
        market["run"]["charges"], market["backtest"]["charges"],
        "{out:#}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_account_and_its_backtest_begin_with_the_chosen_cash() {
    let text = "name = \"rise\"\nkind = \"rules\"\nsize = \"3%\"\n\
                entry = [\"close > open\"]\nexit = [\"close < 1\"]\n";
    let opens = us_days(15).into_iter();
    let opens = opens.map(|b| b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS + 225 * MINUTE_NS);
    let days = walk(RELIANCE, 21, opens, 25 * HOUR_NS / 4);
    let mut prices = vec![(100, 100); 15];
    prices[8] = (99, 100);
    let mut bars = priced(RELIANCE, &days, &prices, 0);
    for bar in &mut bars {
        bar.volume = dec!(1000000);
    }
    let session = Session1::daily(&bars);
    let mut db = Db::new("compare-chosen-cash");
    let chosen = |amount| {
        let mut cash = StartingCash::default();
        cash.choose(Money::new(amount, Currency::INR)).unwrap();
        cash
    };
    db.1 = chosen(dec!(500000));
    let first = start(&db, &session, text, after(&days, 4), after(&days, 10)).await;
    // Another setting later does not change what is there.
    db.1 = chosen(dec!(7000));
    let second = start(&db, &session, text, after(&days, 11), after(&days, 14)).await;
    let bought = db.fills();
    assert_eq!(bought.len(), 1);
    assert_eq!(bought[0].fill_qty.as_decimal(), dec!(150));
    let began = db.open().began_with(Currency::INR).unwrap();
    assert_eq!(began, Some(Money::new(dec!(500000), Currency::INR)));

    let out = compared(&db, vec![first, second], &bars);
    let market = &out["markets"][0];
    assert_eq!(market["currency"], "INR", "{out:#}");
    assert_eq!(market["in_both"], 1, "{out:#}");
    assert_eq!(market["different_quantity"], 0, "{out:#}");
    // Only the charges are lost: far below 1% of 500,000.
    let lost = market["run"]["return_pct"].as_f64().unwrap();
    assert!(lost < 0.0 && lost > -0.1, "{out:#}");
}

const QUICK: &str =
    "name = \"quick\"\nkind = \"sma_cross\"\norder_qty = \"3\"\nfast = 1\nslow = 3\n";

/// The second start of two goes on where the first one stopped.
async fn compared_by(tag: &str, session: Session1, bars: &[Bar], begin: usize) {
    let db = Db::new(&format!("compare-{tag}"));
    let last = bars.len() - 1;
    let soon = |n: usize| bars[n].close_ts_ns + 2 * MINUTE_NS;
    let mid = begin + (last - begin) / 2;
    let first = start(&db, &session, QUICK, soon(begin), soon(mid)).await;
    let second = start(&db, &session, QUICK, soon(mid), soon(last)).await;
    let out = compared(&db, vec![first, second], bars);
    let market = &out["markets"][0];
    assert_eq!(out["resolution"], session.frame.unwrap().name());
    assert_eq!(out["bars"], last - begin, "{out:#}");
    assert_eq!(out["bars_traded"], last - begin, "{out:#}");
    assert!(market["in_both"].as_u64().unwrap() > 2, "{out:#}");
    assert_eq!(market["in_both"], db.fills().len(), "{out:#}");
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");
}

#[tokio::test(start_paused = true)]
async fn hours_are_compared_like_days() {
    let (minutes, hours) = frames::hourly_days(3);
    compared_by("hours", frames::by_hour(&minutes), &hours, 4).await;
}

#[tokio::test(start_paused = true)]
async fn weeks_are_compared_like_days() {
    let days = frames::weekly_days(60);
    let weeks = frames::weeks(&days);
    compared_by("weeks", frames::by_week(&days), &weeks, 3).await;
}

/// A purchase that a person cancelled is not the work of a pause that came later. And a basket that decides some
/// time after the close leaves its purchases out also when the pause began in between.
#[tokio::test(start_paused = true)]
async fn a_pause_is_blamed_only_for_what_it_did() {
    let bars = us_days(30);
    let want = backtest(sma(), &bars);
    let buy = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let db = Db::new("compare-by-hand");
    let session = Session1::daily(&bars);
    let decided = after(&bars, buy - 1) + HOUR_NS;
    let first = start(&db, &session, SMA, after(&bars, 4), decided).await;
    let mut paper = db.open();
    let waiting = paper.open_orders().unwrap();
    paper.cancel_order(&waiting[0].client_order_id).unwrap();
    db.pauses().pause("sma", decided + HOUR_NS).unwrap();
    let last = after(&bars, buy);
    let second = start(&db, &session, SMA, decided + 2 * HOUR_NS, last).await;
    let out = compared(&db, vec![first, second], &bars);
    let only = list(&out["markets"][0], "only_backtest");
    assert_eq!(only[0]["side"], "Buy", "{out:#}");
    assert_eq!(only[0]["reason"], "the order of `run` ended without a fill");

    let (days, bars) = (us_days(25), two_shares());
    let db = Db::new("compare-after-close");
    let mut session = Session1::daily(&bars);
    (session.basket, session.once) = (true, true);
    let evening = after(&days, 9) + 2 * HOUR_NS;
    db.pauses().pause("halves", evening - HOUR_NS).unwrap();
    let mut starts = Vec::new();
    for n in [9, 10] {
        let evening = after(&days, n) + 2 * HOUR_NS;
        starts.push(start(&db, &session, HALVES, evening, evening + HOUR_NS).await);
    }
    let out = compared(&db, starts, &bars);
    let only = list(&out["markets"][0], "only_backtest");
    assert!(!only.is_empty(), "{out:#}");
    for trade in only {
        assert_eq!(trade["reason"], "the strategy was paused then", "{out:#}");
    }
}

/// A purchase that was refused, one that waited when the pause came, and a basket that asked for nothing.
#[tokio::test(start_paused = true)]
async fn a_pause_is_the_reason_of_the_trades_it_left_out() {
    let bars = us_days(30);
    let bought = |out: &Value| {
        let only = list(&out["markets"][0], "only_backtest");
        let buys = only.into_iter().filter(|t| t["side"] == "Buy").cloned();
        buys.collect::<Vec<_>>()
    };
    let want = backtest(sma(), &bars);
    let buy = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    for waits in [false, true] {
        let db = Db::new(&format!("compare-paused-{waits}"));
        let session = Session1::daily(&bars);
        let decided = after(&bars, buy - 1) + HOUR_NS;
        let mut starts = Vec::new();
        let mut from = after(&bars, 4);
        if waits {
            starts.push(start(&db, &session, SMA, from, decided).await);
            from = decided;
        }
        db.pauses().pause("sma", from).unwrap();
        starts.push(start(&db, &session, SMA, from, after(&bars, 29)).await);
        let out = compared(&db, starts, &bars);
        let buys = bought(&out);
        assert!(!buys.is_empty(), "{out:#}");
        for trade in buys {
            assert_eq!(
                trade["reason"], "the strategy was paused then",
                "{waits}: {out:#}"
            );
        }
    }

    let db = Db::new("compare-paused-basket");
    let bars = two_shares();
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let days = us_days(25);
    db.pauses().pause("halves", 1).unwrap();
    let only = start(&db, &session, HALVES, after(&days, 9), after(&days, 14)).await;
    let out = compared(&db, vec![only], &bars);
    let buys = bought(&out);
    assert_eq!(buys.len(), 2, "{out:#}");
    for trade in buys {
        assert_eq!(trade["reason"], "the strategy was paused then", "{out:#}");
    }
}

/// `run` stops on the evening of Thursday, and Friday is a holiday. Nobody can know then that the week is over,
/// so it is not compared.
#[tokio::test(start_paused = true)]
async fn a_week_that_was_not_over_when_run_stopped_is_not_compared() {
    let mut days = frames::weekly_days(40);
    let holiday = at("2026-04-03T13:30:00Z");
    days.retain(|b| b.open_ts_ns != holiday);
    let weeks = frames::weeks(&days);
    let short = weeks
        .iter()
        .position(|w| w.close_ts_ns < holiday && w.close_ts_ns + 3 * DAY_NS > holiday)
        .unwrap();
    let session = frames::by_week(&days);
    let soon = |n: usize| weeks[n].close_ts_ns + 2 * MINUTE_NS;
    let count = async |tag: &str, to: i64| {
        let db = Db::new(&format!("compare-short-week-{tag}"));
        let past = start(&db, &session, QUICK, soon(1), to).await;
        let out = compared(&db, vec![past], &weeks);
        (
            out["bars"].as_u64().unwrap(),
            out["bars_traded"].as_u64().unwrap(),
        )
    };
    let whole = u64::try_from(short - 2).unwrap();
    // The weeks after the start and before the short one, then that one as well.
    assert_eq!(count("thursday", soon(short)).await, (whole, whole));
    let saturday = at("2026-04-04T13:00:00Z");
    assert_eq!(count("saturday", saturday).await, (whole + 1, whole + 1));
}

/// An Indian share that is locked at its price limit on some days.
#[tokio::test(start_paused = true)]
async fn locked_days_are_no_difference_and_an_order_that_only_run_filled_on_one_is_explained() {
    const EACH: &str = "name = \"each\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                        exit = [\"close < 1\"]\nexit_after_bars = 1\n";
    let bars = once_tests::limit_days::locked_days();
    // From here on, a buy meets the upper limit and a sale the lower one.
    let evening = |n: usize| bars[n].close_ts_ns + 40 * MINUTE_NS;
    let db = Db::new("compare-locked");
    let session = Session1::daily(&bars);
    let past = start(&db, &session, EACH, evening(6), evening(17)).await;
    let out = compared(&db, vec![past], &bars);
    let market = &out["markets"][0];
    assert!(db.fills().len() > 5, "{out:#}");
    assert_eq!(market["in_both"], db.fills().len(), "{out:#}");
    assert!(list(market, "only_run").is_empty(), "{out:#}");
    assert!(list(market, "only_backtest").is_empty(), "{out:#}");

    // The source showed `run` a second price on the first locked day, and corrected it later.
    let mut other = bars.clone();
    other[8].high = px(other[8].high.as_decimal() + dec!(0.05));
    let db = Db::new("compare-unlocked");
    let session = Session1::daily(&other);
    let mut past = start(&db, &session, EACH, evening(6), evening(9)).await;
    for limits in [true, false] {
        past.settings.price_limits = limits;
        let out = compared(&db, vec![past.clone()], &bars);
        let text = list(&out["markets"][0], "only_run")[0].to_string();
        let why = "the share was locked at its price limit on that day";
        assert!(text.contains(why), "{out:#}");
        let old = text.contains("which `run` did not look at then");
        assert_eq!(old, !limits, "{out:#}");
    }
}

/// Nobody lets a backtest go on, so later trades are in `run` only.
#[tokio::test(start_paused = true)]
async fn trades_after_a_loss_limit_that_the_user_ended_have_a_reason() {
    const HOLDS: &str = "name = \"three\"\nkind = \"rules\"\norder_qty = \"9\"\nentry = [\"close > 1\"]\n\
                         max_drawdown_pct = \"0.2\"\nexit = [\"close < 1\"]\nexit_after_bars = 3\n";
    let bars = us_days(30);
    let db = Db::new("compare-loss-limit");
    let session = Session1::daily(&bars);
    let first = start(&db, &session, HOLDS, after(&bars, 4), after(&bars, 15)).await;
    let ended = after(&bars, 15);
    assert!(db.pauses().resume("three", ended).unwrap());
    let second = start(&db, &session, HOLDS, ended, after(&bars, 18)).await;
    let out = compared(&db, vec![first.clone(), second.clone()], &bars);
    let market = &out["markets"][0];
    assert!(market["in_both"].as_u64().unwrap() >= 2, "{out:#}");
    let only = list(market, "only_run");
    assert_eq!(only[0]["side"], "Buy", "{out:#}");
    let reason = only[0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("reached max_drawdown_pct before"),
        "{reason}"
    );
    // Another limit in the settings of one start is said.
    let said = |out: &Value| {
        out["notes"]
            .to_string()
            .contains("`max_drawdown_pct` changed")
    };
    assert!(!said(&out), "{out:#}");
    let mut before = first;
    before.settings.max_drawdown_pct = Some(dec!(0.1));
    let out = compared(&db, vec![before, second], &bars);
    assert!(said(&out), "{out:#}");
}
