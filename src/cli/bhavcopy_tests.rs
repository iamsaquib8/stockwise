use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HOLIDAY: &str = "2024-07-17";
const SATURDAY_SESSION: &str = "2024-07-20";
const EX_DATE: &str = "2024-07-15";

pub(super) fn day(raw: &str) -> NaiveDate {
    raw.parse().unwrap()
}

/// An invented exchange with one bonus of 1:1, a holiday and a Saturday session.
#[derive(Default)]
pub(super) struct Exchange {
    pub(super) requests: Vec<String>,
    /// Answer this status to every request after so many.
    fail_after: Option<(usize, &'static str)>,
    /// The bundle whose corporate-action list is empty.
    empty_list: Option<&'static str>,
    /// A session whose file is answered with 404.
    gone: Option<&'static str>,
    /// The bundle that lists a split of another share without its ex-date.
    undated: Option<String>,
}

fn is_open(d: NaiveDate) -> bool {
    d == day(SATURDAY_SESSION) || (!is_weekend(d) && d != day(HOLIDAY))
}

/// A close as traded: about 1000 before the bonus and 500 after.
fn close(d: NaiveDate) -> Decimal {
    let base = if d < day(EX_DATE) {
        dec!(1000)
    } else {
        dec!(500)
    };
    base + Decimal::from(d.ordinal() % 7)
}

fn session_before(d: NaiveDate) -> NaiveDate {
    (1..)
        .map(|n| d - Days::new(n))
        .find(|d| is_open(*d))
        .unwrap()
}

/// A zip archive holding `text` uncompressed.
pub(super) fn zip(name: &str, text: &str) -> Vec<u8> {
    let u32s = |n: usize| u32::try_from(n).unwrap().to_le_bytes();
    let mut shared = vec![20, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    shared.extend(stockwise_vault::crc32(text.as_bytes()).to_le_bytes());
    shared.extend(u32s(text.len()));
    shared.extend(u32s(text.len()));
    shared.extend([u8::try_from(name.len()).unwrap(), 0, 0, 0]);
    let mut out = [
        b"PK\x03\x04".as_slice(),
        &shared,
        name.as_bytes(),
        text.as_bytes(),
    ]
    .concat();
    let start = out.len();
    out.extend(b"PK\x01\x02\x14\x00");
    out.extend(&shared);
    out.extend([0; 14]);
    out.extend(name.as_bytes());
    let size = out.len() - start;
    out.extend(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    out.extend(u32s(size));
    out.extend(u32s(start));
    out.extend([0, 0]);
    out
}

fn answer(path: &str) -> Option<Vec<u8>> {
    let file = path.rsplit('/').next().unwrap();
    let date = |text: &str, format: &str| NaiveDate::parse_from_str(text, format).unwrap();
    if let Some(rest) = file.strip_prefix("PR") {
        let d = date(&rest[..6], "%d%m%y");
        let mut text = "SERIES,SYMBOL,SECURITY,RECORD_DT,BC_STRT_DT,BC_END_DT,EX_DT,ND_STRT_DT,ND_END_DT,PURPOSE\n".to_string();
        // Listed for two series, and from days before the ex-date.
        for series in ["BE", "EQ"] {
            text.push_str(&format!(
                "{series},ACME,Acme,15/07/2024, , ,15/07/2024, , ,BONUS 1:1                \n"
            ));
        }
        return is_open(d).then(|| zip("Bc.csv", &text));
    }
    let (d, old) = if let Some(rest) = file.strip_prefix("cm") {
        (date(&rest[..9], "%d%b%Y"), true)
    } else {
        let rest = file.strip_prefix("BhavCopy_NSE_CM_0_0_0_").unwrap();
        (date(&rest[..8], "%Y%m%d"), false)
    };
    // Each layout is served only for its own dates.
    if !is_open(d) || old != (d <= day("2024-07-05")) {
        return None;
    }
    let (now, before) = (close(d), close(session_before(d)));
    let text = if old {
        format!(
            "SYMBOL,SERIES,OPEN,HIGH,LOW,CLOSE,LAST,PREVCLOSE,TOTTRDQTY,TIMESTAMP,\n\
             ACME,EQ,{now},{now},{now},{now},{now},{before},100,{},\n",
            d.format("%d-%b-%Y").to_string().to_uppercase()
        )
    } else {
        format!(
            "TradDt,TckrSymb,SctySrs,OpnPric,HghPric,LwPric,ClsPric,PrvsClsgPric,TtlTradgVol\n\
             {d},ACME,EQ,{now},{now},{now},{now},{before},100\n\
             {d},OTHER,BE,7,7,7,7,7,5\n\
             {d},BROKEN,EQ,7,6,8,7,7,5\n"
        )
    };
    Some(zip("prices.csv", &text))
}

pub(super) async fn serve(exchange: Exchange) -> (BhavcopyClient, Arc<Mutex<Exchange>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let shared = Arc::new(Mutex::new(exchange));
    let state = shared.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0; 8_192];
            let n = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..n]).to_string();
            let path = request.split(' ').nth(1).unwrap().to_string();
            let (status, body) = {
                let mut exchange = state.lock().unwrap();
                exchange.requests.push(path.clone());
                match exchange.fail_after {
                    Some((n, status)) if exchange.requests.len() > n => (status, Vec::new()),
                    _ if exchange.empty_list.is_some_and(|name| path.contains(name)) => {
                        ("200 OK", zip("Bc.csv", ""))
                    }
                    _ if exchange.gone.is_some_and(|name| path.contains(name)) => {
                        ("404 Not Found", b"<html>".to_vec())
                    }
                    _ if exchange.undated.as_ref().is_some_and(|n| path.contains(n)) => (
                        "200 OK",
                        zip(
                            "Bc.csv",
                            "SERIES,SYMBOL,EX_DT,PURPOSE\nEQ,OTHER,,CNSLDATNRE1 TO RS10\n",
                        ),
                    ),
                    _ => match answer(&path) {
                        Some(body) => ("200 OK", body),
                        None => ("404 Not Found", b"<html>".to_vec()),
                    },
                }
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        }
    });
    (BhavcopyClient::with_base(&base).unwrap(), shared)
}

