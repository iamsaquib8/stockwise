use super::super::tests::Folder;
use super::*;
use rust_decimal_macros::dec;
use stockwise_types::SplitRatio;

fn on(day: &str) -> NaiveDate {
    day.parse().unwrap()
}

fn trade(day: &str, side: Side, quantity: Decimal, symbol: &str) -> Trade {
    let nse = symbol.ends_with(".NS");
    Trade {
        id: format!("{day}-{side:?}-{quantity}-{symbol}"),
        date: on(day),
        time: None,
        side,
        isin: "INE021A01026".into(),
        symbol: symbol.into(),
        name: "MADE UP LIMITED".into(),
        exchange: if nse { "NSE" } else { "BSE" }.into(),
        quantity,
        price: dec!(10),
        value: quantity * dec!(10),
        currency: "INR".into(),
        charges: None,
    }
}

/// First trades of the new shares at 09:15 in India.
fn split(day: &str, new: i64, old: i64) -> Split {
    let open = on(day).and_hms_opt(3, 45, 0).unwrap().and_utc();
    Split {
        instrument: "X.NS".parse().unwrap(),
        ex_ns: open.timestamp_nanos_opt().unwrap(),
        ratio: SplitRatio::try_new(new.into(), old.into()),
    }
}

#[test]
fn an_overlapping_file_adds_no_trade_twice() {
    let first = vec![
        trade("2026-03-16", Side::Buy, dec!(10), "X.NS"),
        trade("2026-03-17", Side::Sell, dec!(3), "X.NS"),
    ];
    let none = BTreeMap::new();
    let one = merge(&[], first.clone(), &none).unwrap();
    assert_eq!((one.added, one.corrected), (2, 0));
    assert_eq!(merge(&one.all, first.clone(), &none).unwrap().all, one.all);

    let mut more = first[1..].to_vec();
    more.push(trade("2026-03-01", Side::Buy, dec!(1), "X.NS"));
    let two = merge(&one.all, more, &none).unwrap();
    assert_eq!((two.added, two.corrected, two.all.len()), (1, 0, 3));
    assert_eq!(two.all[0].date, on("2026-03-01"), "oldest first");
}

#[test]
fn an_order_saved_while_it_was_being_filled_keeps_its_larger_quantity() {
    let part = trade("2026-03-16", Side::Buy, dec!(10), "X.NS");
    let mut whole = part.clone();
    (whole.quantity, whole.value) = (dec!(12), dec!(121));
    let none = BTreeMap::new();
    let import = |saved: &Trade, new: &Trade| {
        merge(std::slice::from_ref(saved), vec![new.clone()], &none).unwrap()
    };
    let newer_last = import(&part, &whole);
    assert_eq!(newer_last.all, [whole.clone()]);
    assert_eq!(
        (newer_last.added, newer_last.corrected, newer_last.kept),
        (0, 1, 0)
    );
    // The older file comes last: nothing that was saved is lost.
    let older_last = import(&whole, &part);
    assert_eq!(older_last.all, [whole.clone()]);
    assert_eq!(
        (older_last.added, older_last.corrected, older_last.kept),
        (0, 0, 1)
    );
    // The same quantity for another value: the file imported last counts.
    let mut other = whole.clone();
    other.value = dec!(122);
    assert_eq!(import(&whole, &other).all, [other]);
}

#[test]
fn a_file_that_contradicts_a_saved_order_is_refused() {
    let saved = [trade("2026-03-16", Side::Buy, dec!(10), "X.NS")];
    let mut sold = saved[0].clone();
    sold.side = Side::Sell;
    let mut other_share = saved[0].clone();
    other_share.isin = "INE000A00005".into();
    // The same share under the ISIN it has since a split of its face value.
    let new_isin = merge(&saved, vec![other_share.clone()], &BTreeMap::new());
    assert_eq!(new_isin.unwrap().all, [other_share.clone()]);
    other_share.symbol = "Y.NS".into();
    for new in [sold, other_share] {
        let err = merge(&saved, vec![new], &BTreeMap::new()).unwrap_err();
        assert!(err.contains("2026-03-16") && err.contains("X.NS"), "{err}");
    }
}

