//! Offline tests for Zerodha Kite Connect v3 Personal read-only endpoints and session exchange.

use super::*;
use crate::secrets::{MemoryKeyring, SecretBackend, venue_account_key};
use crate::session;
use chrono::Utc;
use rust_decimal_macros::dec;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

async fn mock_kite(
    reply: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
) -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let kept = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let (method, path, body) = loop {
                let mut chunk = [0_u8; 4096];
                let read = socket.read(&mut chunk).await.unwrap_or(0);
                raw.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head.lines().find_map(|l| {
                    let l = l.to_ascii_lowercase();
                    l.strip_prefix("content-length:")?
                        .trim()
                        .parse::<usize>()
                        .ok()
                });
                if read == 0 || body.len() >= length.unwrap_or(0) {
                    let mut parts = head.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    break (method, path, body.to_string());
                }
            };
            let (status, answer) = reply(&method, &path, &body);
            kept.lock().unwrap().push((method, path, body));
            let resp = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });
    (url, seen)
}

fn venue(base_url: &str) -> ZerodhaVenue {
    let creds = ZerodhaCredentials {
        api_key: Secret::new("test_api_key_xyz"),
        access_token: Secret::new("test_access_token_abc"),
        api_secret: Secret::new("test_api_secret_789"),
    };
    ZerodhaVenue::with_base_url(creds, base_url).unwrap()
}

#[tokio::test]
async fn holdings_and_broker_portfolio_trait_use_exact_decimal() {
    let (url, seen) = mock_kite(|method, path, _| {
        assert_eq!((method, path), ("GET", "/portfolio/holdings"));
        (
            200,
            serde_json::json!({
                "status": "success",
                "data": [
                    {
                        "tradingsymbol": "INFY",
                        "exchange": "NSE",
                        "isin": "INE009A01021",
                        "quantity": 10,
                        "t1_quantity": 2,
                        "collateral_quantity": 3,
                        "average_price": "1450.55",
                        "last_price": "1520.25"
                    },
                    {
                        "tradingsymbol": "ZEROED",
                        "exchange": "NSE",
                        "isin": "INE000000000",
                        "quantity": 0,
                        "t1_quantity": 0,
                        "collateral_quantity": 0,
                        "average_price": 0,
                        "last_price": 100
                    }
                ]
            })
            .to_string(),
        )
    })
    .await;

    let v = venue(&url);
    let portfolio: &dyn BrokerPortfolio = &v;
    assert_eq!(portfolio.id(), "zerodha");
    assert_eq!(portfolio.name(), "Zerodha");
    let rows = portfolio.fetch_holdings().await.unwrap();
    assert_eq!(rows.len(), 1);
    let h = &rows[0];
    assert_eq!(h.symbol, "INFY");
    assert_eq!(h.exchange, "NSE");
    assert_eq!(h.isin.as_deref(), Some("INE009A01021"));
    assert_eq!(h.qty, dec!(10));
    assert_eq!(h.t1_qty, dec!(2));
    assert_eq!(h.collateral_qty, dec!(3));
    assert_eq!(h.total_qty(), dec!(15));
    assert_eq!(h.avg_price, Some(dec!(1450.55)));
    assert_eq!(h.last_price, Some(dec!(1520.25)));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mf_holdings_mf_sips_gtt_triggers_and_trades_parse_cleanly() {
    let (url, _) = mock_kite(|method, path, _| {
        assert_eq!(method, "GET");
        let body = match path {
            "/mf/holdings" => serde_json::json!({
                "status": "success",
                "data": [{
                    "folio": "123456/78",
                    "fund": "UTI Nifty 50 Index Fund",
                    "tradingsymbol": "INF789F1AZB0",
                    "average_price": "120.50",
                    "last_price": "145.75",
                    "quantity": "100.123",
                    "pnl": "2528.11",
                    "pledged_quantity": 0
                }]
            }),
            "/mf/sips" => serde_json::json!({
                "status": "success",
                "data": [{
                    "sip_id": "SIP-001",
                    "tradingsymbol": "INF789F1AZB0",
                    "fund": "UTI Nifty 50 Index Fund",
                    "status": "ACTIVE",
                    "instalment_amount": 5000,
                    "frequency": "monthly",
                    "instalment_day": 5,
                    "next_instalment": "2027-02-05",
                    "completed_instalments": 12,
                    "pending_instalments": 24
                }]
            }),
            "/gtt/triggers" => serde_json::json!({
                "status": "success",
                "data": [{
                    "id": 42,
                    "type": "two-leg",
                    "status": "active",
                    "condition": {
                        "tradingsymbol": "TCS",
                        "exchange": "NSE",
                        "trigger_values": ["3500.00", "4200.50"],
                        "last_price": "3800.25"
                    },
                    "created_at": "2027-01-01 10:00:00",
                    "updated_at": "2027-01-02 10:00:00",
                    "expires_at": "2028-01-01 10:00:00"
                }]
            }),
            "/trades" => serde_json::json!({
                "status": "success",
                "data": [{
                    "trade_id": "T100",
                    "order_id": "O200",
                    "exchange_order_id": "EO300",
                    "tradingsymbol": "RELIANCE",
                    "exchange": "NSE",
                    "transaction_type": "BUY",
                    "product": "CNC",
                    "average_price": "1300.40",
                    "quantity": 5,
                    "fill_timestamp": "2027-01-02 09:30:00",
                    "exchange_timestamp": "2027-01-02 09:30:01"
                }]
            }),
            other => panic!("unexpected path {other}"),
        };
        (200, body.to_string())
    })
    .await;

    let v = venue(&url);
    let mf = v.mf_holdings().await.unwrap();
    assert_eq!(mf.len(), 1);
    assert_eq!(mf[0].quantity, dec!(100.123));
    assert_eq!(mf[0].pnl, dec!(2528.11));

    let sips = v.mf_sips().await.unwrap();
    assert_eq!(sips.len(), 1);
    assert_eq!(sips[0].instalment_amount, dec!(5000));
    assert_eq!(sips[0].completed_instalments, Some(12));

    let gtts = v.gtt_triggers().await.unwrap();
    assert_eq!(gtts.len(), 1);
    assert_eq!(gtts[0].id, 42);
    assert_eq!(gtts[0].trigger_values, vec![dec!(3500.00), dec!(4200.50)]);

    let trades = v.trades().await.unwrap();
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].average_price, dec!(1300.40));
    assert_eq!(trades[0].quantity, dec!(5));
}

