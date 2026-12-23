//! Broker instrument ids, looked up from a local stand-in for each broker's published list.

use chrono::{DateTime, Utc};
use rust_decimal_macros::dec;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use stockwise_types::{ExecutionEvent, OrderIntent, OrderType, Qty, Side, TimeInForce};
use stockwise_venues::brokers::{angel, dhan, upstox};
use stockwise_venues::instruments::{InstrumentList, ListBroker, Listing};
use stockwise_venues::{
    AngelCredentials, AngelVenue, DhanCredentials, DhanVenue, ExecutionVenue, Secret,
    UpstoxCredentials, UpstoxVenue, VenueError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const ANGEL: &str = r#"[
{"token":"99926000","symbol":"Nifty 50","name":"NIFTY","instrumenttype":"AMXIDX","exch_seg":"NSE"},
{"token":"3045","symbol":"SBIN-EQ","name":"SBIN","instrumenttype":"","exch_seg":"NSE","lotsize":"1"},
{"token":"22635","symbol":"8ABHF34-N4","name":"8ABHF34","instrumenttype":"","exch_seg":"NSE"},
{"token":"501","symbol":"TWICE-EQ","name":"TWICE","instrumenttype":"","exch_seg":"NSE"},
{"token":"502","symbol":"TWICE-BE","name":"TWICE","instrumenttype":"","exch_seg":"NSE"},
{"token":"500112","symbol":"SBIN","name":"SBIN","instrumenttype":"","exch_seg":"BSE"},
{"token":"937501","symbol":"930EFSL31","name":"930EFSL31","instrumenttype":"","exch_seg":"BSE"},
{"token":"105732","symbol":"SBIN29DEC261410CE","name":"SBIN","instrumenttype":"OPTSTK","exch_seg":"NFO"},
{"token":null,"symbol":"ODD-EQ","instrumenttype":"","exch_seg":"NSE"},
{"token":"601","symbol":"HALF-EQ","instrumenttype":"","exch_seg":"NSE"},
{"token":null,"symbol":"HALF-BE","instrumenttype":"","exch_seg":"NSE"}]"#;

const DHAN: &str = "\
SEM_EXM_EXCH_ID,SEM_SEGMENT,SEM_SMST_SECURITY_ID,SEM_INSTRUMENT_NAME,SEM_EXPIRY_CODE,SEM_TRADING_SYMBOL,SEM_LOT_UNITS,SEM_CUSTOM_SYMBOL,SEM_EXPIRY_DATE,SEM_STRIKE_PRICE,SEM_OPTION_TYPE,SEM_TICK_SIZE,SEM_EXPIRY_FLAG,SEM_EXCH_INSTRUMENT_TYPE,SEM_SERIES,SM_SYMBOL_NAME
BSE,D,1161548,OPTSTK,0,SBIN-Dec2026-1100-CE,500.0,SBIN 31 DEC 1100 CALL,2026-12-31 15:30:00,1100.00000,CE,5.0000,M,OPTSTK,,SBINOPT
NSE,E,3045,EQUITY,0,SBIN,1.0,State Bank of India,,,,5.0000,NA,ES,EQ,STATE BANK OF INDIA
NSE,E,20959,EQUITY,0,719JK29,100.0,SDL JK 7.19% 2029,,,,1.0000,NA,DBT,SG,SDL JK 7.19% 2029
NSE,E,,EQUITY,0,ODD,1.0,Odd,,,,5.0000,NA,ES,EQ,ODD
NSE,E,601,EQUITY,0,HALF,1.0,Half,,,,5.0000,NA,ES,EQ,HALF
NSE,E,,EQUITY,0,HALF,1.0,Half,,,,5.0000,NA,ES,BE,HALF
NSE,E,501,EQUITY,0,TWICE,1.0,Twice,,,,5.0000,NA,ES,EQ,TWICE
NSE,E,502,EQUITY,0,TWICE,1.0,\"Twice, again\",,,,5.0000,NA,ES,BE,TWICE
BSE,E,500112,EQUITY,0,SBIN,1.0,State Bank of India,,,,5.0000,NA,ES,A,STATE BANK OF INDIA
";

