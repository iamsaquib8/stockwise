//! `run --once` before and after `order rename`.

use super::*;
use crate::cli::run_days::Renaming;

/// The same share under another symbol, from an evening on which `run --once` has decided already. No day is
/// decided on twice and none is left out, whether an order waits or not.
#[tokio::test(start_paused = true)]
async fn a_new_symbol_neither_repeats_nor_skips_a_day() {
    const NEW: &str = "NEWA";
    fn each(symbol: &str) -> Box<dyn Strategy> {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &[symbol],
        )
    }
    let days = us_days(16);
    let mut new_days = days.clone();
    new_days.iter_mut().for_each(|b| b.instrument = inst(NEW));
    let evenings: Vec<_> = (6..14).map(|n| after(&days, n)).collect();
    let traded = |db: &Db| -> Vec<_> {
        let fills = db.fills().into_iter();
        fills.map(|f| (f.side, f.ts_ns, f.fill_price)).collect()
    };
    let db = Db::new("unrenamed");
    starts(&mut session(&days, false), &db, || each(AAPL), &evenings).await;
    let want = traded(&db);
    assert!(want.len() > 5);

    // After a buy, after a sale, and with an evening left out right after it. The next start is on the same
    // evening, when the orders are placed, or only on the next one.
    for (cut, skip, same_evening) in [
        (2, 0, true),
        (3, 0, true),
        (2, 0, false),
        (3, 0, false),
        (3, 1, true),
    ] {
        let db = Db::new(&format!("renamed-{cut}-{skip}-{same_evening}"));
        let mut once = session(&days, false);
        starts(&mut once, &db, || each(AAPL), &evenings[..cut]).await;
        let waiting = || -> Vec<String> {
            let orders = db.open().open_orders().unwrap();
            orders.into_iter().map(|o| o.client_order_id).collect()
        };
        let waited = waiting();
        let dir = db.0.join("run-days");
        let ids = [&inst(AAPL), &inst(NEW)];
        let held = Renaming::hold(&dir, ids, true).unwrap().unwrap();
        held.rename(ids).unwrap();
        db.open().rename(ids[0], ids[1]).unwrap();
        drop(held);

        let mut once = session(&new_days, false);
        if same_evening {
            let again = evenings[cut - 1] + HOUR_NS;
            let said = starts(&mut once, &db, || each(NEW), &[again]).await;
            assert_eq!(count(&said, "nothing to decide"), 1, "{said:#?}");
            assert_eq!(waiting(), waited, "{said:#?}");
        }

        let said = starts(&mut once, &db, || each(NEW), &evenings[cut + skip..]).await;
        assert_eq!(count(&said, "warning: missed "), skip, "{said:#?}");
        assert!(db.fills().iter().all(|f| f.instrument == inst(NEW)));
        if skip == 0 {
            assert_eq!(traded(&db), want, "cut {cut}: {said:#?}");
        }
    }
}

/// One of three shares of a basket gets a new symbol. The basket begins anew, and each evening is still
/// decided on once for each share.
#[tokio::test(start_paused = true)]
async fn a_basket_goes_on_when_one_of_its_shares_has_a_new_symbol() {
    const NEW: &str = "NEWA";
    fn basket(first: &str) -> Box<dyn Strategy> {
        let text = format!(
            "name='three-shares'\nkind='rebalance'\nevery='week'\n[weights]\n{first}='10%'\nMSFT='10%'\nKO='10%'\n"
        );
        from_file(&text, &[first, "MSFT", "KO"])
    }
    let days = us_days(24);
    let opens = || days.iter().map(|b| b.open_ts_ns);
    let mut bars = with_second(&days);
    bars.extend(walk("KO", 33, opens(), 13 * HOUR_NS / 2));
    let mut new_bars = bars.clone();
    let first = new_bars.iter_mut().filter(|b| b.instrument == inst(AAPL));
    first.for_each(|b| b.instrument = inst(NEW));
    let evenings: Vec<_> = (6..22).map(|n| after(&days, n)).collect();
    let bar_of = |id: &str| -> i64 {
        // `run-<start>-<strategy>-<number>`: the start says which evening it was.
        id.split('-').nth(1).unwrap().parse().unwrap()
    };
    // The week changes on some of these evenings, and on others it does not.
    for cut in 1..=6 {
        let db = Db::new(&format!("basket-renamed-{cut}"));
        let mut once = session(&bars, true);
        starts(&mut once, &db, || basket(AAPL), &evenings[..cut]).await;
        let dir = db.0.join("run-days");
        let ids = [&inst(AAPL), &inst(NEW)];
        let held = Renaming::hold(&dir, ids, true).unwrap().unwrap();
        held.rename(ids).unwrap();
        db.open().rename(ids[0], ids[1]).unwrap();
        drop(held);

        let orders = || db.open().orders_after(0).unwrap();
        let placed = orders().len();
        let mut once = session(&new_bars, true);
        let again = evenings[cut - 1] + HOUR_NS;
        let said = starts(&mut once, &db, || basket(NEW), &[again]).await;
        assert_eq!(orders().len(), placed, "cut {cut}: {said:#?}");
        let said = starts(&mut once, &db, || basket(NEW), &evenings[cut..]).await;
        assert_eq!(count(&said, "warning: missed "), 0, "cut {cut}: {said:#?}");

        let orders = orders();
        assert!(orders.iter().all(|(_, share, _)| *share != inst(AAPL)));
        let mut seen = BTreeSet::new();
        for (id, share, _) in &orders {
            assert!(
                seen.insert((share.clone(), bar_of(id))),
                "twice: {orders:?}"
            );
        }
        for share in [NEW, "MSFT", "KO"] {
            let held = db
                .open()
                .ledger()
                .position(&inst(share))
                .map(|p| p.net_qty());
            assert!(
                held.is_some_and(|qty| qty > Decimal::ZERO),
                "{share}: {said:#?}"
            );
        }
        let kept = kept(&db);
        let opens = |share: &str| kept["shares"][format!("AUTO:{share}")]["decided_ns"].as_i64();
        assert!(
            [NEW, "MSFT", "KO"]
                .iter()
                .all(|s| opens(s) == Some(days[21].open_ts_ns))
        );
        assert_eq!(kept["shares"].as_object().unwrap().len(), 3, "{kept}");
    }
}

/// A `run` on bars of any size keeps `order rename` away from its shares, and from those only. On daily bars the
/// right to decide on the days does that, so the lock for the others takes nothing.
#[test]
fn a_run_on_any_bars_holds_its_shares_against_a_rename() {
    let db = Db::new("rename-held");
    let dir = db.0.join("run-days");
    std::fs::create_dir_all(&dir).unwrap();
    let [own, new, other] = [AAPL, "NEWA", "MSFT"].map(inst);
    let free = |old: &InstrumentId| Renaming::hold(&dir, [old, &new], true).unwrap().is_ok();
    for frame in TimeFrame::ALL {
        let ids = std::slice::from_ref(&own);
        let held = once::hold_shares(&dir, "sma", ids, frame);
        let days = (frame == TimeFrame::D1).then(|| Days::watch(&dir, "sma", ids).unwrap());
        assert_eq!(held.is_empty(), days.is_some(), "{frame}");
        assert!(!free(&own), "{frame}");
        assert!(free(&other), "{frame}");
        drop((held, days));
        assert!(free(&own), "{frame}: it has ended");
    }
}