pub(super) struct TempVault(PathBuf, pub(super) Vault);

impl TempVault {
    pub(super) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-bhavcopy-{name}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let vault = Vault::open(&dir).unwrap();
        Self(dir, vault)
    }
}

impl Drop for TempVault {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn acme() -> InstrumentId {
    "ACME.NS".parse().unwrap()
}

fn acme_actions(store: &Store, bars: &[Bar]) -> Result<Listed> {
    let part = Part {
        symbol: "ACME".into(),
        raw: "NSE-RAW:ACME.NS".parse().unwrap(),
        first: day("2010-01-01"),
        last: day("2100-01-01"),
    };
    stored_actions(store, DayFile::NseShares, &ListedAs::Parts(&[part]), bars)
}

async fn sync_acme(client: &BhavcopyClient, vault: &Vault, from: &str, to: &str) -> Result<Synced> {
    let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
    sync(
        client,
        vault,
        Source::Nse,
        Some(&wanted),
        day(from),
        day(to),
    )
    .await
}

async fn load(vault: &Vault, from: &str, to: &str) -> Vec<Bar> {
    let (from, to) = date_range(Some(from), Some(to)).unwrap();
    load_bars(Source::Nse, vault, &acme(), KIND, from, to, 0)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_month_with_a_format_switch_a_holiday_and_a_bonus() {
    let (client, exchange) = serve(Exchange::default()).await;
    let vault = TempVault::new("month");
    let synced = sync_acme(&client, &vault.1, "2024-07-01", "2024-07-31")
        .await
        .unwrap();
    // 23 weekdays, less the holiday, plus the Saturday session.
    assert_eq!((synced.sessions, synced.bars), (23, 23));
    assert_eq!(
        synced.bad_rows, 0,
        "a bad row of another share is not our concern"
    );
    let asked = |weekend: &str| {
        let name = weekend.replace('-', "");
        exchange
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.contains(&name))
    };
    assert!(
        asked(SATURDAY_SESSION),
        "a break in the closes shows a missed session"
    );
    assert!(!asked("2024-07-13"), "an ordinary weekend is not asked for");

    // Stored as traded, away from any other venue's series.
    let raw: InstrumentId = "NSE-RAW:ACME.NS".parse().unwrap();
    let stored = vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap();
    assert_eq!(stored[0].close.as_decimal(), close(day("2024-07-01")));
    assert!(
        vault
            .1
            .read_bars(&acme(), KIND, 0, i64::MAX)
            .unwrap()
            .is_empty()
    );

    // Read with the bonus applied once, on the ex-date.
    let bars = load(&vault.1, "2024-07-01", "2024-07-31").await;
    assert_eq!(bars.len(), 23);
    for bar in &bars {
        let d = date_of(bar.open_ts_ns);
        let before = d < day(EX_DATE);
        let factor = if before { dec!(2) } else { dec!(1) };
        assert_eq!(bar.close.as_decimal(), close(d) / factor, "{d}");
        assert_eq!(bar.volume, dec!(100) * factor, "{d}");
        assert_eq!(bar.instrument, acme());
    }

    // Another symbol of the same days needs no download at all.
    let before = exchange.lock().unwrap().requests.len();
    let other = Wanted::new(Source::Nse, &"OTHER.NS".parse().unwrap()).unwrap();
    let (from, to) = (day("2024-07-01"), day("2024-07-31"));
    let synced = sync(&client, &vault.1, Source::Nse, Some(&other), from, to)
        .await
        .unwrap();
    assert_eq!(synced.bars, 18);
    assert_eq!(exchange.lock().unwrap().requests.len(), before);
}

#[tokio::test]
async fn an_empty_action_list_is_replaced_by_the_one_before() {
    let vault = TempVault::new("empty-list");
    let (client, _) = serve(Exchange {
        empty_list: Some("PR150724"),
        ..Exchange::default()
    })
    .await;
    sync_acme(&client, &vault.1, "2024-07-08", "2024-07-19")
        .await
        .unwrap();
    let store = Store::new(&vault.1);
    let raw: InstrumentId = "NSE-RAW:ACME.NS".parse().unwrap();
    let bars = vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap();
    let found = acme_actions(&store, &bars).unwrap();
    assert_eq!((found.actions.len(), found.unlisted.len()), (1, 0));
    assert_eq!(found.actions[0].ex_date, day(EX_DATE));
    assert!(found.doubts.is_empty(), "the price halved");
    // With no list near the day, the user is told that it is not covered.
    for d in store.days(DayFile::NseActions).unwrap() {
        std::fs::remove_file(store.path(DayFile::NseActions, d)).unwrap();
    }
    let found = acme_actions(&store, &bars).unwrap();
    assert!(found.actions.is_empty());
    assert!(found.unlisted.contains(&day(EX_DATE)));
}

#[test]
fn both_lists_around_an_ex_date_count_and_each_action_once() {
    // Actions applied and doubts, when the share goes from 100 to `open` on the 3rd.
    let found = |open: Decimal, before: &[(&str, &str)], own: &[(&str, &str)]| {
        let days: [Listing; 3] = [(1, dec!(100), &[]), (2, dec!(100), before), (3, open, own)];
        let vault = listed("lists", &days);
        let raw = "NSE-RAW:ACME.NS".parse().unwrap();
        let bars = vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap();
        let found = acme_actions(&Store::new(&vault.1), &bars).unwrap();
        assert!(found.unlisted.is_empty());
        (found.actions.len(), found.doubts.len())
    };
    let (bonus, split) = (("03", "BONUS 1:1"), ("03", "FVSPLT FRM RS 2 TO RE 1"));
    let (half, same) = (dec!(51), dec!(98));
    assert_eq!(found(half, &[bonus], &[bonus]), (1, 0));
    assert_eq!(found(half, &[bonus], &[]), (1, 0), "left out on the day");
    assert_eq!(found(half, &[], &[bonus]), (1, 0), "announced late");
    let both = found(dec!(24), &[bonus, split], &[]);
    assert_eq!(both, (2, 0), "same ratio, two actions");
    assert_eq!(found(dec!(24), &[bonus, split], &[split]), (2, 0));
    let later = [("10", "BONUS 1:1")];
    assert_eq!(found(same, &[bonus], &later), (0, 0), "postponed");
    assert_eq!(found(same, &[bonus], &[]), (0, 1), "called off");
    assert_eq!(found(half, &[bonus, split], &[]), (0, 1), "one of two");
    let small = [("03", "BONUS 1:10")];
    assert_eq!(found(dec!(91), &small, &[]), (1, 1), "could be either");
}

#[tokio::test]
async fn an_interrupted_run_carries_on_and_never_turns_an_error_into_a_holiday() {
    let vault = TempVault::new("resume");
    let (client, first) = serve(Exchange {
        fail_after: Some((9, "403 Forbidden")),
        ..Exchange::default()
    })
    .await;
    let failed = sync_acme(&client, &vault.1, "2024-07-01", "2024-07-31").await;
    assert!(failed.unwrap_err().to_string().contains("refused"));
    assert_eq!(
        first.lock().unwrap().requests.len(),
        10,
        "a refusal is not retried"
    );
    assert_eq!(load(&vault.1, "2024-07-01", "2024-07-04").await.len(), 4);
    let closed = |d: &str| {
        let store = Store::new(&vault.1);
        matches!(
            store.read(DayFile::NseShares, day(d)).unwrap(),
            Stored::Closed
        )
    };
    assert!(!closed("2024-07-05"));

    let (client, second) = serve(Exchange::default()).await;
    let synced = sync_acme(&client, &vault.1, "2024-07-01", "2024-07-31")
        .await
        .unwrap();
    assert_eq!(synced.sessions, 19);
    let all: Vec<String> = [&first, &second]
        .iter()
        .flat_map(|e| e.lock().unwrap().requests.clone())
        .collect();
    let unique: BTreeSet<_> = all.iter().collect();
    assert_eq!(
        all.len(),
        unique.len() + 1,
        "only the refused file is asked for twice"
    );
    assert_eq!(load(&vault.1, "2024-07-01", "2024-07-31").await.len(), 23);
    assert!(closed(HOLIDAY));
}

#[tokio::test]
async fn the_bars_that_get_a_strategy_ready_are_only_the_saved_ones() {
    let (client, _exchange) = serve(Exchange::default()).await;
    let vault = TempVault::new("lead");
    sync_acme(&client, &vault.1, "2024-07-01", "2024-07-31")
        .await
        .unwrap();
    let with_lead = async |from: &str| {
        let (from, to) = date_range(Some(from), Some("2024-07-31")).unwrap();
        let lead = 400 * DAY_NS;
        load_bars(Source::Nse, &vault.1, &acme(), KIND, from, to, lead).await
    };
    // Over a year of files is missing before the first saved day, and that is no reason to stop.
    assert_eq!(with_lead("2024-07-01").await.unwrap().len(), 23);
    // The saved bars before the test come along, adjusted for the bonus after them.
    let bars = with_lead("2024-07-22").await.unwrap();
    assert_eq!(bars.len(), 23);
    assert_eq!(
        bars[0].close.as_decimal(),
        close(day("2024-07-01")) / dec!(2)
    );
}

#[test]
fn bars_before_a_hole_do_not_get_a_strategy_ready() {
    let at = |days: &[i64]| -> Vec<Bar> {
        let price = Price::try_new(dec!(100)).unwrap();
        let bar = |d: &i64| Bar {
            instrument: acme(),
            open_ts_ns: d * DAY_NS,
            close_ts_ns: d * DAY_NS + 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1),
        };
        days.iter().map(bar).collect()
    };
    let from = 100 * DAY_NS;
    assert_eq!(without_hole(&at(&[60, 95, 99, 100, 101]), from, KIND), 1);
    assert_eq!(without_hole(&at(&[60, 70, 100]), from, KIND), 2);
    assert_eq!(without_hole(&at(&[91, 95, 100]), from, KIND), 0);
    assert_eq!(without_hole(&at(&[100, 130]), from, KIND), 0);
}