const UPSTOX_NSE: &str = r#"[
{"segment":"NSE_EQ","instrument_type":"SG","instrument_key":"NSE_EQ|IN2920250163","exchange_token":"758718","trading_symbol":"749RJ35"},
{"segment":"NSE_EQ","instrument_type":"EQ","instrument_key":"NSE_EQ|INE062A01020","exchange_token":"3045","trading_symbol":"SBIN"},
{"segment":"NSE_EQ","instrument_type":"EQ","instrument_key":"NSE_EQ|INE1","exchange_token":"501","trading_symbol":"TWICE"},
{"segment":"NSE_EQ","instrument_type":"BE","instrument_key":"NSE_EQ|INE2","exchange_token":"502","trading_symbol":"TWICE"},
{"segment":"NSE_EQ","instrument_type":"EQ","instrument_key":null,"trading_symbol":"ODD"},
{"segment":"NSE_EQ","instrument_type":"EQ","instrument_key":"NSE_EQ|INE6","trading_symbol":"HALF"},
{"segment":"NSE_EQ","instrument_type":"BE","instrument_key":null,"trading_symbol":"HALF"},
{"segment":"NSE_FO","instrument_type":"CE","instrument_key":"NSE_FO|1","trading_symbol":null}]"#;

const UPSTOX_BSE: &str = r#"[
{"segment":"BSE_EQ","instrument_type":"F","instrument_key":"BSE_EQ|INE053F08270","exchange_token":"974629","trading_symbol":"775IRFC33"},
{"segment":"BSE_EQ","instrument_type":"A","instrument_key":"BSE_EQ|INE062A01020","exchange_token":"500112","trading_symbol":"SBIN"}]"#;

fn gz(text: &str) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(text.as_bytes()).unwrap();
    out.finish().unwrap()
}

/// Every request as (path, body), newest last.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// Serve `files` and accept any order. Unknown paths answer 500.
async fn serve(files: Vec<(&'static str, Vec<u8>)>) -> (String, Seen) {
    serve_published(files, "Last-Modified: Fri, 01 Jan 2100 00:00:00 GMT\r\n").await
}

/// [`serve`] with a chosen `Last-Modified` header line, or none.
async fn serve_published(
    files: Vec<(&'static str, Vec<u8>)>,
    published: &'static str,
) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let (head, body) = loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0usize);
                    if body.len() >= want {
                        break (head.to_string(), body.to_string());
                    }
                }
                if n == 0 {
                    break (text, String::new());
                }
            };
            let path = head.split(' ').nth(1).unwrap_or_default().to_string();
            log.lock().unwrap().push((path.clone(), body));
            let (status, reply) = if head.starts_with("POST") {
                let ok = r#"{"status":true,"orderId":"1","data":{"orderid":"1","order_id":"1"}}"#;
                ("200 OK", ok.as_bytes().to_vec())
            } else if let Some((_, file)) = files.iter().find(|(name, _)| *name == path) {
                ("200 OK", file.clone())
            } else {
                ("500 Internal Server Error", b"down".to_vec())
            };
            let top = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{published}Connection: close\r\n\r\n",
                reply.len()
            );
            let _ = sock.write_all(top.as_bytes()).await;
            // `/cut` loses its end on the way, inside the last cell.
            let sent = reply.len() - if path == "/cut" { 8 } else { 0 };
            let _ = sock.write_all(&reply[..sent]).await;
        }
    });
    (base, seen)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = format!("stockwise-instruments-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(id);
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn files(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.0) else {
            return Vec::new();
        };
        let name = |e: std::io::Result<std::fs::DirEntry>| {
            e.unwrap().file_name().to_string_lossy().to_string()
        };
        let mut names: Vec<String> = entries.map(name).collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn all_files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("/angel", ANGEL.into()),
        ("/dhan", DHAN.into()),
        ("/upstox-nse", gz(UPSTOX_NSE)),
        ("/upstox-bse", gz(UPSTOX_BSE)),
    ]
}