#[tokio::test]
async fn order_charges_posts_json_and_parses_exact_decimal_breakdown() {
    let (url, seen) = mock_kite(|method, path, body| {
        assert_eq!((method, path), ("POST", "/charges/orders"));
        let req: Value = serde_json::from_str(body).unwrap();
        assert_eq!(req[0]["tradingsymbol"], "INFY");
        assert_eq!(req[0]["exchange"], "NSE");
        (
            200,
            serde_json::json!({
                "status": "success",
                "data": [{
                    "charges": {
                        "transaction_tax": "10.00",
                        "transaction_tax_type": "stt",
                        "exchange_turnover_charge": "0.307",
                        "sebi_turnover_charge": "0.01",
                        "brokerage": "0",
                        "stamp_duty": "1.50",
                        "gst": {
                            "igst": "0.05706",
                            "cgst": "0",
                            "sgst": "0",
                            "total": "0.05706"
                        },
                        "total": "11.87406"
                    }
                }]
            })
            .to_string(),
        )
    })
    .await;

    let v = venue(&url);
    let out = v
        .order_charges(&[OrderChargeRequest {
            order_id: "sim-1".into(),
            exchange: "NSE".into(),
            tradingsymbol: "INFY".into(),
            transaction_type: "BUY".into(),
            variety: "regular".into(),
            product: "CNC".into(),
            order_type: "LIMIT".into(),
            quantity: dec!(10),
            average_price: dec!(1000),
        }])
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    let c = &out[0];
    assert_eq!(c.transaction_tax, dec!(10.00));
    assert_eq!(c.exchange_turnover_charge, dec!(0.307));
    assert_eq!(c.sebi_turnover_charge, dec!(0.01));
    assert_eq!(c.brokerage, dec!(0));
    assert_eq!(c.stamp_duty, dec!(1.50));
    assert_eq!(c.gst.total, dec!(0.05706));
    assert_eq!(c.total, dec!(11.87406));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn exchange_request_token_uses_checksum_and_redacts_secrets() {
    let api_key = "k_secret_key_1";
    let req_token = "r_secret_token_2";
    let api_secret = "s_secret_value_3";
    let access_token = "a_secret_access_4";
    let expected_checksum = kite_checksum(api_key, req_token, api_secret);

    let (url, seen) = mock_kite(move |method, path, body| {
        assert_eq!((method, path), ("POST", "/session/token"));
        assert!(body.contains(&format!("api_key={api_key}")), "{body}");
        assert!(
            body.contains(&format!("request_token={req_token}")),
            "{body}"
        );
        assert!(
            body.contains(&format!("checksum={expected_checksum}")),
            "{body}"
        );
        (
            200,
            serde_json::json!({
                "status": "success",
                "data": {
                    "access_token": "a_secret_access_4",
                    "user_id": "AB1234",
                    "user_name": "Test User",
                    "login_time": "2027-01-02 09:00:00"
                }
            })
            .to_string(),
        )
    })
    .await;

    let session_data = exchange_request_token_at(&url, api_key, req_token, api_secret)
        .await
        .unwrap();
    let dbg = format!("{session_data:?}");
    for secret in [api_key, req_token, api_secret, access_token] {
        assert!(!dbg.contains(secret), "secret leaked in Debug: {dbg}");
    }

    let kr = MemoryKeyring::new();
    let cred_json = session_data.to_credential_json();
    let now = Utc::now();
    session::store_credentials("zerodha", &cred_json, &kr, now).unwrap();
    assert!(kr.get(&venue_account_key("zerodha")).unwrap().is_some());
    assert!(
        kr.get(&format!("{}:saved_at", venue_account_key("zerodha")))
            .unwrap()
            .is_some()
    );
    assert_eq!(seen.lock().unwrap().len(), 1);

    // Invalid JSON error must never echo secrets.
    let err = parse_session_token_response("not-json-at-all", api_key, api_secret).unwrap_err();
    let msg = err.to_string();
    for secret in [api_key, api_secret] {
        assert!(!msg.contains(secret), "secret leaked in error: {msg}");
    }
}
