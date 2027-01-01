//! Made-up shares. The numbers are worked out by hand next to each case.

use super::super::tests::Folder;
use super::super::{FORMAT, Holding, Snapshot, snapshot_path, write_json};
use super::*;
use async_trait::async_trait;
use chrono::DateTime;
use rust_decimal_macros::dec;
use stockwise_engine::PriceList;
use stockwise_types::{Bar, SessionState, Tick};
use stockwise_venues::{History, VenueError};

/// Tuesday, noon in India.
const NOW: &str = "2026-12-22T06:30:00Z";

fn at(time: &str) -> i64 {
    let time = DateTime::parse_from_rfc3339(time).unwrap();
    time.timestamp_nanos_opt().unwrap()
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse::<InstrumentId>().unwrap().canonical()
}

/// Answers with these prices, each from a time, and with splits. Every other share fails.
#[derive(Default)]
struct Feed {
    prices: Vec<(&'static str, Decimal, &'static str)>,
    splits: Vec<(&'static str, &'static str, Decimal, Decimal)>,
    /// The source has prices and does not answer about splits.
    no_history: bool,
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "made-up"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        let found = self
            .prices
            .iter()
            .find(|(symbol, ..)| *symbol == id.symbol());
        let (_, last, time) = found.ok_or(VenueError::Disconnected("no connection".into()))?;
        Ok(Tick {
            instrument: id.clone(),
            ts_ns: at(time),
            last: Price::try_new(*last).unwrap(),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!("a preview asks for a range")
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        if self.no_history {
            return Err(VenueError::Disconnected("no connection".into()));
        }
        let own = self
            .splits
            .iter()
            .filter(|(symbol, ..)| *symbol == id.symbol());
        let splits = own.map(|(_, day, new, old)| Split {
            instrument: id.clone(),
            ex_ns: at(&format!("{day}T03:45:00Z")),
            ratio: SplitRatio::try_new(*new, *old),
        });
        let price = Price::try_new(dec!(1)).unwrap();
        Ok(History {
            bars: vec![Bar {
                instrument: id.clone(),
                open_ts_ns: at("2026-12-21T03:45:00Z"),
                close_ts_ns: at("2026-12-21T10:00:00Z"),
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1),
            }],
            splits: splits
                .filter(|s| (from_ns..=to_ns).contains(&s.ex_ns))
                .collect(),
            ..History::default()
        })
    }
}

fn save(folder: &Folder, broker: Broker, shares: &[(&str, Decimal)]) {
    let holding = |(symbol, quantity): &(&str, Decimal)| Holding {
        isin: "INE000A00005".into(),
        symbol: (*symbol).into(),
        name: "MADE UP LIMITED".into(),
        quantity: *quantity,
        average_price: dec!(1),
    };
    let snapshot = Snapshot {
        format: FORMAT,
        broker,
        as_of: Some("2026-12-15".parse().unwrap()),
        holdings: shares.iter().map(holding).collect(),
        left_out: Vec::new(),
    };
    write_json(&snapshot_path(&folder.saved(), broker), &snapshot).unwrap();
}

fn bought(folder: &Folder, broker: Broker, trades: &[(&str, &str, Side, Decimal)]) {
    let trade = |(n, (symbol, day, side, quantity)): (usize, &(&str, &str, Side, Decimal))| Trade {
        id: n.to_string(),
        date: day.parse().unwrap(),
        time: None,
        side: *side,
        isin: "INE000A00005".into(),
        symbol: (*symbol).into(),
        name: "MADE UP LIMITED".into(),
        exchange: "NSE".into(),
        quantity: *quantity,
        price: dec!(1),
        value: *quantity,
        currency: "INR".into(),
        charges: None,
    };
    let trades: Vec<Trade> = trades.iter().enumerate().map(trade).collect();
    trades::save(&folder.saved(), broker, &trades).unwrap();
}

fn args(max_weight: Option<&str>, target: Option<PathBuf>) -> RebalanceArgs {
    RebalanceArgs {
        max_weight: max_weight.map(Into::into),
        target,
        cash: None,
        drift: None,
    }
}

/// Every file below `dir` with what is in it.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all.extend(files(&path));
        } else {
            all.insert(path.clone(), std::fs::read(path).unwrap());
        }
    }
    all
}

async fn see(folder: &Folder, feed: Feed, args: &RebalanceArgs) -> Result<Preview> {
    let before = files(&folder.0);
    let cfg = WorkspaceConfig::default();
    let seen = preview(&Arc::new(feed), &folder.saved(), args, &cfg, at(NOW)).await;
    assert_eq!(files(&folder.0), before, "a preview changes no file");
    seen
}

/// 100 x 500, 50 x 400 and 300 x 100: together 1,00,000.
fn three() -> Feed {
    let price = |symbol, price| (symbol, price, NOW);
    Feed {
        prices: vec![
            price("ALPHA.NS", dec!(500)),
            price("BETA.NS", dec!(400)),
            price("GAMMA.NS", dec!(100)),
        ],
        splits: Vec::new(),
        no_history: false,
    }
}

const THREE: [(&str, Decimal); 3] = [
    ("ALPHA.NS", dec!(100)),
    ("BETA.NS", dec!(50)),
    ("GAMMA.NS", dec!(300)),
];

fn line<'a>(seen: &'a Preview, symbol: &str) -> &'a Line {
    seen.plan
        .shares
        .iter()
        .find(|line| line.symbol == symbol)
        .unwrap()
}