fn list(broker: ListBroker, base: &str, dir: &Path) -> InstrumentList {
    let paths: &[&str] = match broker {
        ListBroker::Angel => &["/angel"],
        ListBroker::Dhan => &["/dhan"],
        ListBroker::Upstox => &["/upstox-nse", "/upstox-bse"],
    };
    let urls = paths.iter().map(|p| format!("{base}{p}")).collect();
    InstrumentList::with_source(broker, urls, dir.to_path_buf()).unwrap()
}

fn order(symbol: &str) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: "c1".into(),
        instrument: symbol.parse().unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(2)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    }
}

fn at(raw: &str) -> DateTime<Utc> {
    raw.parse().unwrap()
}

/// 11:30 IST on a Tuesday.
const NOON: &str = "2026-12-22T06:00:00Z";
const BROKERS: [ListBroker; 3] = [ListBroker::Angel, ListBroker::Dhan, ListBroker::Upstox];

#[tokio::test]
async fn each_way_to_write_a_share_reaches_the_exchange_it_names() {
    let (base, _) = serve(all_files()).await;
    let dir = TempDir::new("exchange");
    for (broker, nse, bse) in [
        (ListBroker::Angel, "3045", "500112"),
        (ListBroker::Dhan, "3045", "500112"),
        (
            ListBroker::Upstox,
            "NSE_EQ|INE062A01020",
            "BSE_EQ|INE062A01020",
        ),
    ] {
        let list = list(broker, &base, &dir.0);
        for (symbol, id) in [
            ("NSE:SBIN", nse),
            ("SBIN.NS", nse),
            ("NSE:SBIN.NS", nse),
            ("NSE_EQ:SBIN", nse),
            ("BSE:SBIN", bse),
            ("SBIN.BO", bse),
            ("AUTO:SBIN.BO", bse),
            ("500112.BO", bse),
        ] {
            let found = list.resolve(&order(symbol), at(NOON)).await.unwrap();
            assert_eq!(found.id, id, "{broker:?} {symbol}");
        }
    }
}

#[tokio::test]
async fn an_unclear_unknown_or_doubled_share_is_refused() {
    let (base, seen) = serve(all_files()).await;
    let dir = TempDir::new("refused");
    for broker in BROKERS {
        let list = list(broker, &base, &dir.0);
        let before = seen.lock().unwrap().len();
        for (symbol, why) in [
            ("AUTO:SBIN", "does not say which exchange"),
            ("NSE:SBIN.BO", "names two exchanges"),
            ("BSE:SBIN.NS", "names two exchanges"),
            ("NYSE:SBIN", "not an NSE or BSE share"),
        ] {
            let err = list.resolve(&order(symbol), at(NOON)).await.unwrap_err();
            assert!(err.to_string().contains(why), "{symbol}: {err}");
        }
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "refused before a download"
        );
        for (symbol, why) in [
            ("NSE:SBI", "is not a share"),
            ("NSE:SBINN", "is not a share"),
            ("NSE:3045", "is not a share"),
            ("NSE:749RJ35", "is not a share"),
            ("NSE:719JK29", "is not a share"),
            ("NSE:8ABHF34", "is not a share"),
            ("BSE:930EFSL31", "is not a share"),
            ("BSE:775IRFC33", "is not a share"),
            ("NSE:TWICE", "matches more than one share"),
            ("NSE:HALF", "matches more than one share"),
            ("NSE:ODD", "has no id"),
            ("BSE:TWICE", "is not a share"),
        ] {
            let err = list.resolve(&order(symbol), at(NOON)).await.unwrap_err();
            assert!(err.to_string().contains(why), "{broker:?} {symbol}: {err}");
        }
    }
}