#[tokio::test]
async fn a_day_without_a_file_is_a_holiday_only_once_a_later_file_exists() {
    let vault = TempVault::new("holiday");
    let (client, exchange) = serve(Exchange::default()).await;
    sync_acme(&client, &vault.1, "2024-07-15", HOLIDAY)
        .await
        .unwrap();
    let left_out = |to| {
        let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
        missing_days(
            &vault.1,
            Source::Nse,
            Some(&wanted),
            day("2024-07-15"),
            day(to),
        )
        .unwrap()
    };
    assert_eq!(left_out(HOLIDAY), [day(HOLIDAY)]);
    let store = Store::new(&vault.1);
    let stored = || store.read(DayFile::NseShares, day(HOLIDAY)).unwrap();
    assert!(matches!(stored(), Stored::Unknown));

    sync_acme(&client, &vault.1, "2024-07-15", "2024-07-18")
        .await
        .unwrap();
    assert!(matches!(stored(), Stored::Closed));
    assert!(left_out("2024-07-18").is_empty(), "a known holiday");
    let before = exchange.lock().unwrap().requests.len();
    sync_acme(&client, &vault.1, "2024-07-15", "2024-07-18")
        .await
        .unwrap();
    assert_eq!(exchange.lock().unwrap().requests.len(), before);
}

#[tokio::test]
async fn files_that_moved_are_an_error_not_a_long_holiday() {
    let vault = TempVault::new("moved");
    let (client, _) = serve(Exchange {
        fail_after: Some((0, "404 Not Found")),
        ..Exchange::default()
    })
    .await;
    let failed = sync_acme(&client, &vault.1, "2024-07-01", "2024-07-31").await;
    assert!(failed.unwrap_err().to_string().contains("no daily files"));
}