/// The money that was there is the money that is there, less the costs.
fn adds_up(plan: &Plan) {
    let after = plan
        .shares
        .iter()
        .filter_map(|l| Some(l.quantity_after * l.price?));
    let after: Decimal = after.sum::<Decimal>() + plan.cash_left;
    assert_eq!(after, plan.total - plan.fees - plan.slippage);
    assert!(plan.cash_left >= Decimal::ZERO, "{plan:#?}");
    for line in &plan.shares {
        assert!(line.change.fract().is_zero() && line.quantity_after >= Decimal::ZERO);
    }
}

#[tokio::test]
async fn a_highest_weight_sells_only_what_is_above_it() {
    let folder = Folder::new("rebalance-most");
    save(&folder, Broker::Groww, &THREE);
    let seen = see(&folder, three(), &args(Some("40%"), None))
        .await
        .unwrap();
    adds_up(&seen.plan);
    assert_eq!(line(&seen, "ALPHA.NS").weight_pct, Some(dec!(50)));
    // 40% of 1,00,000 are 80 shares. The charges make the whole smaller, so it takes one more.
    let [sale] = &seen.plan.trades[..] else {
        panic!("{:#?}", seen.plan.trades)
    };
    assert_eq!((sale.side, sale.quantity), ("sell", dec!(21)));
    let after = line(&seen, "ALPHA.NS");
    assert_eq!(after.quantity_after, dec!(79));
    assert!(after.weight_after_pct.unwrap() <= dec!(40));
    // 21 x 499.75 are 10,494.75. Brokerage 10.49, STT 10.49, the exchange 0.32, SEBI 0.01, GST 1.95 and 23.60 for
    // the sale of one share on one day.
    assert_eq!(sale.charges.dp, dec!(23.60));
    assert_eq!(sale.fees, dec!(46.87));
    let model = PriceList::Groww.for_instrument(&id("ALPHA.NS"));
    let price = Price::try_new(dec!(499.75)).unwrap();
    let on_a_note = model.compute_fees(
        Side::Sell,
        price,
        Qty::new(dec!(21)),
        Decimal::ONE,
        Currency::INR,
    );
    assert_eq!(sale.fees, on_a_note.amount);
    assert_eq!(seen.plan.slippage, dec!(5.25));
    assert_eq!(seen.plan.cash_left, dec!(10447.88));
    for symbol in ["BETA.NS", "GAMMA.NS"] {
        assert_eq!(
            (line(&seen, symbol).change, &line(&seen, symbol).note),
            (dec!(0), &None)
        );
    }
    let shown = text(&seen, None);
    for part in [
        NO_ORDER,
        "no share above 40%",
        "46.87",
        "no advice",
        "ALPHA.NS at Groww: not known",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(
        !shown.contains("MADE UP") && !shown.contains("INE000A"),
        "{shown}"
    );
}

#[tokio::test]
async fn weights_of_a_file_sell_and_buy_with_what_the_sales_bring() {
    let folder = Folder::new("rebalance-weights");
    save(&folder, Broker::Groww, &THREE);
    let file = folder.0.join("target.toml");
    let weights = "[weights]\n\"ALPHA.NS\" = \"30%\"\n\"BETA.NS\" = \"40%\"\n";
    let basket = format!("name = \"b\"\nkind = \"rebalance\"\nevery = \"month\"\n{weights}");
    let mut plans = Vec::new();
    for text in [weights, &basket] {
        std::fs::write(&file, text).unwrap();
        let seen = see(&folder, three(), &args(None, Some(file.clone())))
            .await
            .unwrap();
        adds_up(&seen.plan);
        plans.push(seen.plan.clone());
        let changes: Vec<_> = ["ALPHA.NS", "BETA.NS", "GAMMA.NS"]
            .map(|s| line(&seen, s).change)
            .into();
        // 60 x 500 would be 30%, and 100 x 400 are 40%. The sale of 41 brings 20,500, less its costs, and with them
        // the whole is a little less, so 49 shares are bought.
        assert_eq!(changes, [dec!(-41), dec!(49), dec!(0)]);
        let left = line(&seen, "GAMMA.NS").note.as_deref().unwrap();
        assert!(left.contains("not in the file"), "{left}");
        assert!(line(&seen, "BETA.NS").note.is_none());
    }
    assert_eq!(
        plans[0], plans[1],
        "a basket strategy and its table alone say the same"
    );
}

#[tokio::test]
async fn new_money_reaches_the_target_without_a_sale() {
    let folder = Folder::new("rebalance-cash");
    save(&folder, Broker::Groww, &THREE);
    let file = folder.0.join("target.toml");
    let text = "[weights]\n\"ALPHA.NS\" = \"30%\"\n\"BETA.NS\" = \"40%\"\n\"GAMMA.NS\" = \"20%\"\n\"DELTA.NS\" = \"10%\"\n";
    std::fs::write(&file, text).unwrap();
    let mut args = args(None, Some(file));
    let feed = || {
        let mut feed = three();
        feed.prices.push(("DELTA.NS", dec!(1500), NOW));
        feed
    };
    for (cash, enough) in [
        (dec!(70000), true),
        (dec!(20000), false),
        (dec!(900), false),
        (dec!(50), false),
    ] {
        args.cash = Some(cash);
        let seen = see(&folder, feed(), &args).await.unwrap();
        adds_up(&seen.plan);
        assert_eq!(
            (seen.plan.sold, seen.plan.total),
            (dec!(0), dec!(100000) + cash)
        );
        assert!(
            seen.plan
                .trades
                .iter()
                .all(|t| t.side == "buy" && t.ages.is_none())
        );
        assert!(seen.plan.bought <= cash);
        if enough {
            // Of 1,70,000: ALPHA 51,000, BETA 68,000, GAMMA 34,000, DELTA 17,000. Each one share or less below.
            for (symbol, whole) in [
                ("ALPHA.NS", 51000),
                ("BETA.NS", 68000),
                ("GAMMA.NS", 34000),
                ("DELTA.NS", 17000),
            ] {
                let line = line(&seen, symbol);
                let short = Decimal::from(whole) - line.quantity_after * line.price.unwrap();
                assert!(
                    short >= dec!(0) && short < line.price.unwrap() + dec!(100),
                    "{line:?}"
                );
            }
        } else {
            // What is left buys no more of any share that is below its target.
            for line in seen
                .plan
                .shares
                .iter()
                .filter(|l| l.weight_after_pct < l.target_pct)
            {
                assert!(
                    line.price.unwrap() + dec!(30) > seen.plan.cash_left,
                    "{line:?} {}",
                    seen.plan.cash_left
                );
            }
            let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
            assert!(note.contains("sells nothing"), "{note}");
        }
    }
}

#[tokio::test]
async fn drift_leaves_alone_what_is_close_and_what_is_dear() {
    let folder = Folder::new("rebalance-drift");
    save(&folder, Broker::Groww, &THREE);
    let mut close = args(Some("45%"), None);
    close.drift = Some("5%".into());
    let seen = see(&folder, three(), &close).await.unwrap();
    assert!(seen.plan.trades.is_empty());
    assert_eq!((seen.plan.fees, seen.plan.cash_left), (dec!(0), dec!(0)));
    let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
    assert!(
        note.contains("left alone") && note.contains("5 points"),
        "{note}"
    );
    assert!(text(&seen, None).contains("No trade is needed"));

    // Three shares for 1,500 cost about 30, which is 2%.
    let mut dear = args(Some("49%"), None);
    let sold = see(&folder, three(), &dear).await.unwrap();
    assert_eq!(sold.plan.trades.len(), 1);
    dear.drift = Some("0.5%".into());
    let seen = see(&folder, three(), &dear).await.unwrap();
    assert!(seen.plan.trades.is_empty(), "{:#?}", seen.plan);
    assert_eq!(seen.plan.left_out.len(), 1);
    let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
    assert!(note.contains("more than 1%"), "{note}");
}

#[tokio::test]
async fn a_sale_that_costs_more_than_it_brings_is_left_out() {
    let folder = Folder::new("rebalance-tiny");
    save(
        &folder,
        Broker::Groww,
        &[("ALPHA.NS", dec!(2)), ("BETA.NS", dec!(1))],
    );
    let feed = Feed {
        prices: vec![("ALPHA.NS", dec!(3), NOW), ("BETA.NS", dec!(3), NOW)],
        splits: Vec::new(),
        no_history: false,
    };
    let seen = see(&folder, feed, &args(Some("50%"), None)).await.unwrap();
    assert!(seen.plan.trades.is_empty(), "{:#?}", seen.plan);
    assert_eq!(
        (seen.plan.cash_left, seen.plan.left_out.len()),
        (dec!(0), 1)
    );
    let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
    assert!(note.contains("costs more than it brings"), "{note}");
}

#[tokio::test]
async fn each_broker_charges_its_own_part_of_a_sale() {
    let folder = Folder::new("rebalance-brokers");
    save(
        &folder,
        Broker::Groww,
        &[("ALPHA.NS", dec!(40)), ("BETA.NS", dec!(50))],
    );
    save(&folder, Broker::Zerodha, &[("ALPHA.NS", dec!(60))]);
    save(&folder, Broker::Csv, &[("GAMMA.NS", dec!(300))]);
    let seen = see(&folder, three(), &args(Some("10%"), None))
        .await
        .unwrap();
    adds_up(&seen.plan);
    let alpha: Vec<_> = (seen.plan.trades.iter())
        .filter(|t| t.symbol == "ALPHA.NS")
        .map(|t| (t.broker, t.charges.dp, t.cost_model.as_str()))
        .collect();
    // The larger part first. Zerodha takes 15.34 for the sale and Groww 23.60.
    let want = [
        (Broker::Zerodha, dec!(15.34), "zerodha-delivery"),
        (Broker::Groww, dec!(23.60), "groww-delivery"),
    ];
    assert_eq!(alpha, want);
    assert_eq!(seen.plan.fees_by_broker.len(), 3);
    assert_eq!(
        seen.plan.fees_by_broker.values().sum::<Decimal>(),
        seen.plan.fees
    );
    assert!(
        seen.notes.iter().any(|n| n.contains("names no broker")),
        "{:?}",
        seen.notes
    );
}

#[tokio::test]
async fn a_sale_says_how_long_its_shares_were_held() {
    let folder = Folder::new("rebalance-ages");
    save(&folder, Broker::Groww, &THREE);
    let facts = |over, under| Ages::Known {
        held_over_a_year: over,
        held_a_year_or_less: under,
    };
    let bonus = ("ALPHA.NS", "2026-02-02", dec!(2), dec!(1));
    let buy = |day, quantity| ("ALPHA.NS", day, Side::Buy, quantity);
    for (trades, splits, want) in [
        // 21 are sold: 15 from two years ago, and the others from this year.
        (
            vec![buy("2024-12-02", dec!(15)), buy("2026-03-02", dec!(85))],
            vec![],
            Ok(facts(dec!(15), dec!(6))),
        ),
        // Exactly a year ago is not more than a year.
        (
            vec![buy("2025-12-21", dec!(5)), buy("2025-12-22", dec!(95))],
            vec![],
            Ok(facts(dec!(5), dec!(16))),
        ),
        // An earlier sale took the oldest ones.
        (
            vec![
                buy("2024-12-02", dec!(15)),
                buy("2026-03-02", dec!(95)),
                ("ALPHA.NS", "2026-04-01", Side::Sell, dec!(10)),
            ],
            vec![],
            Ok(facts(dec!(5), dec!(16))),
        ),
        // 8 became 16 with a bonus issue.
        (
            vec![buy("2024-12-02", dec!(8)), buy("2026-03-02", dec!(84))],
            vec![bonus],
            Ok(facts(dec!(16), dec!(5))),
        ),
        (
            vec![buy("2024-12-02", dec!(15))],
            vec![],
            Err("make 15 shares"),
        ),
        // 5 became 7.5 with three for two, and the broker paid out the half. 7 were sold, so nothing of them is left.
        (
            vec![
                buy("2024-12-02", dec!(5)),
                ("ALPHA.NS", "2026-02-10", Side::Sell, dec!(7)),
                buy("2026-03-02", dec!(100)),
            ],
            vec![("ALPHA.NS", "2026-02-02", dec!(3), dec!(2))],
            Ok(facts(dec!(0), dec!(21))),
        ),
        // Bought and sold on one day, in the order of the file: the old ones stay.
        (
            vec![
                buy("2024-12-02", dec!(100)),
                ("ALPHA.NS", "2026-06-01", Side::Sell, dec!(40)),
                buy("2026-06-01", dec!(40)),
            ],
            vec![],
            Ok(facts(dec!(21), dec!(0))),
        ),
        (
            vec![("BETA.NS", "2024-12-02", Side::Buy, dec!(50))],
            vec![],
            Err("no trades of it"),
        ),
        (
            vec![("ALPHA.NS", "2024-12-02", Side::Sell, dec!(50))],
            vec![],
            Err("sell more"),
        ),
    ] {
        bought(&folder, Broker::Groww, &trades);
        let feed = Feed { splits, ..three() };
        let seen = see(&folder, feed, &args(Some("40%"), None)).await.unwrap();
        let ages = seen.plan.trades[0].ages.clone().unwrap();
        match (want, ages) {
            (Ok(want), ages) => assert_eq!(ages, want),
            (Err(part), Ages::Unknown { not_known }) => {
                assert!(not_known.contains(part), "{not_known}")
            }
            (Err(part), ages) => panic!("{part}: {ages:?}"),
        }
        let shown = text(&seen, None);
        assert!(!shown.to_lowercase().contains("tax"), "{shown}");
    }
}

#[tokio::test]
async fn a_missing_or_old_price_is_said() {
    let folder = Folder::new("rebalance-prices");
    save(&folder, Broker::Groww, &THREE);
    let mut feed = three();
    // Friday. Monday's session is over.
    feed.prices[1].2 = "2026-12-18T09:59:00Z";
    feed.prices.remove(2);
    let seen = see(&folder, feed, &args(Some("80%"), None)).await.unwrap();
    assert_eq!(seen.plan.total, dec!(70000));
    let gamma = line(&seen, "GAMMA.NS");
    assert_eq!((gamma.weight_pct, gamma.change), (None, dec!(0)));
    assert!(gamma.note.as_deref().unwrap().contains("no price"));
    let old: Vec<_> = seen.plan.shares.iter().map(|l| l.price_is_old).collect();
    assert_eq!(old, [false, true, false]);
    assert!(
        seen.warnings
            .iter()
            .any(|n| n.contains("older than the last session for: BETA.NS"))
    );

    let none = see(&folder, Feed::default(), &args(Some("80%"), None))
        .await
        .unwrap_err();
    assert!(
        none.to_string()
            .contains("none of your imported shares has a price"),
        "{none}"
    );
}

#[tokio::test]
async fn nothing_is_traded_when_the_number_of_shares_is_not_certain() {
    let folder = Folder::new("rebalance-unsure");
    save(&folder, Broker::Groww, &THREE);
    let feed = Feed {
        no_history: true,
        ..three()
    };
    let seen = see(&folder, feed, &args(Some("40%"), None)).await.unwrap();
    assert!(seen.plan.trades.is_empty(), "{:#?}", seen.plan.trades);
    let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
    assert!(note.contains("not known whether it was split"), "{note}");
    let warned = |seen: &Preview, part: &str| seen.warnings.iter().any(|w| w.contains(part));
    assert!(
        warned(&seen, "not certain how many shares"),
        "{:?}",
        seen.warnings
    );
    assert!(text(&seen, None).contains("Warning: it is not certain"));

    // DELTA was left out at the import, so the user has some of it.
    let path = snapshot_path(&folder.saved(), Broker::Groww);
    let mut saved: Snapshot = super::super::read_json(&path).unwrap().unwrap();
    saved.left_out.push(super::super::LeftOut {
        isin: "INE000A00013".into(),
        name: "OTHER MADE UP LIMITED".into(),
        quantity: dec!(5),
        reason: "the file has no average buy price".into(),
    });
    write_json(&path, &saved).unwrap();
    let known = BTreeMap::from([("INE000A00013", "DELTA.NS")]);
    write_json(&folder.saved().join(SYMBOLS), &known).unwrap();
    let file = folder.0.join("target.toml");
    std::fs::write(
        &file,
        "[weights]\n\"DELTA.NS\" = \"10%\"\n\"GAMMA.NS\" = \"40%\"\n",
    )
    .unwrap();
    let mut args = args(None, Some(file));
    args.cash = Some(dec!(50000));
    let mut feed = three();
    feed.prices.push(("DELTA.NS", dec!(1500), NOW));
    bought(
        &folder,
        Broker::Groww,
        &[("BETA.NS", "2026-12-18", Side::Sell, dec!(5))],
    );
    let seen = see(&folder, feed, &args).await.unwrap();
    assert_eq!(line(&seen, "DELTA.NS").change, dec!(0));
    assert!(line(&seen, "GAMMA.NS").change > dec!(0));
    for part in [
        "1 share(s) that your import left out",
        "trades up to 2026-12-18",
    ] {
        assert!(warned(&seen, part), "{part}: {:?}", seen.warnings);
    }
}

/// A share without a known symbol can be the one that the target names.
#[tokio::test]
async fn nothing_new_is_bought_while_a_left_out_share_has_no_symbol() {
    let folder = Folder::new("rebalance-nameless");
    save(&folder, Broker::Groww, &THREE);
    let path = snapshot_path(&folder.saved(), Broker::Groww);
    let mut saved: Snapshot = super::super::read_json(&path).unwrap().unwrap();
    saved.left_out.push(super::super::LeftOut {
        isin: "INE000A00013".into(),
        name: "OTHER MADE UP LIMITED".into(),
        quantity: dec!(5),
        reason: "the file has no average buy price".into(),
    });
    write_json(&path, &saved).unwrap();
    let file = folder.0.join("target.toml");
    let text = "[weights]\n\"DELTA.NS\" = \"10%\"\n\"GAMMA.NS\" = \"40%\"\n";
    std::fs::write(&file, text).unwrap();
    let mut args = args(None, Some(file));
    args.cash = Some(dec!(50000));
    let mut feed = three();
    feed.prices.push(("DELTA.NS", dec!(1500), NOW));
    let seen = see(&folder, feed, &args).await.unwrap();
    assert_eq!(line(&seen, "DELTA.NS").change, dec!(0));
    let note = line(&seen, "DELTA.NS").note.as_deref().unwrap();
    assert!(note.contains("could be this one"), "{note}");
    assert!(line(&seen, "GAMMA.NS").change > dec!(0));
    let hint = "--match INE000A00013=SYMBOL";
    assert!(
        seen.warnings.iter().any(|w| w.contains(hint)),
        "{:?}",
        seen.warnings
    );

    // An empty ISIN skips printing a broken `--match =SYMBOL` hint.
    let empty_folder = Folder::new("rebalance-nameless-empty");
    save(&empty_folder, Broker::Groww, &THREE);
    let path = snapshot_path(&empty_folder.saved(), Broker::Groww);
    let mut saved: Snapshot = super::super::read_json(&path).unwrap().unwrap();
    saved.left_out.push(super::super::LeftOut {
        isin: String::new(),
        name: "NO ISIN LIMITED".into(),
        quantity: dec!(5),
        reason: "the file has no average buy price".into(),
    });
    write_json(&path, &saved).unwrap();
    let seen = see(&empty_folder, three(), &self::args(Some("40%"), None))
        .await
        .unwrap();
    assert!(
        seen.warnings
            .iter()
            .any(|w| w.contains("1 of the left out shares have no known symbol")),
        "{:?}",
        seen.warnings
    );
    assert!(
        !seen.warnings.iter().any(|w| w.contains("--match")),
        "{:?}",
        seen.warnings
    );
}

/// One priced split followed by one unpriced split leaves the share uncertain, names both splits, and produces no
/// trade for it.
#[tokio::test]
async fn a_priced_split_followed_by_an_unpriced_one_produces_no_trade() {
    let folder = Folder::new("rebalance-two-splits");
    save(&folder, Broker::Groww, &THREE);
    let mut feed = three();
    feed.prices[0].2 = "2026-12-21T09:59:00Z";
    feed.splits = vec![
        ("ALPHA.NS", "2026-12-18", dec!(2), dec!(1)),
        ("ALPHA.NS", "2026-12-22", dec!(5), dec!(1)),
    ];
    let seen = see(&folder, feed, &args(Some("40%"), None)).await.unwrap();
    assert!(seen.plan.trades.is_empty(), "{:#?}", seen.plan.trades);
    let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
    assert!(
        note.contains("no trade is calculated") && note.contains("see the note on its split"),
        "{note}"
    );
    assert!(
        seen.warnings
            .iter()
            .any(|w| w.contains("not certain how many shares")),
        "{:?}",
        seen.warnings
    );
    assert!(
        seen.notes.iter().any(|n| {
            n.contains("2 for 1 on 2026-12-18")
                && n.contains("5 for 1 on 2026-12-22")
                && n.contains("once the new shares have a price")
        }),
        "{:?}",
        seen.notes
    );
}

#[test]
fn buys_returns_invalid_input_instead_of_panicking_on_large_sub_rupee_quantity() {
    let price = Price::try_new(dec!(0.0001)).unwrap();
    let share = Share {
        id: id("PENNY.NS"),
        price: Ok(price),
        made: None,
        is_old: false,
        unsure: None,
        parts: Vec::new(),
    };
    let quantity = dec!(90_000_000_000_000_000);
    let cash = dec!(1_000_000_000_000);
    let err = buys(&groww, &[(&share, price, Broker::Groww, quantity)], cash).unwrap_err();
    assert!(err.to_string().contains("too large"), "{err}");
    assert_eq!(crate::cli::error::error_code(&err), "invalid_input");
}

#[test]
fn steady_note_distinguishes_pre_and_post_rebalance_drift() {
    let shares = vec![
        Share {
            id: id("A.NS"),
            price: Ok(Price::try_new(dec!(4990)).unwrap()),
            made: None,
            is_old: false,
            unsure: None,
            parts: vec![Part {
                broker: Broker::Groww,
                quantity: dec!(1),
            }],
        },
        Share {
            id: id("B.NS"),
            price: Ok(Price::try_new(dec!(501)).unwrap()),
            made: None,
            is_old: false,
            unsure: None,
            parts: vec![Part {
                broker: Broker::Groww,
                quantity: dec!(10),
            }],
        },
    ];
    let wish = Wish {
        rule: Rule::Weights(BTreeMap::from([
            (id("A.NS"), dec!(45)),
            (id("B.NS"), dec!(5)),
        ])),
        cash: None,
        drift: Some(dec!(5)),
    };
    let plan = plan(&wish, &shares, &groww).unwrap();
    let a = plan.shares.iter().find(|l| l.symbol == "A.NS").unwrap();
    assert_eq!(a.change, dec!(0));
    let note = a.note.as_deref().unwrap();
    assert!(
        note.contains("4.9 points away before trades") && note.contains("5.1 after"),
        "{note}"
    );
    assert!(!note.contains("target, 5.1 points"), "{note}");

    let most_wish = Wish {
        rule: Rule::Most(dec!(45)),
        cash: None,
        drift: Some(dec!(5)),
    };
    let below_then_over = Line {
        weight_pct: Some(dec!(44)),
        weight_after_pct: Some(dec!(46)),
        ..a.clone()
    };
    let msg = note_for(&most_wish, &shares[0], &below_then_over);
    assert!(
        msg.contains("at or below its target before trades")
            && msg.contains("1 points above after"),
        "{msg}"
    );
}

fn note_for(wish: &Wish, share: &Share, line: &Line) -> String {
    note(wish, share, line, true, false).unwrap()
}

/// What one broker left out can be held at another one.
#[test]
fn a_nameless_share_can_be_one_at_another_broker_without_an_isin() {
    let nameless = Nameless {
        brokers: BTreeSet::from(["groww"]),
        others: BTreeSet::from([id("BETA.NS")]),
    };
    let at = |broker| {
        let quantity = dec!(1);
        [Part { broker, quantity }]
    };
    for (symbol, parts, want) in [
        ("ALPHA.NS", &at(Broker::Csv)[..], true),
        ("ALPHA.NS", &[], true),
        // The same file has it in another row.
        ("ALPHA.NS", &at(Broker::Groww), false),
        // Its ISIN is known, and it is another one.
        ("BETA.NS", &at(Broker::Csv), false),
    ] {
        assert_eq!(
            nameless.can_be(&id(symbol), parts),
            want,
            "{symbol} {parts:?}"
        );
    }
}

/// The file of one broker has no price for a share, and that of another one has its symbol.
#[tokio::test]
async fn a_share_left_out_at_one_broker_is_found_at_another() {
    let folder = Folder::new("rebalance-across");
    save(&folder, Broker::Groww, &THREE);
    save(&folder, Broker::Zerodha, &[("ALPHA.NS", dec!(10))]);
    let path = snapshot_path(&folder.saved(), Broker::Groww);
    let mut saved: Snapshot = super::super::read_json(&path).unwrap().unwrap();
    let alpha = saved.holdings.remove(0);
    for (n, held) in saved.holdings.iter_mut().enumerate() {
        held.isin = format!("INE000A0002{n}");
    }
    saved.left_out.push(super::super::LeftOut {
        isin: alpha.isin,
        name: alpha.name,
        quantity: alpha.quantity,
        reason: "the file has no average buy price".into(),
    });
    write_json(&path, &saved).unwrap();
    // It has a new symbol since, which the other file does not know yet.
    let known = BTreeMap::from([("INE000A00005", "DELTA.NS")]);
    write_json(&folder.saved().join(SYMBOLS), &known).unwrap();
    let file = folder.0.join("target.toml");
    std::fs::write(&file, "[weights]\n\"DELTA.NS\" = \"10%\"\n").unwrap();
    let mut feed = three();
    feed.prices.push(("DELTA.NS", dec!(1500), NOW));
    let mut renamed = args(None, Some(file));
    renamed.cash = Some(dec!(50000));
    let seen = see(&folder, feed, &renamed).await.unwrap();
    assert!(seen.plan.trades.is_empty(), "{:#?}", seen.plan.trades);
    let seen = see(&folder, three(), &args(Some("5%"), None))
        .await
        .unwrap();
    assert_eq!(line(&seen, "ALPHA.NS").change, dec!(0));
    let note = line(&seen, "ALPHA.NS").note.as_deref().unwrap();
    assert!(note.contains("your import left out"), "{note}");
    assert!(line(&seen, "BETA.NS").change < dec!(0));
    assert!(
        !seen.warnings.iter().any(|w| w.contains("--match")),
        "{:?}",
        seen.warnings
    );
}

fn one_share_each(prices: &[Decimal], held: bool) -> Vec<Share> {
    let part = Part {
        broker: Broker::Groww,
        quantity: dec!(1),
    };
    let share = |(n, price): (usize, &Decimal)| Share {
        id: id(&format!("S{n}.NS")),
        price: Ok(Price::try_new(*price).unwrap()),
        made: None,
        is_old: false,
        unsure: None,
        parts: if held { vec![part.clone()] } else { vec![] },
    };
    prices.iter().enumerate().map(share).collect()
}

fn groww(_: Broker, id: &InstrumentId) -> CostModel {
    PriceList::Groww.for_instrument(id)
}

/// Ten shares just above and below a tenth. Each sale makes the whole smaller and brings the next one above it.
#[test]
fn a_highest_weight_holds_however_many_sales_it_takes() {
    let first = [10200, 10040, 10015, 9999, 9994, 9990, 9987, 9984, 9981];
    let mut prices: Vec<Decimal> = first.into_iter().map(Decimal::from).collect();
    prices.push(dec!(100000) - prices.iter().sum::<Decimal>());
    let wish = Wish {
        rule: Rule::Most(dec!(10)),
        cash: None,
        drift: None,
    };
    let plan = plan(&wish, &one_share_each(&prices, true), &groww).unwrap();
    adds_up(&plan);
    for line in &plan.shares {
        assert!(line.weight_after_pct.unwrap() <= dec!(10), "{line:?}");
    }
}

/// The money for a purchase that is left out goes to the others.
#[test]
fn a_purchase_that_is_too_dear_leaves_its_money_to_the_others() {
    let mut shares = one_share_each(&[dec!(1000)], true);
    for (name, price) in [("A.NS", dec!(10)), ("B.NS", dec!(10))] {
        shares.push(Share {
            id: id(name),
            price: Ok(Price::try_new(price).unwrap()),
            ..one_share_each(&[price], false).remove(0)
        });
    }
    let wish = Wish {
        rule: Rule::Weights(BTreeMap::from([
            (id("A.NS"), dec!(66)),
            (id("B.NS"), dec!(16)),
        ])),
        cash: Some(dec!(2000)),
        drift: Some(dec!(0.1)),
    };
    let plan = plan(&wish, &shares, &groww).unwrap();
    adds_up(&plan);
    assert_eq!(plan.trades.len(), 1, "{plan:#?}");
    assert_eq!(plan.left_out.len(), 1);
    // All that its target asks for, or all that the money pays.
    let bought = &plan.shares[1];
    let reached = bought.weight_after_pct.unwrap() > dec!(65.5);
    assert!(reached || plan.cash_left < dec!(11), "{plan:#?}");
}

#[tokio::test]
async fn what_it_cannot_do_is_refused_with_the_reason() {
    let folder = Folder::new("rebalance-refused");
    let none = see(&folder, three(), &args(Some("80%"), None))
        .await
        .unwrap_err();
    assert!(none.to_string().contains("holdings import"), "{none}");
    save(&folder, Broker::Groww, &THREE);
    let file = folder.0.join("target.toml");
    let basket = "name = \"b\"\nkind = \"rebalance\"\nevery = \"month\"\n";
    for (text, why) in [
        ("[weights]\nSPY = \"20%\"", "SPY is not traded in rupees"),
        (
            "[weights]\n\"ALPHA.NS\" = \"70%\"\n\"BETA.NS\" = \"40%\"",
            "add up to 110%",
        ),
        ("[weights]\n\"ALPHA.NS\" = 20", "table of percentages"),
        ("[weights]\n\"ALPHA.NS\" = \"20\"", "must be a percentage"),
        ("weights = \"equal\"", "needs a [weights] table"),
        ("[weight]\n\"ALPHA.NS\" = \"20%\"", "cannot use"),
        (
            "name = \"s\"\nkind = \"sma_cross\"\nsize = \"5%\"",
            "is no basket",
        ),
        (
            &format!("{basket}hold_if = [\"close > 1\"]\n[weights]\n\"ALPHA.NS\" = \"20%\""),
            "chooses its shares",
        ),
        ("[weights", "cannot read"),
    ] {
        std::fs::write(&file, text).unwrap();
        let refused = see(&folder, three(), &args(None, Some(file.clone())))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains(why), "{why}: {refused}");
    }
    let mut money = args(Some("20%"), None);
    money.cash = Some(dec!(1000));
    let refused = see(&folder, three(), &money).await.unwrap_err();
    assert!(
        refused.to_string().contains("`--cash` needs `--target`"),
        "{refused}"
    );
    let many = Folder::new("rebalance-many");
    for quantity in [dec!(1_000_000_000_000), Decimal::MAX] {
        save(
            &many,
            Broker::Groww,
            &[("ALPHA.NS", quantity), ("BETA.NS", dec!(1))],
        );
        let refused = see(&many, three(), &args(Some("20%"), None))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("too large"), "{refused}");
    }
    assert_eq!(MOST_MONEY, dec!(10_000_000_000_000));
    for wrong in ["20", "0%", "101%", "x"] {
        assert!(
            see(&folder, three(), &args(Some(wrong), None))
                .await
                .is_err(),
            "{wrong}"
        );
    }
}