#[tokio::test]
async fn the_list_is_downloaded_once_a_day_and_older_days_are_removed() {
    let (base, seen) = serve(all_files()).await;
    let dir = TempDir::new("daily");
    std::fs::create_dir_all(&dir.0).unwrap();
    std::fs::write(dir.0.join("dhan-v2-2026-12-21.json"), "[]").unwrap();
    let requests = || seen.lock().unwrap().len();

    let first = list(ListBroker::Angel, &base, &dir.0);
    first.resolve(&order("SBIN.NS"), at(NOON)).await.unwrap();
    assert_eq!(requests(), 1);
    // Neither the same process nor a later one asks again that day.
    first.resolve(&order("SBIN.BO"), at(NOON)).await.unwrap();
    let second = list(ListBroker::Angel, &base, &dir.0);
    second.resolve(&order("SBIN.NS"), at(NOON)).await.unwrap();
    // 08:29 IST the next morning is before the new lists are out; 08:30 is after.
    let early = at("2026-12-23T02:59:00Z");
    second.resolve(&order("SBIN.NS"), early).await.unwrap();
    assert_eq!(requests(), 1);
    let next_day = at("2026-12-23T03:00:00Z");
    second.resolve(&order("SBIN.NS"), next_day).await.unwrap();
    assert_eq!(requests(), 2);
    assert_eq!(
        dir.files(),
        ["angel-v2-2026-12-23.json", "dhan-v2-2026-12-21.json"]
    );

    // A damaged file is fetched again, not trusted.
    std::fs::write(dir.0.join("angel-v2-2026-12-23.json"), "[{\"exch").unwrap();
    second.resolve(&order("SBIN.NS"), next_day).await.unwrap();
    assert_eq!(requests(), 3);
}

#[tokio::test]
async fn yesterdays_list_is_never_used_and_no_order_goes_out() {
    let (base, _) = serve(all_files()).await;
    // No list on this one, but it would accept an order.
    let (down, sent) = serve(Vec::new()).await;
    let dir = TempDir::new("stale");
    let yesterday = Utc::now() - chrono::Duration::days(1);
    for broker in BROKERS {
        let good = list(broker, &base, &dir.0);
        good.resolve(&order("SBIN.NS"), yesterday).await.unwrap();
    }
    for venue in venues(&down, &dir.0) {
        let err = venue.submit(&order("SBIN.NS")).await.unwrap_err();
        assert!(matches!(err, VenueError::Http(_)), "{err}");
    }
    let sent = sent.lock().unwrap();
    assert!(
        !sent.iter().any(|(path, _)| path.contains("rder")),
        "{sent:?}"
    );
}

#[tokio::test]
async fn a_list_the_broker_has_not_renewed_is_refused() {
    for published in ["", "Last-Modified: Tue, 01 Dec 2026 02:30:00 GMT\r\n"] {
        let (base, sent) = serve_published(all_files(), published).await;
        let dir = TempDir::new("late");
        for venue in venues(&base, &dir.0) {
            let err = venue.submit(&order("SBIN.NS")).await.unwrap_err();
            assert!(err.to_string().contains("has not published"), "{err}");
        }
        assert!(dir.files().is_empty());
        let sent = sent.lock().unwrap();
        assert!(!sent.iter().any(|(path, _)| path.contains("rder")));
    }

    // 02:30 GMT is 08:00 IST: good for that day, not for the next.
    let one_day = "Last-Modified: Tue, 22 Dec 2026 02:30:00 GMT\r\n";
    let (base, _) = serve_published(all_files(), one_day).await;
    let dir = TempDir::new("one-day");
    let list = list(ListBroker::Angel, &base, &dir.0);
    let order = order("SBIN.NS");
    assert!(
        list.resolve(&order, at("2026-12-23T03:00:00Z"))
            .await
            .is_err()
    );
    assert!(list.resolve(&order, at(NOON)).await.is_ok());
}

