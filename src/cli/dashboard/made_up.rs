//! The page with made-up shares and numbers, to look at it in a browser without the network and without
//! anybody's holdings. It runs for an hour or until Ctrl+C:
//!
//! `cargo test --bin stockwise dashboard::made_up -- --ignored --nocapture`

use super::*;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal_macros::dec;
use std::collections::BTreeMap as Map;
use stockwise_engine::insights::{Curve, TestFact};
use stockwise_engine::{Answer, CostModel, LogEntry, PaperBackplane, SignalLog};
use stockwise_types::{
    Bar, Currency, Dividend, OrderIntent, OrderType, Price, Qty, RiskLimits, Side, Split,
    SplitRatio, Tick, TimeInForce,
};

const DAY: i64 = 86_400;
/// Symbol, price ten years ago and now, change on the last day in percent, shares and cost of each.
const SHARES: [(&str, f64, f64, f64, i64, f64); 8] = [
    ("DECCANST.NS", 240.0, 610.0, -3.4, 390, 538.3),
    ("MALABAR.NS", 610.0, 1_040.0, 1.2, 106, 883.25),
    ("KAVPAINT.NS", 880.0, 1_420.0, 0.6, 65, 1_360.9),
    ("SAHYADRI.NS", 130.0, 288.0, 1.9, 264, 326.5),
    ("NILGTEA.NS", 320.0, 402.0, -0.4, 144, 335.8),
    ("KONKAN.NS", 460.0, 352.0, -1.0, 116, 291.6),
    ("BRMB", 90.0, 212.0, 0.9, 6, 264.05),
    ("HALC", 140.0, 176.0, -0.3, 5, 188.0),
];

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn symbol(id: &InstrumentId) -> String {
    super::super::report::short(&id.to_string())
}

fn dec(value: f64) -> Decimal {
    Decimal::from_f64(value).unwrap().round_dp(2)
}

/// Ten years of made-up days up to yesterday. The same every time.
fn closes(at: usize, now: i64) -> Vec<(i64, f64)> {
    let (_, first, last, ..) = SHARES[at];
    let today = now / DAY;
    let days: Vec<i64> = ((today - 3_950)..today)
        .filter(|day| !matches!((day + 4).rem_euclid(7), 0 | 6))
        .collect();
    let mut seed = 7_919 * (at as u64 + 3);
    let mut steps: Vec<f64> = days
        .iter()
        .map(|_| {
            let mut sum = 0.0;
            for _ in 0..4 {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                sum += (seed >> 33) as f64 / (1_u64 << 31) as f64 - 0.5;
            }
            sum * 0.026
        })
        .collect();
    let miss = ((last / first).ln() - steps.iter().sum::<f64>()) / steps.len() as f64;
    steps.iter_mut().for_each(|step| *step += miss);
    let mut price = first;
    let each = days.into_iter().zip(steps).map(|(day, step)| {
        price *= step.exp();
        (day, price)
    });
    each.collect()
}

fn open_ns(id: &InstrumentId, day: i64) -> i64 {
    let hour = if symbol(id).ends_with(".NS") {
        13_500
    } else {
        52_200
    };
    (day * DAY + hour) * 1_000_000_000
}

fn history(id: &InstrumentId, now: i64) -> History {
    let Some(at) = SHARES.iter().position(|s| s.0 == symbol(id)) else {
        return History::default();
    };
    let days = closes(at, now);
    let bars = days.iter().map(|(day, close)| {
        let close = Price::try_new(dec(*close)).unwrap();
        Bar {
            instrument: id.clone(),
            open_ts_ns: open_ns(id, *day),
            close_ts_ns: open_ns(id, *day) + 22_500_000_000_000,
            open: close,
            high: close,
            low: close,
            close,
            volume: dec!(1000000),
        }
    });
    let ago = |days: i64| open_ns(id, now / DAY - days);
    History {
        bars: bars.collect(),
        dividends: [120, 485, 850]
            .map(|days| Dividend {
                instrument: id.clone(),
                ex_ns: ago(days),
                amount: dec!(4.5),
            })
            .to_vec(),
        splits: if at == 1 {
            vec![Split {
                instrument: id.clone(),
                ex_ns: ago(300),
                ratio: SplitRatio::try_new(dec!(2), dec!(1)),
            }]
        } else {
            Vec::new()
        },
        ..History::default()
    }
}