#[tokio::test]
async fn a_whole_market_load_covers_every_share() {
    let vault = TempVault::new("market");
    let (client, exchange) = serve(Exchange::default()).await;
    let (first, last) = (day("2024-07-08"), day("2024-07-12"));
    let synced = sync(&client, &vault.1, Source::Nse, None, first, last)
        .await
        .unwrap();
    assert_eq!((synced.bars, synced.bad_rows), (10, 5));
    let (from, to) = (Some("2024-07-08"), Some("2024-07-12"));
    pull_with(
        &client,
        &vault.1,
        Source::Nse,
        None,
        from,
        to,
        OutputFormat::Csv,
    )
    .await
    .unwrap();
    let before = exchange.lock().unwrap().requests.len();
    for symbol in ["ACME.NS", "NSE:OTHER"] {
        pull_with(
            &client,
            &vault.1,
            Source::Nse,
            Some(symbol),
            from,
            to,
            OutputFormat::Csv,
        )
        .await
        .unwrap();
    }
    assert_eq!(exchange.lock().unwrap().requests.len(), before);
    let missing = pull_with(
        &client,
        &vault.1,
        Source::Nse,
        Some("BROKEN.NS"),
        from,
        to,
        OutputFormat::Csv,
    );
    assert!(
        missing
            .await
            .unwrap_err()
            .to_string()
            .contains("not in the NSE files")
    );
    assert!(vault.1.verify_all(None).unwrap().iter().all(|r| r.ok));
}

#[test]
fn ratios_compound_and_unreadable_actions_change_nothing() {
    let bar = |d: &str, price| flat_bar(&acme(), day(d), price);
    let action = |d: &str, effect| CorporateAction {
        symbol: "ACME".into(),
        ex_date: day(d),
        kind: "split",
        effect,
    };
    let ratio = |num, den| ActionEffect::Factor { num, den };
    let actions = [
        action("2024-01-02", ratio(dec!(3), dec!(4))),
        action("2024-01-03", ratio(dec!(2), dec!(10))),
        action("2024-01-04", ActionEffect::Unknown("DEMERGER".into())),
    ];
    let mut bars = vec![
        bar("2024-01-01", dec!(100)),
        bar("2024-01-02", dec!(75)),
        bar("2024-01-03", dec!(15)),
        bar("2024-01-04", dec!(5)),
    ];
    adjust(&mut bars, &actions).unwrap();
    let closes: Vec<Decimal> = bars.iter().map(|b| b.close.as_decimal()).collect();
    assert_eq!(closes, [dec!(15), dec!(15), dec!(15), dec!(5)]);
    assert_eq!(bars[0].volume, dec!(2000));
    assert_eq!(jumps(&bars, &actions), ["2024-01-04 (15 to 5)"]);
}

#[test]
fn symbols_map_to_their_exchange_only() {
    let wanted = |source, raw: &str| Wanted::new(source, &raw.parse().unwrap());
    for (source, raw, want) in [
        (Source::Nse, "M&M.NS", "NSE-RAW:M&M.NS"),
        (Source::Nse, "NSE:RELIANCE", "NSE-RAW:RELIANCE.NS"),
        (Source::Nse, "^NSEI", "NSE-RAW:^NSEI"),
        (Source::Bse, "500325.BO", "BSE-RAW:500325.BO"),
    ] {
        assert_eq!(wanted(source, raw).unwrap().raw.to_string(), want);
    }
    for (source, raw) in [
        (Source::Nse, "RELIANCE"),
        (Source::Nse, "RELIANCE.BO"),
        (Source::Bse, "RELIANCE.NS"),
        (Source::Bse, "^NSEI"),
        (Source::Nse, "AAPL"),
        (Source::Nse, "^GSPC"),
    ] {
        assert!(wanted(source, raw).is_err(), "{raw}");
    }
    assert!(refuse_raw(&"NSE-RAW:RELIANCE.NS".parse().unwrap()).is_err());
}

fn stored_days(vault: &Vault, symbol: &str) -> Vec<NaiveDate> {
    let raw: InstrumentId = format!("NSE-RAW:{symbol}.NS").parse().unwrap();
    let bars = vault.read_bars(&raw, KIND, 0, i64::MAX).unwrap();
    bars.iter().map(|b| date_of(b.open_ts_ns)).collect()
}

/// A day of March 2023, the price, and `(ex-day, purpose)` rows of that day's action list.
type Listing<'a> = (u32, Decimal, &'a [(&'a str, &'a str)]);

/// A vault with ACME on `days`.
fn listed(name: &str, days: &[Listing]) -> TempVault {
    let vault = TempVault::new(name);
    let store = Store::new(&vault.1);
    let raw: InstrumentId = "NSE-RAW:ACME.NS".parse().unwrap();
    let mut bars = Vec::new();
    for (d, price, rows) in days {
        let d = NaiveDate::from_ymd_opt(2023, 3, *d).unwrap();
        let mut text = "SERIES,SYMBOL,EX_DT,PURPOSE\n".to_string();
        for (ex, purpose) in *rows {
            let ex = if ex.is_empty() {
                String::new()
            } else {
                format!("{ex}/03/2023")
            };
            text.push_str(&format!("EQ,ACME,{ex},{purpose}\n"));
        }
        let list = store.path(DayFile::NseActions, d);
        store.write(&list, text.as_bytes()).unwrap();
        let prices = store.path(DayFile::NseShares, d);
        store.write(&prices, b"").unwrap();
        bars.push(flat_bar(&raw, d, *price));
    }
    vault.1.write_bars(&raw, KIND, &bars).unwrap();
    let (first, last) = (bars[0].open_ts_ns, bars[bars.len() - 1].open_ts_ns);
    let start = day_ns(date_of(first));
    let end = day_ns(date_of(last)) + DAY_NS - 1;
    vault.1.add_coverage(&raw, KIND, start, end).unwrap();
    vault
}

