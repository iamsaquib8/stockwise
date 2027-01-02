use super::*;
use crate::brokers::AlpacaCredentials;
use crate::feeds::massive::MassiveCredentials;
use crate::secrets::{MemoryKeyring, Secret};
use chrono::{NaiveDate, TimeZone, Utc};
use rust_decimal_macros::dec;
use serde_json::json;
use std::sync::{Arc, Mutex};
use stockwise_types::ActionKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_server(
    handler: impl Fn(String) -> (u16, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let seen_bg = Arc::clone(&seen_bg);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or_default().to_string();
                seen_bg.lock().unwrap().push(req);
                let (status, body) = handler(first_line);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

fn sample_query(symbols: &[&str]) -> ActionQuery {
    let now_ns = Utc
        .with_ymd_and_hms(2027, 1, 15, 12, 0, 0)
        .unwrap()
        .timestamp_nanos_opt()
        .unwrap();
    ActionQuery {
        symbols: symbols
            .iter()
            .map(|s| s.parse::<InstrumentId>().unwrap().canonical())
            .collect(),
        from: NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
        to: NaiveDate::from_ymd_opt(2027, 4, 15).unwrap(),
        now_ns,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "stockwise-actions-test-{name}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[tokio::test]
async fn alpaca_rejects_live_ak_key_and_parses_grouped_and_array_payloads() {
    let live = AlpacaCredentials {
        api_key: Secret::new("AKLIVEKEY12345"),
        api_secret: Secret::new("secret"),
    };
    assert!(alpaca::AlpacaActionsSource::with_base_url("http://127.0.0.1:9", live).is_err());

    let (url, _seen) = spawn_mock_server(|req_line| {
        if req_line.contains("page_token=p2") {
            (
                200,
                json!({
                    "corporate_actions": [
                        {
                            "ca_type": "rights_distribution",
                            "symbol": "MSFT",
                            "ex_date": "2027-02-20",
                            "old_rate": "1",
                            "new_rate": "0.1"
                        }
                    ],
                    "next_page_token": null
                })
                .to_string(),
            )
        } else {
            (
                200,
                json!({
                    "corporate_actions": {
                        "forward_splits": [{
                            "symbol": "AAPL",
                            "ex_date": "2027-02-10",
                            "record_date": "2027-02-09",
                            "old_rate": "1",
                            "new_rate": "4"
                        }],
                        "stock_dividends": [{
                            "symbol": "NVDA",
                            "ex_date": "2027-02-15",
                            "rate": "1.05"
                        }]
                    },
                    "next_page_token": "p2"
                })
                .to_string(),
            )
        }
    })
    .await;

    let creds = AlpacaCredentials {
        api_key: Secret::new("PKTESTKEY12345"),
        api_secret: Secret::new("testsecret"),
    };
    let src = alpaca::AlpacaActionsSource::with_base_url(&url, creds).unwrap();
    let got = src
        .fetch(&sample_query(&["AAPL", "NVDA", "MSFT"]))
        .await
        .unwrap();
    assert_eq!(got.len(), 3);
    assert!(got.iter().any(|a| a.instrument.symbol() == "AAPL"
        && a.kind == ActionKind::Split
        && a.terms
            == Some(ActionTerms::Ratio {
                new: dec!(4),
                old: dec!(1)
            })));
    assert!(
        got.iter()
            .any(|a| a.instrument.symbol() == "NVDA" && a.kind == ActionKind::StockDividend)
    );
    assert!(
        got.iter()
            .any(|a| a.instrument.symbol() == "MSFT" && a.kind == ActionKind::Rights)
    );
}

#[tokio::test]
async fn massive_parses_splits_and_uses_bearer_auth() {
    let dir = temp_dir("massive");
    let (url, seen) = spawn_mock_server(|_| {
        (
            200,
            json!({
                "status": "OK",
                "results": [{
                    "ticker": "AAPL",
                    "execution_date": "2027-02-10",
                    "adjustment_type": "forward_split",
                    "split_from": 1,
                    "split_to": 4
                }]
            })
            .to_string(),
        )
    })
    .await;

    let src = massive::MassiveActionsSource::with_base_url(
        &url,
        MassiveCredentials {
            api_key: Secret::new("MASSIVE_SECRET_999"),
        },
        &dir,
        Duration::from_millis(10),
    )
    .unwrap();
    let got = src.fetch(&sample_query(&["AAPL"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, ActionKind::Split);
    assert_eq!(
        got[0].terms,
        Some(ActionTerms::Ratio {
            new: dec!(4),
            old: dec!(1)
        })
    );
    assert!(
        seen.lock().unwrap()[0].contains("authorization: Bearer MASSIVE_SECRET_999")
            || seen.lock().unwrap()[0].contains("Authorization: Bearer MASSIVE_SECRET_999")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sec_edgar_extracts_watched_8k_items_with_official_urls() {
    let dir = temp_dir("edgar");
    let (url, _) = spawn_mock_server(|req_line| {
        if req_line.contains("company_tickers_exchange.json") {
            (
                200,
                json!({
                    "fields": ["cik", "name", "ticker", "exchange"],
                    "data": [[320193, "Apple Inc.", "AAPL", "Nasdaq"]]
                })
                .to_string(),
            )
        } else {
            (
                200,
                json!({
                    "cik": "0000320193",
                    "filings": {
                        "recent": {
                            "form": ["8-K", "8-K", "10-Q"],
                            "filingDate": ["2027-01-12", "2027-01-10", "2027-01-05"],
                            "accessionNumber": ["0000320193-27-000001", "0000320193-27-000002", "0000320193-27-000003"],
                            "items": [["5.03", "8.01"], ["2.02"], []],
                            "primaryDocument": ["aapl-8k.htm", "aapl-er.htm", "aapl-10q.htm"]
                        }
                    }
                })
                .to_string(),
            )
        }
    })
    .await;

    let src =
        edgar::EdgarActionsSource::with_base_urls("Test test@example.com", &url, &url, dir.clone());
    let got = src.fetch(&sample_query(&["AAPL"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, ActionKind::FilingHint);
    assert_eq!(
        got[0].sources[0].url.as_deref(),
        Some("https://www.sec.gov/Archives/edgar/data/320193/000032019327000001/aapl-8k.htm")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn twelvedata_fmp_eodhd_parse_and_redact_keys() {
    // Twelve Data
    let (td_url, _) = spawn_mock_server(|_| {
        (
            200,
            json!({
                "meta": {"start_date": "2027-01-01"},
                "data": [{
                    "symbol": "NVDA",
                    "name": "NVIDIA",
                    "exchange": "NASDAQ",
                    "effective_date": "2027-03-01",
                    "ratio": "2:1"
                }]
            })
            .to_string(),
        )
    })
    .await;
    let td =
        twelvedata::TwelveDataActionsSource::with_base_url(&td_url, Secret::new("TD_KEY_SECRET"));
    let got = td.fetch(&sample_query(&["NVDA"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].terms,
        Some(ActionTerms::Ratio {
            new: dec!(2),
            old: dec!(1)
        })
    );

    // FMP
    let (fmp_url, _) = spawn_mock_server(|_| {
        (
            200,
            json!([
                {"symbol": "AAPL", "date": "2027-02-10", "label": "Feb 10, 27", "numerator": 4.0, "denominator": 1.0},
                {"symbol": "OTHER", "date": "2027-02-11", "label": "Feb 11, 27", "numerator": 2.0, "denominator": 1.0}
            ])
            .to_string(),
        )
    })
    .await;
    let fmp = fmp::FmpActionsSource::with_base_url(&fmp_url, Secret::new("FMP_KEY_SECRET"));
    let got = fmp.fetch(&sample_query(&["AAPL"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].instrument.symbol(), "AAPL");

    // EODHD + error redaction
    let (eod_url, _) = spawn_mock_server(|req_line| {
        if req_line.contains("BAD") {
            (401, "invalid token EOD_KEY_SECRET".into())
        } else {
            (
                200,
                json!([{"date": "2027-02-25", "split": "1.000000/5.000000"}]).to_string(),
            )
        }
    })
    .await;
    let eod = eodhd::EodhdActionsSource::with_base_url(&eod_url, Secret::new("EOD_KEY_SECRET"));
    let got = eod.fetch(&sample_query(&["RELIANCE.NS"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, ActionKind::ReverseSplit);
    let err = eod
        .fetch(&sample_query(&["BAD"]))
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains("EOD_KEY_SECRET"), "secret leaked in {err}");
}

#[tokio::test]
async fn dalalos_and_bharatstock_parse_indian_actions() {
    let (dalal_url, dalal_seen) = spawn_mock_server(|_| {
        (
            200,
            json!({
                "status": "success",
                "source": "BSE",
                "data": {
                    "isin": "INE002A01018",
                    "nse_symbol": "RELIANCE",
                    "actions": [{
                        "ex_date": "2027-03-10",
                        "event_type": "bonus",
                        "ratio_text": "1:1",
                        "record_date": "2027-03-11",
                        "payment_date": null,
                        "raw_purpose": "Bonus Issue 1:1"
                    }]
                }
            })
            .to_string(),
        )
    })
    .await;
    let dalal =
        dalalos::DalalOsActionsSource::with_base_url(&dalal_url, Secret::new("isk_live_test"));
    assert_eq!(dalal.cache_ttl(), Duration::from_secs(7 * 24 * 3600));
    let got = dalal
        .fetch(&sample_query(&["RELIANCE.NS", "AAPL"]))
        .await
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, ActionKind::Bonus);
    assert_eq!(dalal_seen.lock().unwrap().len(), 1); // AAPL skipped!

    let (bs_url, bs_seen) = spawn_mock_server(|_| {
        (
            200,
            json!({
                "status": "success",
                "data": [{
                    "action_type": "split",
                    "subject": "STOCK SPLIT FROM RS 10/- TO RS 2/-",
                    "ex_date": "2027-03-15",
                    "record_date": "2027-03-16",
                    "ratio_from": 1.0,
                    "ratio_to": 5.0
                }]
            })
            .to_string(),
        )
    })
    .await;
    let bs =
        bharatstock::BharatStockActionsSource::with_base_url(&bs_url, Secret::new("bsk_live_test"));
    assert_eq!(bs.cache_ttl(), Duration::from_secs(24 * 3600));
    let got = bs.fetch(&sample_query(&["TCS.NS", "AAPL"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, ActionKind::Split);
    assert_eq!(
        got[0].terms,
        Some(ActionTerms::Ratio {
            new: dec!(5),
            old: dec!(1)
        })
    );
    assert!(
        bs_seen.lock().unwrap()[0]
            .to_ascii_lowercase()
            .contains("x-api-key: bsk_live_test")
    );
}

#[tokio::test]
async fn orchestrator_merges_sources_respects_offline_and_manual_overlay() {
    let dir = temp_dir("orch");
    let manual_file = dir.join("corporate-actions-manual.toml");
    std::fs::write(
        &manual_file,
        r#"
[[actions]]
symbol = "AAPL"
kind = "split"
ex_date = "2027-02-10"
terms = "4:1"
"#,
    )
    .unwrap();

    let (url, _) = spawn_mock_server(|_| {
        (
            200,
            json!([{"symbol": "AAPL", "date": "2027-02-10", "label": "Feb 10", "numerator": 4, "denominator": 1}])
                .to_string(),
        )
    })
    .await;
    let sources: Vec<Box<dyn ActionSource>> = vec![
        Box::new(fmp::FmpActionsSource::with_base_url(
            &url,
            Secret::new("KEY"),
        )),
        Box::new(manual::ManualActionsSource::new(vec![manual_file])),
    ];
    let query = sample_query(&["AAPL"]);
    let mut cache = ActionCache::default();

    // Online fetch merges both sources -> single_source == false!
    let report = fetch_all(&sources, &query, &mut cache, false).await;
    assert_eq!(report.actions.len(), 1);
    assert!(!report.actions[0].single_source);
    assert!(!report.actions[0].disputed);
    assert!(cache.sources.contains_key("fmp"));

    // Offline second run hits cache + manual overlay.
    let offline = fetch_all(&sources, &query, &mut cache, true).await;
    assert_eq!(offline.actions.len(), 1);
    assert_eq!(offline.statuses[0].outcome, SourceState::Cached);

    // Unconfigured default sources gracefully report not_configured.
    let empty_keyring = MemoryKeyring::new();
    let defaults = default_sources(&empty_keyring, None, &dir, vec![]);
    assert_eq!(defaults.len(), 9);
    let _ = std::fs::remove_dir_all(&dir);
}