/// The daily prices of the made-up shares and of an index fund.
struct MadeUp(i64);

#[async_trait::async_trait]
impl MarketFeed for MadeUp {
    fn id(&self) -> &str {
        "made up"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::NotFound(id.to_string()))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(Vec::new())
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        // The funds move like one of the shares, and a little less.
        let like = match symbol(id).as_str() {
            returns::FUND => 2,
            "^SP500TR" => 6,
            _ => {
                let mut all = history(id, self.0);
                let asked = from_ns..=to_ns;
                all.bars.retain(|b| asked.contains(&b.open_ts_ns));
                all.dividends.retain(|d| asked.contains(&d.ex_ns));
                all.splits.retain(|s| asked.contains(&s.ex_ns));
                return Ok(all);
            }
        };
        let mut fund = history(&SHARES[like].0.parse().unwrap(), self.0);
        fund.dividends.clear();
        fund.splits.clear();
        for bar in &mut fund.bars {
            let close = bar.close.as_decimal() / dec!(5) + dec!(90);
            bar.close = Price::try_new(close.round_dp(2)).unwrap();
            (bar.low, bar.high, bar.open) = (bar.close, bar.close, bar.close);
        }
        Ok(fund)
    }
}

fn quotes(now: i64) -> Vec<Row> {
    let row = |name: &str, last: Decimal, pct: f64, age: i64| {
        let id: InstrumentId = name.parse().unwrap();
        Row {
            id: id.to_string(),
            symbol: id.symbol().into(),
            venue: "yahoo".into(),
            last: Some(last),
            prev: Some((last / dec(100.0 + pct) * dec!(100)).round_dp(2)),
            ts_ns: Some((now - age) * 1_000_000_000),
            fetched_at: now,
            ..Row::default()
        }
    };
    let shares = SHARES.iter().map(|s| row(s.0, dec(s.2), s.3, 150));
    let others = [
        row("USDINR=X", dec!(90.12), 0.1, 240),
        row("^NSEI", dec!(25465.2), 0.2, 60),
        row("^GSPC", dec!(7307.58), 0.3, 60),
    ];
    shares.chain(others).collect()
}

/// Made-up trades of each share, as an import saves them.
fn save_trades(folder: &Path, now: i64) {
    let day = |ago: i64| {
        let day = now / DAY - ago;
        NaiveDate::from_epoch_days(i32::try_from(day).unwrap()).unwrap()
    };
    let mut trades = Vec::new();
    for (at, (symbol, .., qty, _)) in SHARES.iter().take(6).enumerate() {
        let days = closes(at, now);
        for (n, (ago, side, quarters)) in [(700, "buy", 3), (260, "buy", 2), (80, "sell", 1)]
            .into_iter()
            .enumerate()
        {
            let wanted = now / DAY - ago;
            let (_, price) = days.iter().rfind(|(day, _)| *day <= wanted).unwrap();
            let (qty, price) = (Decimal::from(qty * quarters) / dec!(4), dec(*price));
            // The second share was split after the first trade.
            let (qty, price) = if at == 1 && n == 0 {
                (qty / dec!(2), price * dec!(2))
            } else {
                (qty, price)
            };
            trades.push(serde_json::json!({
                "id": format!("{at}-{n}"), "date": day(ago), "time": null, "side": side, "isin": "INE000A00001",
                "symbol": symbol, "name": "Made up", "exchange": "NSE", "quantity": qty, "price": price,
                "value": qty * price, "currency": "INR", "charges": null,
            }));
        }
    }
    std::fs::create_dir_all(folder).unwrap();
    let file = serde_json::json!({"format": 1, "broker": "groww", "trades": trades});
    std::fs::write(folder.join("groww-trades.json"), file.to_string()).unwrap();
}