#[tokio::test]
async fn an_exchange_without_any_id_is_not_kept_as_the_days_list() {
    let no_nse_ids = DHAN
        .lines()
        .map(|line| match line.strip_prefix("NSE,E,") {
            Some(rest) => format!("NSE,E,,{}\n", rest.split_once(',').unwrap().1),
            None => format!("{line}\n"),
        })
        .collect::<String>();
    let (broken, _) = serve(vec![("/list", no_nse_ids.into())]).await;
    let (repaired, _) = serve(vec![("/list", DHAN.into())]).await;
    let dir = TempDir::new("no-ids");
    let from = |base: &str| {
        let urls = vec![format!("{base}/list")];
        InstrumentList::with_source(ListBroker::Dhan, urls, dir.0.clone()).unwrap()
    };
    let err = from(&broken).resolve(&order("SBIN.NS"), at(NOON)).await;
    assert!(matches!(err, Err(VenueError::Parse(_))), "{err:?}");
    assert!(dir.files().is_empty());
    let found = from(&repaired).resolve(&order("SBIN.NS"), at(NOON)).await;
    assert_eq!(found.unwrap().id, "3045");
}

#[tokio::test]
async fn a_list_saved_by_an_older_version_is_not_used() {
    let (base, seen) = serve(all_files()).await;
    let dir = TempDir::new("older");
    let list = list(ListBroker::Dhan, &base, &dir.0);
    assert!(list.resolve(&order("SBIN.NS"), at(NOON)).await.is_ok());
    let saved = dir.files().remove(0);
    // The older version had dropped the share without an id, which hides that HALF is unclear.
    let old = std::fs::read_to_string(dir.0.join(&saved)).unwrap();
    let mut rows: Vec<serde_json::Value> = serde_json::from_str(&old).unwrap();
    rows.retain(|row| row["id"] != "");
    std::fs::remove_file(dir.0.join(&saved)).unwrap();
    let old_name = saved.replace("-v2", "");
    std::fs::write(dir.0.join(&old_name), serde_json::to_vec(&rows).unwrap()).unwrap();

    let err = list.resolve(&order("HALF.NS"), at(NOON)).await.unwrap_err();
    assert!(err.to_string().contains("more than one share"), "{err}");
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(dir.files(), [saved], "the older file is removed");
}

#[tokio::test]
async fn a_list_that_cannot_be_saved_is_still_used() {
    let (base, seen) = serve(all_files()).await;
    let dir = TempDir::new("unsaved");
    std::fs::create_dir_all(&dir.0).unwrap();
    let blocked = dir.0.join("a-file");
    std::fs::write(&blocked, "").unwrap();
    let list = list(ListBroker::Dhan, &base, &blocked);
    for downloads in 1..=2 {
        let found = list.resolve(&order("SBIN.NS"), at(NOON)).await.unwrap();
        assert_eq!(found.id, "3045");
        assert_eq!(seen.lock().unwrap().len(), downloads);
    }
}

#[tokio::test]
async fn a_download_that_stops_early_is_an_error() {
    let (base, _) = serve(vec![("/cut", DHAN.into())]).await;
    let dir = TempDir::new("cut");
    let urls = vec![format!("{base}/cut")];
    let list = InstrumentList::with_source(ListBroker::Dhan, urls, dir.0.clone()).unwrap();
    assert!(list.resolve(&order("SBIN.NS"), at(NOON)).await.is_err());
    assert!(dir.files().is_empty());
}

#[tokio::test]
async fn a_cut_off_or_changed_list_is_an_error() {
    let (base, _) = serve(vec![("/list", format!("{DHAN}\n\n").into())]).await;
    let dir = TempDir::new("blank-end");
    let urls = vec![format!("{base}/list")];
    let list = InstrumentList::with_source(ListBroker::Dhan, urls, dir.0.clone()).unwrap();
    // Another process has already saved a later day's list; an earlier refresh must keep it.
    std::fs::create_dir_all(&dir.0).unwrap();
    std::fs::write(dir.0.join("dhan-v2-2999-01-01.json"), "[]").unwrap();
    assert!(list.resolve(&order("SBIN.NS"), at(NOON)).await.is_ok());
    assert_eq!(dir.files().len(), 2, "{:?}", dir.files());

    let half = &UPSTOX_NSE[..200];
    for (broker, file) in [
        (ListBroker::Angel, half.to_string()),
        (ListBroker::Angel, "[]".to_string()),
        (ListBroker::Dhan, DHAN.replace("SEM_SERIES", "SERIES")),
        // Ends before the BSE shares.
        (ListBroker::Dhan, DHAN.split("BSE,E").next().unwrap().into()),
        // Both exchanges are there, but the last row is cut off.
        (ListBroker::Dhan, format!("{}\nNSE,E,99", DHAN.trim_end())),
        (ListBroker::Upstox, "<html>busy</html>".to_string()),
    ] {
        let (base, _) = serve(vec![("/list", file.into())]).await;
        let dir = TempDir::new("broken");
        let urls = vec![format!("{base}/list")];
        let list = InstrumentList::with_source(broker, urls, dir.0.clone()).unwrap();
        let err = list.resolve(&order("SBIN.NS"), at(NOON)).await.unwrap_err();
        assert!(matches!(err, VenueError::Parse(_)), "{broker:?}: {err}");
        assert!(dir.files().is_empty());
    }
}