#[test]
fn a_share_traded_on_both_exchanges_is_one_share() {
    let trades = vec![
        trade("2026-03-16", Side::Buy, dec!(10), "X.BO"),
        trade("2026-03-17", Side::Buy, dec!(3), "Y.BO"),
    ];
    let one = merge(&[], trades, &BTreeMap::new()).unwrap();
    assert_eq!(
        [one.all[0].symbol.as_str(), &one.all[1].symbol],
        ["X.BO", "Y.BO"]
    );
    let nse = trade("2026-03-18", Side::Sell, dec!(4), "X.NS");
    let two = merge(&one.all, vec![nse], &BTreeMap::new()).unwrap();
    let symbols: Vec<&str> = two.all.iter().map(|t| t.symbol.as_str()).collect();
    assert_eq!(symbols, ["X.NS", "Y.BO", "X.NS"]);
    // What the holdings import matched for the ISIN counts first.
    let known = BTreeMap::from([("INE021A01026".to_string(), "Z.NS".to_string())]);
    let three = merge(&[], one.all, &known).unwrap();
    assert!(three.all.iter().all(|t| t.symbol == "Z.NS"));
}

#[test]
fn splits_and_bonus_issues_count_for_what_was_traded_before_them() {
    let trades = [
        trade("2026-01-05", Side::Buy, dec!(7), "X.NS"),
        trade("2026-02-02", Side::Buy, dec!(4), "X.NS"),
        trade("2026-02-03", Side::Sell, dec!(2), "X.NS"),
        trade("2026-02-03", Side::Buy, dec!(50), "Y.NS"),
    ];
    // Three for two: 7 shares become 10.5, and the half is paid out. Traded on 2 February are new ones.
    let bonus = split("2026-02-02", 3, 2);
    let five = split("2026-03-02", 5, 1);
    let splits = [five, bonus];
    let held = |day: &str| held(&trades, "X.NS", &splits, on(day));
    assert_eq!(held("2026-01-04"), dec!(0));
    assert_eq!(held("2026-02-01"), dec!(7));
    assert_eq!(held("2026-02-02"), dec!(14));
    assert_eq!(held("2026-03-01"), dec!(12));
    assert_eq!(held("2026-03-02"), dec!(60));
}

fn snapshot(held: &[(&str, Decimal)]) -> Snapshot {
    let holding = |(symbol, quantity): &(&str, Decimal)| super::super::Holding {
        isin: "INE000A00005".into(),
        symbol: (*symbol).into(),
        name: "MADE UP LIMITED".into(),
        quantity: *quantity,
        average_price: dec!(1),
    };
    Snapshot {
        format: FORMAT,
        broker: Broker::Groww,
        as_of: Some(on("2026-03-31")),
        holdings: held.iter().map(holding).collect(),
        left_out: Vec::new(),
    }
}