fn save_signals(path: &Path, now: i64) {
    let log = SignalLog::open(path).unwrap();
    for (rule, settings, every) in [
        ("trend", "sma_cross fast=10 slow=30", 47),
        ("dip-buyer", "rsi_reversion low=32", 71),
    ] {
        for (at, share) in SHARES.iter().enumerate().take(6) {
            let days = closes(at, now);
            let mut held = false;
            for (day, close) in days.iter().skip(days.len() - 600 + at * 5).step_by(every) {
                held = !held;
                let day = NaiveDate::from_epoch_days(i32::try_from(*day).unwrap()).unwrap();
                let entry = LogEntry {
                    made_at_ns: now * 1_000_000_000,
                    day,
                    since: Some(day),
                    instrument: share.0.parse().unwrap(),
                    currency: Currency::INR,
                    answer: if held { Answer::Enter } else { Answer::Exit },
                    close: dec(*close),
                    official_close: true,
                    source: "yahoo".into(),
                    strategy: rule.into(),
                    settings: settings.into(),
                    settings_hash: rule.into(),
                    version: "0.9.0".into(),
                };
                log.add(&entry).unwrap();
            }
        }
    }
}

const TREND: &str =
    "name = \"trend\"\nkind = \"sma_cross\"\norder_qty = \"60\"\nfast = 10\nslow = 30\n";
const DIPS: &str = "name = \"dip-buyer\"\nkind = \"rules\"\norder_qty = \"90\"\nentry = [\"close < lowest(10)[1]\"]\nexit = [\"close > sma(20)\"]\n";
const TOP: &str = "name = \"monthly-top\"\nkind = \"rebalance\"\nevery = \"month\"\ntop = 2\nrank_by = \"return(60)\"\nhold_if = [\"close > sma(100)\"]\nscreen = true\n";
const US: &str = "name = \"us breakout\"\nkind = \"breakout\"\norder_qty = \"20\"\nlookback = 20\n";

/// Four strategies with their trades, the newest days of whose prices are not saved yet.
fn save_strategies(path: &Path, vault: &Path, now: i64) {
    let bars: Vec<Bar> = SHARES
        .iter()
        .flat_map(|share| history(&share.0.parse().unwrap(), now).bars)
        .collect();
    let today = now / DAY;
    let ago = |days: i64| (today - days) * DAY * 1_000_000_000;
    let (india, us) = (&SHARES.map(|s| s.0)[..6], &SHARES.map(|s| s.0)[6..]);
    let long = [india[0], india[1], india[3]];
    let on = |text, symbols, from: i64, off| practice::Practice {
        text,
        symbols,
        from_ns: ago(from),
        off,
    };
    let off: Vec<i64> = (today - 61..today - 54).collect();
    let all = [
        on(TREND, &india[2..3], 420, &[][..]),
        on(DIPS, &india[4..], 260, &off[..]),
        on(TOP, &long, 190, &[][..]),
        on(US, us, 30, &[][..]),
    ];
    practice::practise(path, &all, &bars);
    let vault = stockwise_vault::Vault::open(vault).unwrap();
    let daily = stockwise_vault::SegmentKind::Bars1d;
    for share in SHARES {
        let id: InstrumentId = share.0.parse().unwrap();
        let own = bars.iter().filter(|b| b.instrument == id);
        let own: Vec<Bar> = own.filter(|b| b.open_ts_ns < ago(9)).cloned().collect();
        let last = own.last().unwrap().open_ts_ns;
        vault.write_bars(&id, daily, &own).unwrap();
        vault
            .add_coverage(&id, daily, own[0].open_ts_ns, last)
            .unwrap();
    }
}