fn flat_bar(id: &InstrumentId, d: NaiveDate, price: Decimal) -> Bar {
    let row = DayRow {
        symbol: "ACME".into(),
        code: String::new(),
        isin: String::new(),
        open: price,
        high: price,
        low: price,
        close: price,
        prev_close: price,
        volume: dec!(300),
    };
    bar_of(&row, id, d).unwrap()
}

const BONUS: &str = "BONUS 2:1";
const SPLIT: &str = "FVSPLT FRM RS 10 TO RE 1";

/// Announced for the 3rd, dropped from that day's list, and done on the 8th.
fn postponed(name: &str) -> TempVault {
    let (third, eighth) = (
        [("03", BONUS), ("03", SPLIT)],
        [("08", BONUS), ("08", SPLIT)],
    );
    listed(
        name,
        &[
            (1, dec!(150), &third),
            (2, dec!(150), &third),
            (3, dec!(150), &[]),
            (6, dec!(150), &eighth),
            (7, dec!(150), &eighth),
            (8, dec!(5), &[]),
        ],
    )
}

#[tokio::test]
async fn a_postponed_split_is_applied_once() {
    let vault = postponed("postponed");
    let bars = load(&vault.1, "2023-03-01", "2023-03-08").await;
    let closes: Vec<Decimal> = bars.iter().map(|b| b.close.as_decimal()).collect();
    assert_eq!(closes, [dec!(5); 6], "150 / 30 on every day before the 8th");
}

#[test]
fn a_split_that_was_called_off_is_warned_about() {
    let vault = postponed("called-off");
    let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
    let got = read_adjusted(&vault.1, Source::Nse, &wanted, &acme(), 0, i64::MAX).unwrap();
    assert_eq!(got.actions.len(), 2, "both on the 8th");
    assert_eq!(got.warnings.len(), 1, "{:?}", got.warnings);
    assert!(got.warnings[0].contains("2023-03-03"), "{:?}", got.warnings);
}

#[test]
fn a_ratio_that_the_price_did_not_follow_is_reported() {
    // A split of 5 to 1 was applied on the 2nd, but the share opened where it had closed.
    let bars = [
        flat_bar(&acme(), day("2024-01-01"), dec!(20)),
        flat_bar(&acme(), day("2024-01-02"), dec!(100)),
    ];
    let split = CorporateAction {
        symbol: "ACME".into(),
        ex_date: day("2024-01-02"),
        kind: "split",
        effect: ActionEffect::Factor {
            num: dec!(2),
            den: dec!(10),
        },
    };
    assert_eq!(
        jumps(&bars, std::slice::from_ref(&split)),
        ["2024-01-02 (20 to 100)"]
    );

    // A bonus of 1:10 moves little, but no change at all does not show it.
    let bars = [
        flat_bar(&acme(), day("2024-01-01"), dec!(100)),
        flat_bar(&acme(), day("2024-01-02"), dec!(110)),
    ];
    let bonus = CorporateAction {
        kind: "bonus",
        effect: ActionEffect::Factor {
            num: dec!(10),
            den: dec!(11),
        },
        ..split
    };
    assert_eq!(jumps(&bars, &[bonus]), ["2024-01-02 (100 to 110)"]);
}