/// Whatever is held and asked for: whole shares, no debt, and no share sold that is not there.
#[test]
fn a_plan_never_spends_or_sells_more_than_there_is() {
    let costs = |broker: Broker, id: &InstrumentId| {
        broker.price_list().unwrap_or_default().for_instrument(id)
    };
    let mut seed = 7_u64;
    let mut next = |most: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % most
    };
    let names = ["A.NS", "B.NS", "C.BO", "D.NS", "E.NS"];
    for _ in 0..400 {
        let most = [900, 900_000][next(2) as usize];
        let shares: Vec<Share> = (names.iter())
            .map(|name| Share {
                id: id(name),
                price: Ok(Price::try_new(Decimal::new(next(most) as i64 + 100, 2)).unwrap()),
                made: None,
                is_old: false,
                unsure: None,
                parts: [Broker::Zerodha, Broker::Groww][..next(3) as usize]
                    .iter()
                    .map(|broker| Part {
                        broker: *broker,
                        quantity: Decimal::from(next(300) + 1),
                    })
                    .collect(),
            })
            .collect();
        if shares.iter().all(|s| s.parts.is_empty()) {
            continue;
        }
        let weights = || names.iter().map(|name| id(name));
        let wish = Wish {
            rule: if next(2) == 0 {
                Rule::Most(Decimal::from(next(99) + 1))
            } else {
                Rule::Weights(
                    weights()
                        .zip([dec!(10), dec!(30), dec!(5), dec!(25), dec!(30)])
                        .collect(),
                )
            },
            cash: None,
            drift: (next(2) == 0).then(|| Decimal::from(next(9) + 1)),
        };
        let wish = Wish {
            cash: (matches!(wish.rule, Rule::Weights(_)) && next(2) == 0)
                .then(|| Decimal::from(next(200_000) + 1)),
            ..wish
        };
        let plan = plan(&wish, &shares, &costs).unwrap();
        adds_up(&plan);
        assert!(plan.settled || matches!(wish.rule, Rule::Weights(_)));
        if let (Rule::Most(most), true) =
            (&wish.rule, wish.drift.is_none() && plan.left_out.is_empty())
        {
            for line in &plan.shares {
                assert!(
                    line.weight_after_pct.unwrap() <= *most + dec!(0.0001),
                    "{line:?} {most}"
                );
            }
        }
    }
}

