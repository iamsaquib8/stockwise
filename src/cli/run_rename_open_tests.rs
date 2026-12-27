//! `order rename` of a share that the account only holds, while a `run` on another share is on.

use super::*;

/// The order is decided on after one session, the holding gets its new symbol in the evening, and the order fills at
/// the open. Nobody tells the `run` of the rename, and the price feed gives the new symbol no price before that.
#[tokio::test(start_paused = true)]
async fn a_rename_in_the_night_does_not_cost_the_order_that_waits_for_the_open() {
    let days = us_days(12);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let held = walk("NVDA", 6, opens, 13 * HOUR_NS / 2);
    let (decided, renamed) = (7, days[7].close_ts_ns + 3 * HOUR_NS);
    let mut results = Vec::new();
    for tag in ["kept", "renamed"] {
        let db = Db::new(&format!("night-{tag}"));
        let mut paper = db.open();
        let usd = Currency::USD;
        paper
            .ensure_currency_cash(Money::new(dec!(100000), usd))
            .unwrap();
        let (paid, at_ns) = (held[3].open, held[3].open_ts_ns);
        let mut buy = order("held", Side::Buy, 2, None);
        if let OrderIntent::Submit { instrument, .. } = &mut buy {
            *instrument = inst("NVDA");
        }
        let (free, marks) = (CostModel::none(), BTreeMap::from([(inst("NVDA"), paid)]));
        paper
            .submit_for_next_price(&buy, paid, usd, &free, &limits(), &marks, at_ns)
            .unwrap();
        let price = stockwise_engine::fill::price_quote(inst("NVDA"), paid, at_ns);
        paper.on_market(&price, &limits(), &marks, at_ns).unwrap();
        drop(paper);

        let mut session = Session1::daily(&days);
        // The feed has nothing of the old symbol from the evening on, as Yahoo.
        session.only_held = held[..=decided].to_vec();
        let since = Arc::new(std::sync::OnceLock::new());
        let from = after(&days, 5);
        let account = db.0.join("paper.db");
        let done = Arc::new(std::sync::atomic::AtomicBool::new(tag == "kept"));
        let told = Arc::clone(&done);
        // `run` reads its limits all the time, so this is a clock that ticks beside it.
        session.risk = Some(Arc::new(move || {
            let since: &tokio::time::Instant = since.get_or_init(tokio::time::Instant::now);
            let now = from + i64::try_from(since.elapsed().as_nanos()).unwrap();
            if now >= renamed && !told.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let mut paper = PaperBackplane::open(&account).unwrap();
                paper.rename(&inst("NVDA"), &inst("NEWCO")).unwrap();
            }
            Ok(limits())
        }));
        let orders = [(decided, AAPL, Side::Buy, 1)];
        let said = session
            .run(&db, scripted_on_one(&orders), from, after(&days, 9))
            .await;
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        let symbol = if tag == "kept" { "NVDA" } else { "NEWCO" };
        let paper = db.open();
        let still = paper.ledger().position(&inst(symbol)).unwrap();
        assert_eq!(still.net_qty(), dec!(2));
        let fills = db.fills().into_iter().skip(1);
        let fills: Vec<_> = fills.map(|f| (f.ts_ns, f.fill_price, f.fill_qty)).collect();
        assert_eq!(fills.len(), 1, "{tag}: {said:#?}");
        let waited_ns = fills[0].0 - days[decided + 1].open_ts_ns;
        assert!((0..MINUTE_NS).contains(&waited_ns), "{tag}: {said:#?}");
        results.push(fills);
    }
    assert_eq!(results[0], results[1]);
}