#[test]
fn a_split_changes_neither_the_volume_limit_nor_the_price_of_size() {
    use stockwise_engine::{
        CostModel, DividendSet, FillModel, FillTiming, ReplayConfig, TomlStrategySpec,
        run_replay_after,
    };
    use stockwise_types::{Currency, MarketEvent, Money, RiskLimits};
    // As traded: 1,000 shares a day at 200, and after a split of 2 to 1 2,000 a day at 100.
    let first = day("2024-01-01");
    let raw: Vec<Bar> = (0..10)
        .map(|n| {
            let (price, volume) = if n < 5 { (200, 1_000) } else { (100, 2_000) };
            let mut bar = flat_bar(&acme(), first + Days::new(n), Decimal::from(price));
            bar.volume = Decimal::from(volume);
            bar
        })
        .collect();
    let split = CorporateAction {
        symbol: "ACME".into(),
        ex_date: first + Days::new(5),
        kind: "split",
        effect: ActionEffect::Factor {
            num: dec!(1),
            den: dec!(2),
        },
    };
    let mut adjusted = raw.clone();
    adjust(&mut adjusted, &[split]).unwrap();

    // Asks for 1,000 shares on the first day after `before`, and gets them on the next.
    let bought = |bars: &[Bar], before: usize| {
        let spec: TomlStrategySpec = toml::from_str(
            "name = 'b'\nkind = 'rules'\norder_qty = '1000'\nentry = ['close > 1']\nexit = ['close < 1']",
        )
        .unwrap();
        let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
        let config = ReplayConfig {
            initial_cash: Money::new(dec!(1_000_000), Currency::INR),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(1_000_000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(1_000_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: FillModel::default(),
            dividends: DividendSet::default(),
        };
        let (earlier, tested) = events.split_at(before);
        let mut strategy = spec.build().unwrap();
        let result = run_replay_after(strategy.as_mut(), earlier, tested, &config).unwrap();
        let fill = &result.fills[0];
        (fill.fill_qty.as_decimal(), fill.fill_price.as_decimal())
    };
    // Both sides of the split: a tenth of 2,000 of today's shares, and no move to pay for.
    for before in [2, 6] {
        assert_eq!(
            bought(&adjusted, before),
            (dec!(200), dec!(100)),
            "{before}"
        );
    }
    // Prices as traded show a fall that never was, so size costs more.
    let (qty, price) = bought(&raw, 6);
    assert_eq!(qty, dec!(200));
    assert!(price > dec!(101), "{price}");
}

#[tokio::test]
async fn an_undated_split_of_another_share_does_not_hold_back_prices() {
    let vault = TempVault::new("undated");
    // A list is waited for while its day is under a week old, so count back from today.
    let today = today_in_india();
    let mut open = (1..).map(|n| today - Days::new(n)).filter(|d| is_open(*d));
    let last = open.next().unwrap();
    let undated = open.next().unwrap();
    let from = open.next().unwrap();
    let (client, _) = serve(Exchange {
        undated: Some(undated.format("PR%d%m%y").to_string()),
        ..Exchange::default()
    })
    .await;
    sync_acme(&client, &vault.1, &from.to_string(), &last.to_string())
        .await
        .unwrap();
    assert_eq!(stored_days(&vault.1, "ACME"), [from, undated, last]);
}

#[tokio::test]
async fn a_session_without_a_file_is_asked_for_again() {
    let vault = TempVault::new("gone");
    let (client, _) = serve(Exchange {
        gone: Some("CM_0_0_0_20240724"),
        ..Exchange::default()
    })
    .await;
    // Every second try still has no file, which must not turn the day into a holiday.
    for _ in 0..2 {
        sync_acme(&client, &vault.1, "2024-07-22", "2024-07-31")
            .await
            .unwrap();
        assert_eq!(stored_days(&vault.1, "ACME").len(), 7);
    }
    let (client, exchange) = serve(Exchange::default()).await;
    sync_acme(&client, &vault.1, "2024-07-22", "2024-07-31")
        .await
        .unwrap();
    assert_eq!(stored_days(&vault.1, "ACME").len(), 8);
    let asked = exchange.lock().unwrap().requests.len();
    assert_eq!(asked, 2, "only that day's prices and actions");
}

#[tokio::test]
async fn a_first_day_without_a_file_is_compared_with_the_session_before() {
    let vault = TempVault::new("first-day");
    let (client, _) = serve(Exchange {
        gone: Some("CM_0_0_0_20240724"),
        ..Exchange::default()
    })
    .await;
    let closed = |d: &str| {
        let stored = Store::new(&vault.1).read(DayFile::NseShares, day(d));
        matches!(stored.unwrap(), Stored::Closed)
    };
    sync_acme(&client, &vault.1, "2024-07-24", "2024-07-26")
        .await
        .unwrap();
    assert!(!closed("2024-07-24"), "a session is no holiday");
    sync_acme(&client, &vault.1, HOLIDAY, "2024-07-19")
        .await
        .unwrap();
    assert!(closed(HOLIDAY), "the 18th continues from the 16th");
}

#[test]
fn an_undated_split_warns_the_owner_of_that_share_once() {
    let odd = [("", "CNSLDATNRE1 TO RS10")];
    let price = dec!(100);
    let vault = listed(
        "undated-own",
        &[(1, price, &odd), (2, price, &odd), (3, price, &[])],
    );
    let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
    let got = read_adjusted(&vault.1, Source::Nse, &wanted, &acme(), 0, i64::MAX).unwrap();
    assert!(got.actions.is_empty());
    assert_eq!(got.warnings.len(), 1, "{:?}", got.warnings);
    assert!(got.warnings[0].contains("CNSLDATNRE1 TO RS10"));
}

#[tokio::test]
async fn days_without_prices_are_named() {
    let vault = TempVault::new("missing-days");
    let (client, _) = serve(Exchange {
        gone: Some("CM_0_0_0_20240724"),
        ..Exchange::default()
    })
    .await;
    sync_acme(&client, &vault.1, "2024-07-22", "2024-07-26")
        .await
        .unwrap();
    let (from, to) = date_range(Some("2024-07-22"), Some("2024-07-26")).unwrap();
    let missing = missing_for(Source::Nse, &vault.1, &acme(), from, to).unwrap();
    let missing = missing.unwrap();
    assert_eq!(missing.days, ["2024-07-24"], "the last day has its file");
    assert!(missing.text().contains("no ACME.NS prices for 2024-07-24"));
    let segments = vault.1.list_segments(None).unwrap();
    let json = with_missing_days(&segments, &missing).unwrap();
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json[0]["missing_days"][0], "2024-07-24");
    assert_eq!(json[0]["period"], "2024-07", "the other keys stay");
}

#[tokio::test]
async fn a_damaged_month_of_exchange_prices_is_built_again_from_the_saved_files() {
    for whole_market in [false, true] {
        let (client, exchange) = serve(Exchange::default()).await;
        let vault = TempVault::new("damaged");
        let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
        let only = (!whole_market).then_some(&wanted);
        let (from, to) = (day("2024-07-08"), day("2024-08-09"));
        sync(&client, &vault.1, Source::Nse, only, from, to)
            .await
            .unwrap();
        let before = load(&vault.1, "2024-07-08", "2024-08-09").await;
        let segments = vault.1.list_segments(Some(&wanted.raw)).unwrap();
        std::fs::write(vault.0.join(&segments[0].rel_path), b"half a file").unwrap();

        let asked = exchange.lock().unwrap().requests.len();
        let after = load(&vault.1, "2024-07-08", "2024-08-09").await;
        assert_eq!(after, before);
        assert_eq!(exchange.lock().unwrap().requests.len(), asked);
        let mut aside = std::fs::read_dir(vault.0.join("set-aside")).unwrap();
        let kept = aside.next().unwrap().unwrap().path();
        assert_eq!(std::fs::read(kept).unwrap(), b"half a file");

        // The command that loads the files repairs them as well.
        std::fs::remove_file(vault.0.join(&segments[1].rel_path)).unwrap();
        let symbol = (!whole_market).then_some("ACME.NS");
        let (first, last) = (Some("2024-07-08"), Some("2024-08-09"));
        let format = OutputFormat::Csv;
        pull_with(&client, &vault.1, Source::Nse, symbol, first, last, format)
            .await
            .unwrap();
        assert!(vault.1.verify_all(None).unwrap().iter().all(|r| r.ok));
        assert_eq!(load(&vault.1, "2024-07-08", "2024-08-09").await, before);
    }
}

#[tokio::test]
async fn a_damaged_month_stays_until_its_daily_files_are_there() {
    let vault = TempVault::new("damaged-offline");
    let (client, _) = serve(Exchange::default()).await;
    let raw = Wanted::new(Source::Nse, &acme()).unwrap().raw;
    let index: InstrumentId = "NSE-RAW:^NSEI".parse().unwrap();
    let (from, to) = (day("2024-07-08"), day("2024-09-06"));
    sync(&client, &vault.1, Source::Nse, None, from, to)
        .await
        .unwrap();
    // An index is in another file, which a load of all shares does not read.
    let mut level = vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap()[0].clone();
    level.instrument = index.clone();
    vault.1.write_bars(&index, KIND, &[level]).unwrap();
    let path = |id: &InstrumentId, n: usize| {
        vault
            .0
            .join(&vault.1.list_segments(Some(id)).unwrap()[n].rel_path)
    };
    let (july, august, index) = (path(&raw, 0), path(&raw, 1), path(&index, 0));
    for file in [&july, &august, &index] {
        std::fs::write(file, b"half a file").unwrap();
    }
    std::fs::remove_file(Store::new(&vault.1).path(DayFile::NseShares, day("2024-08-14"))).unwrap();

    let pull = async |client: &BhavcopyClient, symbol, from| {
        let to = Some("2024-09-06");
        let format = OutputFormat::Csv;
        pull_with(client, &vault.1, Source::Nse, symbol, from, to, format).await
    };
    let (offline, _) = serve(Exchange {
        fail_after: Some((0, "503 Service Unavailable")),
        ..Exchange::default()
    })
    .await;
    let share = Some("ACME.NS");
    assert!(pull(&offline, share, Some("2024-08-01")).await.is_err());
    assert!(august.exists() && july.exists());

    // Only the month that was asked for, and all of it.
    pull(&client, share, Some("2024-08-20")).await.unwrap();
    assert_eq!(std::fs::read(&july).unwrap(), b"half a file");
    let first = day_ns(day("2024-08-01"));
    let bars = vault.1.read_bars(&raw, KIND, first, i64::MAX).unwrap();
    assert_eq!(date_of(bars[0].open_ts_ns), day("2024-08-01"));

    pull(&client, None, Some("2024-07-08")).await.unwrap();
    assert_eq!(std::fs::read(&index).unwrap(), b"half a file");
    assert_eq!(load(&vault.1, "2024-07-08", "2024-09-06").await.len(), 45);
}

#[tokio::test]
async fn a_damaged_month_before_the_test_does_not_stop_it() {
    let vault = TempVault::new("damaged-lead");
    let (client, exchange) = serve(Exchange::default()).await;
    sync_acme(&client, &vault.1, "2024-07-08", "2024-09-06")
        .await
        .unwrap();
    let raw = Wanted::new(Source::Nse, &acme()).unwrap().raw;
    let segments = vault.1.list_segments(Some(&raw)).unwrap();
    std::fs::write(vault.0.join(&segments[0].rel_path), b"half a file").unwrap();
    let asked = exchange.lock().unwrap().requests.len();
    let (from, to) = date_range(Some("2024-08-05"), Some("2024-09-06")).unwrap();
    // The bars that get the averages ready reach back into July.
    let lead = 20 * DAY_NS;
    let bars = load_bars(Source::Nse, &vault.1, &acme(), KIND, from, to, lead).await;
    assert_eq!(
        date_of(bars.unwrap()[0].open_ts_ns),
        day("2024-07-16"),
        "after 16 July, the 17th is a holiday"
    );
    assert_eq!(exchange.lock().unwrap().requests.len(), asked);
}

#[tokio::test]
async fn a_damaged_month_stays_when_a_file_it_needs_is_unreadable_or_gone() {
    for (tag, file, body) in [
        ("prices", DayFile::NseShares, Some(b"junk".as_slice())),
        ("actions", DayFile::NseActions, None),
    ] {
        let vault = TempVault::new(&format!("damaged-{tag}"));
        let (client, _) = serve(Exchange::default()).await;
        sync_acme(&client, &vault.1, "2024-08-01", "2024-08-30")
            .await
            .unwrap();
        let raw = Wanted::new(Source::Nse, &acme()).unwrap().raw;
        let month = vault
            .0
            .join(&vault.1.list_segments(Some(&raw)).unwrap()[0].rel_path);
        std::fs::write(&month, b"half a file").unwrap();
        let needed = Store::new(&vault.1).path(file, day("2024-08-14"));
        match body {
            Some(body) => std::fs::write(&needed, body).unwrap(),
            None => std::fs::remove_file(&needed).unwrap(),
        }
        let (offline, _) = serve(Exchange {
            fail_after: Some((0, "503 Service Unavailable")),
            ..Exchange::default()
        })
        .await;
        for (client, works) in [(&offline, false), (&client, true)] {
            let (symbol, from) = (Some("ACME.NS"), Some("2024-08-01"));
            let (to, format) = (Some("2024-08-30"), OutputFormat::Csv);
            let pulled = pull_with(client, &vault.1, Source::Nse, symbol, from, to, format).await;
            assert_eq!(pulled.is_ok(), works, "{tag}");
            let untouched = std::fs::read(&month).unwrap() == b"half a file";
            assert_eq!(untouched, !works, "{tag}");
        }
        assert_eq!(load(&vault.1, "2024-08-01", "2024-08-30").await.len(), 22);
    }
}

/// The exchange no longer has the file of a day on which shares traded, or does not answer for a
/// session on a Saturday. Without that file the month would come back with a hole.
#[tokio::test]
async fn a_damaged_month_stays_when_the_exchange_has_no_file_for_one_of_its_sessions() {
    for whole_market in [false, true] {
        for lost in ["2024-07-01", "2024-07-24", "2024-07-31", SATURDAY_SESSION] {
            let vault = TempVault::new(&format!("damaged-404-{lost}"));
            let (client, _) = serve(Exchange::default()).await;
            let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
            let only = (!whole_market).then_some(&wanted);
            let (from, to) = (day("2024-06-24"), day("2024-08-09"));
            sync(&client, &vault.1, Source::Nse, only, from, to)
                .await
                .unwrap();
            let before = vault.1.read_bars(&wanted.raw, KIND, 0, i64::MAX).unwrap();
            let july = vault
                .0
                .join(&vault.1.list_segments(Some(&wanted.raw)).unwrap()[1].rel_path);
            std::fs::write(&july, b"half a file").unwrap();
            let saved = Store::new(&vault.1).path(DayFile::NseShares, day(lost));
            std::fs::remove_file(&saved).unwrap();

            let name = if day(lost) <= day("2024-07-05") {
                day(lost)
                    .format("cm%d%b%Y")
                    .to_string()
                    .to_uppercase()
                    .replace("CM", "cm")
            } else {
                format!("0_0_0_{}", lost.replace('-', ""))
            };
            let name: &'static str = name.leak();
            let (without, asked) = serve(Exchange {
                gone: Some(name),
                ..Exchange::default()
            })
            .await;
            let pull = async |client: &BhavcopyClient| {
                let symbol = (!whole_market).then_some("ACME.NS");
                let (first, last) = (Some("2024-07-10"), Some("2024-08-09"));
                let format = OutputFormat::Csv;
                pull_with(client, &vault.1, Source::Nse, symbol, first, last, format).await
            };
            for _ in 0..2 {
                let err = format!("{:#}", pull(&without).await.unwrap_err());
                assert!(
                    err.contains("2024-07") && err.contains(lost),
                    "{lost}: {err}"
                );
                assert_eq!(std::fs::read(&july).unwrap(), b"half a file", "{lost}");
            }
            let requests = asked.lock().unwrap().requests.clone();
            assert!(requests.iter().any(|r| r.contains(name)), "{requests:?}");

            pull(&client).await.unwrap();
            let after = vault.1.read_bars(&wanted.raw, KIND, 0, i64::MAX).unwrap();
            assert_eq!(after, before, "{lost}");
        }
    }
}

/// Which days were holidays is lost together with the daily files.
#[tokio::test]
async fn a_damaged_month_with_a_holiday_comes_back_without_any_saved_file() {
    let vault = TempVault::new("damaged-holiday");
    let (client, _) = serve(Exchange::default()).await;
    sync_acme(&client, &vault.1, "2024-07-01", "2024-08-09")
        .await
        .unwrap();
    let raw = Wanted::new(Source::Nse, &acme()).unwrap().raw;
    let before = vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap();
    let july = vault.1.list_segments(Some(&raw)).unwrap()[0].clone();
    std::fs::write(vault.0.join(&july.rel_path), b"half a file").unwrap();
    std::fs::remove_dir_all(vault.0.join("bhavcopy")).unwrap();
    let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
    let range = (day("2024-07-10"), day("2024-07-12"));
    repair_and_sync(&client, &vault.1, Source::Nse, &wanted, range)
        .await
        .unwrap();
    assert_eq!(vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap(), before);
}

/// As when the program is killed after it moved the file and before it saved the month again.
#[tokio::test]
async fn a_repair_of_exchange_prices_that_stops_while_saving_is_done_again() {
    let vault = TempVault::new("damaged-stopped");
    let (client, _) = serve(Exchange::default()).await;
    sync_acme(&client, &vault.1, "2024-07-08", "2024-09-06")
        .await
        .unwrap();
    let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
    let before = load(&vault.1, "2024-07-08", "2024-09-06").await;
    let august = vault.1.list_segments(Some(&wanted.raw)).unwrap()[1].clone();
    std::fs::write(vault.0.join(&august.rel_path), b"half a file").unwrap();
    let range = (day("2024-08-01"), day("2024-08-30"));
    let source = Source::Nse;
    repair(&client, &vault.1, source, Some(&wanted), range.0, range.1)
        .await
        .unwrap();
    assert!(!vault.0.join(&august.rel_path).exists());

    // A daily file is lost as well, and the exchange does not answer.
    let saved = Store::new(&vault.1).path(DayFile::NseShares, day("2024-08-14"));
    let body = std::fs::read(&saved).unwrap();
    std::fs::remove_file(&saved).unwrap();
    let (offline, _) = serve(Exchange {
        fail_after: Some((0, "503 Service Unavailable")),
        ..Exchange::default()
    })
    .await;
    let again = repair_and_sync(&offline, &vault.1, source, &wanted, range).await;
    assert!(again.is_err());
    std::fs::write(&saved, body).unwrap();
    assert_eq!(load(&vault.1, "2024-07-08", "2024-09-06").await, before);
}

/// Nothing after it in the month shows that there was a session on that Saturday.
#[tokio::test]
async fn a_damaged_month_that_ends_with_a_saturday_session_comes_back_whole() {
    let vault = TempVault::new("damaged-saturday");
    let (client, _) = serve(Exchange::default()).await;
    // The last saved day of the month is the Saturday.
    sync_acme(&client, &vault.1, "2024-07-15", "2024-07-22")
        .await
        .unwrap();
    let wanted = Wanted::new(Source::Nse, &acme()).unwrap();
    let raw = &wanted.raw;
    let mut bars = vault.1.read_bars(raw, KIND, 0, i64::MAX).unwrap();
    assert_eq!(
        bars.pop().map(|b| date_of(b.open_ts_ns)),
        Some(day("2024-07-22"))
    );
    vault.1.remove_series(raw, KIND).unwrap();
    vault.1.write_bars(raw, KIND, &bars).unwrap();
    let file = vault.1.list_segments(Some(raw)).unwrap()[0]
        .rel_path
        .clone();
    std::fs::write(vault.0.join(file), b"half a file").unwrap();
    std::fs::remove_dir_all(vault.0.join("bhavcopy")).unwrap();
    let range = (day("2024-07-16"), day("2024-07-16"));
    repair_and_sync(&client, &vault.1, Source::Nse, &wanted, range)
        .await
        .unwrap();
    assert_eq!(vault.1.read_bars(raw, KIND, 0, i64::MAX).unwrap(), bars);
}