fn save_paper(path: &Path) {
    let mut paper = PaperBackplane::open(path).unwrap();
    let limits = RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    };
    let price = |share: &(&str, f64, f64, f64, i64, f64)| {
        (
            share.0.parse().unwrap(),
            Price::try_new(dec(share.2)).unwrap(),
        )
    };
    let mut marks: Map<InstrumentId, Price> = SHARES.iter().map(price).collect();
    for (name, qty, price) in [
        ("KAVPAINT.NS", dec!(34), dec!(1389)),
        ("NILGTEA.NS", dec!(120), dec!(398)),
    ] {
        let instrument: InstrumentId = name.parse().unwrap();
        let price = Price::try_new(price).unwrap();
        let order = OrderIntent::Submit {
            client_order_id: format!("made-up-{name}"),
            instrument: instrument.clone(),
            side: Side::Buy,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        marks.insert(instrument, price);
        paper
            .execute_order_with_marks(
                &order,
                price,
                Currency::INR,
                &CostModel::none(),
                &limits,
                &marks,
            )
            .unwrap();
    }
    paper
        .set_note(
            "made-up-KAVPAINT.NS",
            "Small on purpose: results come out next week.",
        )
        .unwrap();
}

fn save_test(path: &Path, now: i64) {
    let curve = |name: &str, at: usize, scale: f64| {
        let days = closes(at, now);
        let days = &days[days.len() - 1_250..];
        let start = days[0].1;
        let points = days.iter().step_by(8);
        Curve {
            name: name.into(),
            points: points
                .map(|(day, p)| (day * DAY, (p / start - 1.0) * 100.0 * scale))
                .collect(),
        }
    };
    let curves = vec![
        curve("trend", 2, 0.3),
        curve("Buy and hold", 2, 1.0),
        curve("Nifty 50", 1, 1.0),
    ];
    let end = |n: usize| curves[n].points.last().unwrap().1;
    let fact = TestFact {
        strategy: "trend".into(),
        symbols: vec!["KAVPAINT.NS".into()],
        from: "2022-01-03".into(),
        to: "2026-12-30".into(),
        tested_at: now - 9 * 3_600,
        return_pct: end(0),
        hold_pct: Some(end(1)),
        index: Some(("Nifty 50".into(), end(2))),
        invested_pct: Some(48.0),
        falls_pct: Some((-11.6, -25.5)),
        pbo: Some(0.57),
        no_trades: None,
        note: None,
        command: "stockwise backtest ./trend.toml --symbols KAVPAINT.NS --cpcv".into(),
        larger: String::new(),
        curves,
    };
    std::fs::write(path, serde_json::to_vec(&fact).unwrap()).unwrap();
}

/// Backtests that really ran, on made-up prices of five years.
fn save_tests(log: &TestLog, now: i64) {
    use backtests_page::tests::{cross, make};
    let feed = |name: &str| -> Vec<Bar> {
        let id: InstrumentId = name.parse().unwrap();
        let bars = history(&id, now).bars;
        bars[bars.len() - 1_250..].to_vec()
    };
    let all = |names: &[&str]| names.iter().map(|name| feed(name)).collect::<Vec<_>>();
    // The index of these prices is a share under another name.
    let index = || {
        let mut bars = feed("MALABAR.NS");
        for bar in &mut bars {
            bar.instrument = "^NSEI".parse().unwrap();
        }
        Some(bars)
    };
    let dips = "name = \"dip-buyer\"\nkind = \"rsi_reversion\"\nperiod = 14\noversold = 32.0\noverbought = 55.0\nsize = \"30%\"\n";
    let high = "name = \"new-high\"\nkind = \"breakout\"\nlookback = 50\nsize = \"95%\"\n";
    let hour = 3_600;
    let days = |n: i64| now - n * DAY;
    make(log, high, &all(&["DECCANST.NS"]), index(), false, days(11));
    let grid = make(
        log,
        &cross("trend", 20, 100, "size = \"30%\""),
        &all(&["KONKAN.NS"]),
        index(),
        false,
        days(9),
    );
    let others: Vec<_> = (1..27)
        .map(|n| {
            let mut one = grid.clone();
            one.settings_hash = format!("grid {n}");
            one.results.as_mut().unwrap().return_pct += f64::from(n) * 1.7 - 24.0;
            one
        })
        .collect();
    log.add(&others).unwrap();
    make(log, high, &all(&["KONKAN.NS"]), index(), true, days(4));
    let three = all(&["MALABAR.NS", "DECCANST.NS", "KONKAN.NS"]);
    make(log, dips, &three, index(), true, days(3));
    let three = all(&["KAVPAINT.NS", "NILGTEA.NS", "SAHYADRI.NS"]);
    let slow = cross("trend", 20, 100, "size = \"30%\"");
    make(log, &slow, &three, index(), false, now - 22 * hour);
    let fast = cross("trend", 10, 30, "size = \"30%\"");
    make(log, &fast, &three, index(), true, now - 21 * hour);
}