#[test]
fn every_difference_from_the_holdings_is_named() {
    let trades = [
        trade("2026-01-05", Side::Buy, dec!(5), "SAME.NS"),
        trade("2026-01-05", Side::Buy, dec!(5), "SPLIT.NS"),
        trade("2026-01-05", Side::Buy, dec!(5), "LESS.NS"),
        trade("2026-01-05", Side::Buy, dec!(5), "GONE.NS"),
        trade("2026-01-05", Side::Buy, dec!(5), "UNSURE.NS"),
        trade("2026-04-01", Side::Buy, dec!(9), "SAME.NS"),
        trade("2026-01-05", Side::Buy, dec!(30), "TWICE.NS"),
    ];
    let mut splits: Splits = trades
        .iter()
        .map(|t| (t.symbol.clone(), Ok(Vec::new())))
        .collect();
    splits.insert("SPLIT.NS".into(), Ok(vec![split("2026-02-02", 2, 1)]));
    splits.insert("UNSURE.NS".into(), Err("no answer".into()));
    let holdings = snapshot(&[
        ("SAME.NS", dec!(5)),
        ("SPLIT.NS", dec!(10)),
        ("LESS.NS", dec!(4)),
        ("UNSURE.NS", dec!(5)),
        ("IPO.NS", dec!(3)),
        // Two rows of one symbol, as after a rename.
        ("TWICE.NS", dec!(10)),
        ("TWICE.NS", dec!(20)),
    ]);
    let found = compare(&trades, &splits, &holdings, on("2026-12-26"));
    let found: Vec<_> = found
        .iter()
        .map(|d| (d.symbol.as_str(), d.from_trades, d.in_holdings))
        .collect();
    assert_eq!(
        found,
        [
            ("GONE.NS", Some(dec!(5)), dec!(0)),
            ("IPO.NS", Some(dec!(0)), dec!(3)),
            ("LESS.NS", Some(dec!(5)), dec!(4)),
            ("UNSURE.NS", None, dec!(5)),
        ]
    );
}

#[test]
fn a_share_left_out_of_the_holdings_is_compared_by_its_isin() {
    let trades = [trade("2026-01-05", Side::Buy, dec!(5), "X.NS")];
    let splits = Splits::from([("X.NS".to_string(), Ok(Vec::new()))]);
    let mut holdings = snapshot(&[]);
    holdings.left_out.push(super::super::LeftOut {
        isin: "INE021A01026".into(),
        name: "MADE UP LIMITED".into(),
        quantity: dec!(5),
        reason: "no symbol".into(),
    });
    assert!(compare(&trades, &splits, &holdings, on("2026-12-26")).is_empty());
}

#[test]
fn what_is_saved_has_the_documented_form_and_reads_back() {
    let folder = Folder::new("trades-form");
    let mut trades = vec![trade("2026-03-16", Side::Buy, dec!(10), "X.NS")];
    trades[0].time = chrono::NaiveTime::from_hms_opt(10, 15, 0);
    save(&folder.saved(), Broker::Groww, &trades).unwrap();
    assert_eq!(saved(&folder.saved(), Broker::Groww).unwrap(), trades);
    let body = std::fs::read(path(&folder.saved(), Broker::Groww)).unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body,
        json!({"format": 1, "broker": "groww", "trades": [{
            "id": "2026-03-16-Buy-10-X.NS", "date": "2026-03-16", "time": "10:15:00", "side": "buy",
            "isin": "INE021A01026", "symbol": "X.NS", "name": "MADE UP LIMITED", "exchange": "NSE",
            "quantity": "10", "price": "10", "value": "100", "currency": "INR", "charges": null}]})
    );
}