/// Many cheap shares, for which the smallest brokerage and the flat charge are a large part of each sale.
#[test]
fn a_plan_settles_or_says_that_it_did_not() {
    let mut seed = 11_u64;
    let mut next = |most: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % most
    };
    let mut sold = 0;
    for _ in 0..150 {
        let prices: Vec<Decimal> = (0..40)
            .map(|_| Decimal::new(next(3_000) as i64 + 50, 2))
            .collect();
        let mut shares = one_share_each(&prices, true);
        for share in &mut shares {
            share.parts[0].quantity = Decimal::from(next(200) + 1);
        }
        let most = Decimal::new(next(50) as i64 + 10, 1);
        let wish = Wish {
            rule: Rule::Most(most),
            cash: None,
            drift: None,
        };
        // So few rounds are not enough for all of them.
        for rounds in [1, 2, 3, ROUNDS] {
            let plan = plan_in(rounds, &wish, &shares, &groww).unwrap();
            adds_up(&plan);
            sold += plan.trades.len();
            assert!(plan.settled || rounds < ROUNDS, "{most}");
            for line in &plan.shares {
                let note = line.note.as_deref().unwrap_or_default();
                assert!(plan.settled || note != WHOLE_SHARES, "{line:?}");
                let over = line.weight_after_pct.unwrap() > most + dec!(0.0001);
                assert!(!over || !note.is_empty(), "{line:?}");
                // A sale that brings money is never the reason to stay above the limit.
                let dear = note.contains("costs more than it brings");
                assert!(!over || !plan.settled || dear, "{line:?} {most}");
            }
        }
    }
    assert!(sold > 1_000, "{sold}");
}

/// The first split counts already. The new shares of the second one have no price yet, so the next order could be
/// for five times as many.
#[tokio::test]
async fn nothing_is_traded_of_a_share_with_a_split_to_come() {
    let folder = Folder::new("rebalance-to-come");
    save(&folder, Broker::Groww, &THREE);
    let first = ("ALPHA.NS", "2026-12-17", dec!(2), dec!(1));
    let second = ("ALPHA.NS", "2026-12-22", dec!(5), dec!(1));
    for (splits, traded) in [(vec![first], true), (vec![first, second], false)] {
        let mut feed = Feed { splits, ..three() };
        for (_, _, time) in &mut feed.prices {
            *time = "2026-12-21T09:59:00Z";
        }
        let seen = see(&folder, feed, &args(Some("40%"), None)).await.unwrap();
        let alpha = line(&seen, "ALPHA.NS");
        assert_eq!(alpha.quantity, dec!(200));
        assert_eq!(alpha.change < dec!(0), traded, "{alpha:?}");
        let why = alpha.note.as_deref().unwrap_or_default();
        assert_eq!(why.contains("see the note on its split"), !traded, "{why}");
    }
}