#[tokio::test]
#[ignore = "serves a page to look at"]
async fn a_page_to_look_at() {
    let dir = std::env::temp_dir().join(format!("stockwise-made-up-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut settings = String::from("currency = \"INR\"\n");
    for (symbol, .., qty, cost) in SHARES {
        settings +=
            &format!("[[lots]]\nsymbol = \"{symbol}\"\nqty = \"{qty}\"\nunit_cost = \"{cost}\"\n");
    }
    settings += "[[groups]]\nname = \"Long term\"\nwatch = [\"DECCANST.NS\", \"KAVPAINT.NS\", \"NILGTEA.NS\", \"BRMB\"]\n";
    settings +=
        "[[groups]]\nname = \"Small bets\"\nwatch = [\"KONKAN.NS\", \"SAHYADRI.NS\", \"HALC\"]\n";
    let config = dir.join("stockwise.toml");
    std::fs::write(&config, settings).unwrap();
    let time = now();
    save_trades(&dir.join("holdings"), time);
    save_signals(&dir.join("signals.db"), time);
    save_strategies(&dir.join("paper.db"), &dir.join("vault"), time);
    save_paper(&dir.join("paper.db"));
    save_test(&dir.join("last-backtest.json"), time);
    save_tests(&TestLog::beside(&dir.join("paper.db")), time);
    tests::save_proposals(&dir.join("paper.db"), time);
    let app = App {
        fetch: Arc::new(|_, _, now| Box::pin(async move { Ok(quotes(now)) })),
        look: Arc::new(|_| Box::pin(async {})),
        saved: Arc::new(|_| Vec::new()),
        last_test: dir.join("last-backtest.json"),
        tested: TestLog::beside(&dir.join("paper.db")),
        paper: dir.join("paper.db"),
        vault: dir.join("vault"),
        signals: dir.join("signals.db"),
        screens_db: dir.join("screens.db"),
        trades: Ok(dir.join("holdings")),
        past: Arc::new(|id, now| {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                Ok(history(&id, now))
            })
        }),
        earn: Arc::new(|folder, _, now| {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let now_ns = now * 1_000_000_000;
                let list = Some(PriceList::Groww);
                returns::report_daily(&MadeUp(now), &folder, now_ns, list).await
            })
        }),
        study: Arc::new(|cfg, account, vault, now| {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let now_ns = now * 1_000_000_000;
                strategies::study(&MadeUp(now), &cfg, &account, &vault, now_ns).await
            })
        }),
        ..App::new(Some(config), WorkspaceConfig::default())
    };
    let listener = server::listen(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = server::new_key().unwrap();
    println!("http://127.0.0.1:{port}/k/{key}/");
    let routes = server::router(Arc::new(app), key, port);
    let served = async { axum::serve(listener, routes).await };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3_600), served).await;
    let _ = std::fs::remove_dir_all(&dir);
}