fn venues(base: &str, dir: &Path) -> [Box<dyn ExecutionVenue>; 3] {
    let secret = || Secret::new("test-token");
    let angel = AngelCredentials {
        api_key: secret(),
        jwt_token: secret(),
        client_local_ip: "127.0.0.1".into(),
        client_public_ip: "127.0.0.1".into(),
        mac_address: "00:00:00:00:00:00".into(),
    };
    let dhan = DhanCredentials {
        client_id: secret(),
        access_token: secret(),
    };
    let upstox = UpstoxCredentials {
        access_token: secret(),
    };
    let list = |broker| list(broker, base, dir);
    [
        Box::new(
            AngelVenue::with_base_url(angel, base)
                .unwrap()
                .with_instruments(list(ListBroker::Angel)),
        ),
        Box::new(
            DhanVenue::with_base_url(dhan, base)
                .unwrap()
                .with_instruments(list(ListBroker::Dhan)),
        ),
        Box::new(
            UpstoxVenue::with_base_url(upstox, base)
                .unwrap()
                .with_instruments(list(ListBroker::Upstox)),
        ),
    ]
}

#[tokio::test]
async fn orders_carry_the_brokers_own_id_and_the_right_exchange() {
    let (base, seen) = serve(all_files()).await;
    let dir = TempDir::new("submit");
    for venue in venues(&base, &dir.0) {
        let event = venue.submit(&order("SBIN.BO")).await.unwrap();
        assert!(
            matches!(event, ExecutionEvent::Accepted { .. }),
            "{event:?}"
        );
    }
    let bodies: Vec<serde_json::Value> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, body)| !body.is_empty())
        .map(|(_, body)| serde_json::from_str(body).unwrap())
        .collect();
    let [angel, dhan, upstox] = bodies.try_into().unwrap();
    assert_eq!(angel["symboltoken"], "500112");
    assert_eq!(angel["tradingsymbol"], "SBIN");
    assert_eq!(angel["exchange"], "BSE");
    assert_eq!(dhan["securityId"], "500112");
    assert_eq!(dhan["exchangeSegment"], "BSE_EQ");
    assert_eq!(upstox["instrument_token"], "BSE_EQ|INE062A01020");

    // The body's exchange follows the listing for NSE too.
    let nse = |broker| {
        let list = list(broker, &base, &dir.0);
        async move { list.resolve(&order("SBIN.NS"), Utc::now()).await.unwrap() }
    };
    let listing: Listing = nse(ListBroker::Angel).await;
    let body = angel::build_submit_body(&listing, &order("SBIN.NS")).unwrap();
    assert_eq!(
        (
            &body["tradingsymbol"],
            &body["symboltoken"],
            &body["exchange"]
        ),
        (&"SBIN-EQ".into(), &"3045".into(), &"NSE".into())
    );
    let listing = nse(ListBroker::Dhan).await;
    let body = dhan::build_submit_body("cid", &listing, &order("SBIN.NS")).unwrap();
    assert_eq!(body["exchangeSegment"], "NSE_EQ");
    let listing = nse(ListBroker::Upstox).await;
    let body = upstox::build_submit_body(&listing, &order("SBIN.NS")).unwrap();
    assert_eq!(body["instrument_token"], "NSE_EQ|INE062A01020");
}