/// Stands in for Yahoo's charts: X was split two for one on 2 February 2026, and nothing else is known.
async fn charts() -> YahooFeed {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let ex = split("2026-02-02", 2, 1).ex_ns / 1_000_000_000;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap();
            let known = request[..n].starts_with(b"GET /v8/finance/chart/X.NS?");
            let (status, body) = if known {
                let events = format!(
                    r#"{{"splits":{{"{ex}":{{"date":{ex},"numerator":2,"denominator":1,"splitRatio":"2:1"}}}}}}"#
                );
                let result = format!(r#"{{"meta":{{"currency":"INR"}},"events":{events}}}"#);
                (
                    200,
                    format!(r#"{{"chart":{{"result":[{result}],"error":null}}}}"#),
                )
            } else {
                (404, "{}".to_string())
            };
            let answer = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    YahooFeed::with_base_url(url).unwrap()
}

#[tokio::test]
async fn an_import_compares_with_the_holdings_after_the_splits_the_feed_names() {
    const HEAD: &str = "Name,A PERSON,,,,,,,,\n\
        Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status\n";
    let folder = Folder::new("trades-import");
    let file = folder.file(&format!(
        "{HEAD}X LIMITED,X,INE000A00013,BUY,5,500,NSE,1,05-01-2026 10:00 AM,Executed\n\
         X LIMITED,X,INE000A00021,SELL,1,60,NSE,2,03-02-2026 10:00 AM,Executed\n\
         GONE LIMITED,GONE,INE000A00039,BUY,5,50,NSE,3,05-01-2026 10:00 AM,Executed\n"
    ));
    let now = on("2026-12-26").and_time(NaiveTime::MIN).and_utc();
    let now = now.timestamp_nanos_opt().unwrap();
    let feed = charts().await;
    let password = PasswordArgs::default();
    let look = || look(&feed, &folder.0, Broker::Groww, &file, now, &password);

    let found = look().await.unwrap();
    assert!(found.changed && found.differences.is_none());
    let text = preview(&found, Broker::Groww);
    for part in [
        "3 in the file, from 2026-01-05 to 2026-02-03",
        "bought 2 times for 550.00 INR",
        "3 new, 0 saved before",
        "Charges: not in this file",
        "import your holdings",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(
        !path(&folder.0, Broker::Groww).exists(),
        "saved without a yes"
    );

    save(&folder.0, Broker::Groww, &found.merged.all).unwrap();
    let holdings = snapshot(&[("X.NS", dec!(9)), ("GONE.NS", dec!(5))]);
    write_json(
        &super::super::snapshot_path(&folder.0, Broker::Groww),
        &holdings,
    )
    .unwrap();
    let again = look().await.unwrap();
    assert!(!again.changed);
    let differences = again.differences.as_deref().unwrap();
    assert_eq!(
        differences.len(),
        1,
        "X agrees after its split: {differences:?}"
    );
    assert_eq!(differences[0].symbol, "GONE.NS");
    let text = preview(&again, Broker::Groww);
    assert!(text.contains("0 new, 3 saved before"), "{text}");
    assert!(text.contains("its splits are not known"), "{text}");
}

#[tokio::test]
async fn an_older_file_imported_last_says_which_numbers_count() {
    let folder = Folder::new("trades-older");
    let now = on("2026-12-26").and_time(NaiveTime::MIN).and_utc();
    let now = now.timestamp_nanos_opt().unwrap();
    let feed = charts().await;
    let order = |side: &str, quantity: u32| {
        folder.file(&format!(
            "Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status\n\
             X LIMITED,X,INE000A00013,{side},{quantity},{quantity}00,NSE,1,05-01-2026 10:00 AM,Executed\n"
        ))
    };
    let whole = look(
        &feed,
        &folder.0,
        Broker::Groww,
        &order("BUY", 12),
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    save(&folder.0, Broker::Groww, &whole.merged.all).unwrap();

    let part = look(
        &feed,
        &folder.0,
        Broker::Groww,
        &order("BUY", 10),
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert!(!part.changed);
    let text = preview(&part, Broker::Groww);
    assert!(text.contains("the saved numbers count"), "{text}");

    let err = look(
        &feed,
        &folder.0,
        Broker::Groww,
        &order("SELL", 12),
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("saved as a buy"), "{err}");
}

#[tokio::test]
async fn trades_saved_while_an_import_waited_are_not_lost() {
    let folder = Folder::new("trades-meanwhile");
    let now = on("2026-12-26").and_time(NaiveTime::MIN).and_utc();
    let now = now.timestamp_nanos_opt().unwrap();
    let feed = charts().await;
    let order = |number: u32| {
        folder.file(&format!(
            "Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status\n\
             X LIMITED,X,INE000A00013,BUY,1,10,NSE,{number},05-01-2026 10:00 AM,Executed\n"
        ))
    };
    let waiting = look(
        &feed,
        &folder.0,
        Broker::Groww,
        &order(1),
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    let other = look(
        &feed,
        &folder.0,
        Broker::Groww,
        &order(2),
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    save_agreed(&folder.0, Broker::Groww, &other).unwrap();
    let err = save_agreed(&folder.0, Broker::Groww, &waiting)
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing was saved"), "{err}");
    assert_eq!(saved(&folder.0, Broker::Groww).unwrap(), other.merged.all);
}

/// Made up, in the layout of Zerodha's tradebook.
fn tradebook(rows: &[&str]) -> String {
    let head = "symbol,isin,trade_date,exchange,segment,series,trade_type,auction,quantity,price,trade_id,order_id,order_execution_time";
    format!("{head}\n{}\n", rows.join("\n"))
}

#[tokio::test]
async fn overlapping_tradebooks_add_each_trade_of_an_order_once() {
    let folder = Folder::new("trades-zerodha");
    let now = on("2026-12-26").and_time(NaiveTime::MIN).and_utc();
    let now = now.timestamp_nanos_opt().unwrap();
    let feed = charts().await;
    let one = "X,INE000A00013,2026-01-05,NSE,EQ,EQ,buy,false,5.000000,100,11,1,2026-01-05T10:00:00";
    let two = "X,INE000A00013,2026-01-05,NSE,EQ,EQ,buy,false,3.000000,100,12,1,2026-01-05T10:00:00";
    // Old lines without ids: two equal parts of one order.
    let old = "X,INE000A00013,2025-01-06,NSE,EQ,EQ,buy,false,1.000000,90,,,";
    let sale = "X,INE000A00013,2026-02-03,BSE,EQ,A,sell,false,2.000000,60,11,7,2026-02-03T10:00:00";
    let option = "X26FEB100CE,,2026-01-06,NSE,FO,,buy,false,50,2,9,9,2026-01-06T10:00:00";
    let first = folder.file(&tradebook(&[old, old, one, two, option]));
    let first = look(
        &feed,
        &folder.0,
        Broker::Zerodha,
        &first,
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert_eq!(first.merged.added, 4);
    let text = preview(&first, Broker::Zerodha);
    for part in [
        "Zerodha trades: 4 in the file, from 2025-01-06 to 2026-01-05",
        "bought 4 times for 980.00 INR",
        "not shares: 1 in the segment FO",
        "estimates them with Zerodha's price list",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    save(&folder.0, Broker::Zerodha, &first.merged.all).unwrap();

    let second = folder.file(&tradebook(&[old, old, two, sale]));
    let second = look(
        &feed,
        &folder.0,
        Broker::Zerodha,
        &second,
        now,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    let merged = &second.merged;
    assert_eq!((merged.added, merged.corrected, merged.kept), (1, 0, 0));
    assert_eq!(merged.all.len(), 5);
    // The sale on BSE is of the same share. The splits of X are known: two for one on 2 February.
    assert!(merged.all.iter().all(|t| t.symbol == "X.NS"));
    let splits = [split("2026-02-02", 2, 1)];
    assert_eq!(
        held(&merged.all, "X.NS", &splits, on("2026-03-01")),
        dec!(18)
    );
    save(&folder.0, Broker::Zerodha, &merged.all).unwrap();
    assert!(!path(&folder.0, Broker::Groww).exists());
    let both = super::super::saved_trades(&folder.0).unwrap();
    assert_eq!((both.len(), both[0].0), (1, Broker::Zerodha));
}

/// `stockwise holdings trades a.csv --yes & stockwise holdings trades b.csv --yes`: every import that says it
/// saved something did.
#[tokio::test]
async fn of_imports_that_save_at_the_same_moment_none_is_lost() {
    let folder = Folder::new("trades-at-once");
    let now = on("2026-12-26").and_time(NaiveTime::MIN).and_utc();
    let now = now.timestamp_nanos_opt().unwrap();
    let feed = charts().await;
    let mut waiting = Vec::new();
    for number in 0..8 {
        let file = folder.file(&format!(
            "Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status\n\
             X LIMITED,X,INE000A00013,BUY,1,10,NSE,{number},05-01-2026 10:00 AM,Executed\n"
        ));
        let found = look(
            &feed,
            &folder.0,
            Broker::Groww,
            &file,
            now,
            &PasswordArgs::default(),
        )
        .await;
        waiting.push(found.unwrap());
    }
    let at_once = std::sync::Barrier::new(waiting.len());
    let done: Vec<bool> = std::thread::scope(|scope| {
        let imports: Vec<_> = waiting
            .iter()
            .map(|found| {
                scope.spawn(|| {
                    at_once.wait();
                    save_agreed(&folder.0, Broker::Groww, found).is_ok()
                })
            })
            .collect();
        imports.into_iter().map(|i| i.join().unwrap()).collect()
    });
    // They all began with an empty folder, so only the first may write.
    assert_eq!(done.iter().filter(|saved| **saved).count(), 1);
    let first = done.iter().position(|saved| *saved).unwrap();
    assert_eq!(
        saved(&folder.0, Broker::Groww).unwrap(),
        waiting[first].merged.all
    );
}

#[tokio::test]
async fn a_trade_from_the_future_is_refused() {
    let folder = Folder::new("trades-future");
    let now = on("2026-12-26").and_time(NaiveTime::MIN).and_utc();
    let file = folder.file(
        "Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status\n\
         X LIMITED,X,INE000A00013,BUY,1,10,NSE,1,28-12-2026 10:00 AM,Executed\n",
    );
    let feed = charts().await;
    let now_ns = now.timestamp_nanos_opt().unwrap();
    let found = look(
        &feed,
        &folder.0,
        Broker::Groww,
        &file,
        now_ns,
        &PasswordArgs::default(),
    )
    .await;
    let err = found.unwrap_err().to_string();
    assert!(err.contains("2026-12-28, which is in the future"), "{err}");
}

/// Trades on BSE were imported first. The holdings then match the share on NSE, by its ISIN of today.
#[test]
fn trades_on_bse_belong_to_the_share_that_the_holdings_name_later() {
    let folder = Folder::new("trades-first");
    let mut before = trade("2025-01-05", Side::Buy, dec!(10), "X.BO");
    before.isin = "INE021A01018".into();
    let after = trade("2026-01-05", Side::Buy, dec!(10), "X.BO");
    let mut other = trade("2026-01-05", Side::Buy, dec!(1), "X.BO");
    (other.isin, other.id) = ("INE999Z01018".into(), "other".into());
    save(&folder.saved(), Broker::Groww, &[before, after, other]).unwrap();
    let symbols = || -> Vec<String> {
        let all = super::super::saved_trades(&folder.saved()).unwrap();
        all[0].1.iter().map(|t| t.symbol.clone()).collect()
    };
    assert_eq!(symbols(), ["X.BO"; 3]);
    let known = BTreeMap::from([("INE021A01026", "X.NS")]);
    write_json(&folder.saved().join(SYMBOLS), &known).unwrap();
    // The same letters at another company are another share.
    assert_eq!(symbols(), ["X.NS", "X.NS", "X.BO"]);
}

#[test]
fn the_chart_gets_the_trades_of_the_file_as_they_were_made() {
    let mut early = trade("2026-03-02", Side::Buy, dec!(5), "INFY.NS");
    early.time = NaiveTime::from_hms_opt(9, 20, 0);
    let chart = super::for_chart(&early).unwrap();
    assert_eq!(chart.instrument, "NSE:INFY".parse().unwrap());
    assert_eq!((chart.qty, chart.price), (dec!(5), dec!(10)));
    let opened: chrono::DateTime<chrono::Utc> = "2026-03-02T03:45:00Z".parse().unwrap();
    let opened = opened.timestamp_nanos_opt().unwrap();
    let day = stockwise_bus::hours::session_day(&chart.instrument, opened);
    assert_eq!(chart.day, day, "the day of its candle");
    let mut late = early.clone();
    late.time = NaiveTime::from_hms_opt(15, 1, 0);
    assert!(super::for_chart(&late).unwrap().at_ns > chart.at_ns);
}
