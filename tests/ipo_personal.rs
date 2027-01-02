#![cfg(feature = "personal")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stockwise-ipo-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stockwise_cmd(data: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    cmd.current_dir(data).env("STOCKWISE_DATA_DIR", data);
    cmd
}

#[test]
fn ipo_import_list_show_analyze_round_trip_offline() {
    let data = temp_data_dir("roundtrip");
    let toml_file = data.join("ipos.toml");
    std::fs::write(
        &toml_file,
        r#"
[[ipos]]
id = "acme-tech-2026"
name = "Acme Tech Ltd"
symbol = "ACME.NS"
market = "nse_mainboard"
sector = "IT Services"
open_date = "2026-12-01"
close_date = "2026-12-03"
listing_date = "2026-12-08"
price_band_low = "480"
price_band_high = "500"
issue_price = "500"
lot_size = 30
total_issue_size = "1000000000"
fresh_issue_size = "200000000"
ofs_size = "800000000"
qib_subscription = 11.5
nii_subscription = 6.2
retail_subscription = 3.4
total_subscription = 6.9
shares_post_issue = "20000000"
eps = "12.5"
book_value_per_share = "100"
revenue_growth_pct = 21.0
pat_growth_pct = 27.5
listing_open_price = "575"
current_price = "540"
anchor_allocated = true
peers = ["TCS.NS", "INFY.NS"]
"#,
    )
    .unwrap();

    // Seed StockWise figures.json directly in the scratch data dir so analyze matches peers.
    std::fs::write(
        data.join("figures.json"),
        serde_json::json!({
            "format": 1,
            "shares": {
                "TCS.NS": {
                    "industry": "IT Services",
                    "entries": [{
                        "published": "2026-10-15",
                        "source": "test.csv",
                        "figures": {
                            "earnings_yield": "0.04",
                            "book_yield": "0.25",
                            "revenue_growth": "0.12",
                            "earnings_growth": "0.14"
                        }
                    }]
                },
                "INFY.NS": {
                    "industry": "IT Services",
                    "entries": [{
                        "published": "2026-10-15",
                        "source": "test.csv",
                        "figures": {
                            "earnings_yield": "0.025",
                            "book_yield": "0.125",
                            "revenue_growth": "0.18",
                            "earnings_growth": "0.20"
                        }
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let import_out = stockwise_cmd(&data)
        .args(["ipo", "import", toml_file.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        import_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&import_out.stderr)
    );
    let import_json: serde_json::Value = serde_json::from_slice(&import_out.stdout).unwrap();
    assert_eq!(import_json["imported"], 1);
    assert_eq!(import_json["added"], 1);

    let list_json_out = stockwise_cmd(&data)
        .args(["ipo", "list", "--json", "--avoid-lockin-days", "30"])
        .output()
        .unwrap();
    assert!(list_json_out.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_json_out.stdout).unwrap();
    assert_eq!(list_json["ipos"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["ipos"][0]["ofs_pct"], 80.0);

    let list_csv_out = stockwise_cmd(&data)
        .args(["ipo", "list", "--csv"])
        .output()
        .unwrap();
    assert!(list_csv_out.status.success());
    let csv = String::from_utf8(list_csv_out.stdout).unwrap();
    assert!(csv.starts_with("id,name,market,"));
    assert!(csv.contains(",in_guardrail_window\n"));
    assert!(csv.contains("acme-tech-2026"));

    let show_out = stockwise_cmd(&data)
        .args(["ipo", "show", "acme-tech-2026"])
        .output()
        .unwrap();
    assert!(show_out.status.success());
    let show_text = String::from_utf8(show_out.stdout).unwrap();
    assert!(show_text.contains("Acme Tech Ltd"));
    assert!(show_text.contains("OFS 80.0%"));

    let analyze_out = stockwise_cmd(&data)
        .args(["ipo", "analyze", "acme-tech-2026", "--json"])
        .output()
        .unwrap();
    assert!(
        analyze_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&analyze_out.stderr)
    );
    let analysis: serde_json::Value = serde_json::from_slice(&analyze_out.stdout).unwrap();
    assert_eq!(analysis["peer_comparison"]["peer_count"], 2);
    let med_pe = analysis["peer_comparison"]["median_pe"].as_f64().unwrap();
    assert!((med_pe - 32.5).abs() < 1e-6);
    assert!(
        analysis["facts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f.as_str().unwrap_or("").contains("80.0%"))
    );

    let analyze_csv_out = stockwise_cmd(&data)
        .args([
            "ipo",
            "analyze",
            "acme-tech-2026",
            "--avoid-lockin-days",
            "30",
            "--csv",
        ])
        .output()
        .unwrap();
    assert!(analyze_csv_out.status.success());
    let analyze_csv = String::from_utf8(analyze_csv_out.stdout).unwrap();
    assert!(
        analyze_csv
            .lines()
            .next()
            .unwrap()
            .ends_with(",in_guardrail_window")
    );

    // Unknown IPO ID must return coded invalid_input error in --json mode.
    let missing_out = stockwise_cmd(&data)
        .args(["ipo", "show", "does-not-exist", "--json"])
        .output()
        .unwrap();
    assert!(!missing_out.status.success());
    let err_json: serde_json::Value = serde_json::from_slice(&missing_out.stderr).unwrap();
    assert_eq!(err_json["error"]["code"], "invalid_input");

    // `ipo show --csv` shares the single-row schema with `ipo list --csv`.
    let show_csv_out = stockwise_cmd(&data)
        .args(["ipo", "show", "acme-tech-2026", "--csv"])
        .output()
        .unwrap();
    assert!(show_csv_out.status.success());
    assert_eq!(show_csv_out.stdout, csv.as_bytes());

    // USD minimum lot value must keep cents in human list output (not round to whole dollars).
    let us_toml = data.join("us_ipos.toml");
    std::fs::write(
        &us_toml,
        r#"
[[ipos]]
id = "us-cents-2026"
name = "US Cents Inc"
market = "us"
open_date = "2026-12-01"
close_date = "2026-12-02"
price_band_low = "18.00"
price_band_high = "18.50"
lot_size = 1
"#,
    )
    .unwrap();
    let import_us = stockwise_cmd(&data)
        .args(["ipo", "import", us_toml.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(import_us.status.success());
    let list_us = stockwise_cmd(&data)
        .args(["ipo", "list", "--market", "us"])
        .output()
        .unwrap();
    assert!(list_us.status.success());
    let list_us_text = String::from_utf8(list_us.stdout).unwrap();
    assert!(list_us_text.contains("18.50"), "got:\n{list_us_text}");

    // `ipo show` must not print `0` for total_issue_size when omitted.
    let show_us = stockwise_cmd(&data)
        .args(["ipo", "show", "us-cents-2026"])
        .output()
        .unwrap();
    assert!(show_us.status.success());
    let show_us_text = String::from_utf8(show_us.stdout).unwrap();
    assert!(
        !show_us_text.contains("Issue size:"),
        "got:\n{show_us_text}"
    );

    // Corrupt store file must NOT be reported as invalid_input.
    std::fs::write(data.join("ipos.json"), b"{not json").unwrap();
    let corrupt_out = stockwise_cmd(&data)
        .args(["ipo", "list", "--json"])
        .output()
        .unwrap();
    assert!(!corrupt_out.status.success());
    let corrupt_json: serde_json::Value = serde_json::from_slice(&corrupt_out.stderr).unwrap();
    assert_ne!(corrupt_json["error"]["code"], "invalid_input");

    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn ipo_analyze_does_not_cross_match_exchange_suffix() {
    let data = temp_data_dir("peer-exchange");
    let toml_file = data.join("ipos.toml");
    std::fs::write(
        &toml_file,
        r#"
[[ipos]]
id = "cross-ex-2026"
name = "Cross Ex Ltd"
market = "nse_mainboard"
open_date = "2026-12-01"
close_date = "2026-12-03"
price_band_low = "95"
price_band_high = "100"
lot_size = 150
peers = ["FOO.NS"]
"#,
    )
    .unwrap();
    std::fs::write(
        data.join("figures.json"),
        serde_json::json!({
            "format": 1,
            "shares": {
                "FOO.BO": {
                    "industry": "Other",
                    "entries": [{
                        "published": "2026-10-15",
                        "source": "test.csv",
                        "figures": { "earnings_yield": "0.05" }
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        stockwise_cmd(&data)
            .args(["ipo", "import", toml_file.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let out = stockwise_cmd(&data)
        .args(["ipo", "analyze", "cross-ex-2026", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["peer_comparison"].is_null(), "got: {json}");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn ipo_analyze_excludes_share_whose_latest_entry_is_fund() {
    let data = temp_data_dir("peer-latest-fund");
    let toml_file = data.join("ipos.toml");
    std::fs::write(
        &toml_file,
        r#"
[[ipos]]
id = "fund-peer-2026"
name = "Fund Peer Test Ltd"
market = "nse_mainboard"
open_date = "2026-12-01"
close_date = "2026-12-03"
price_band_low = "95"
price_band_high = "100"
lot_size = 150
peers = ["MIXED.NS"]
"#,
    )
    .unwrap();
    std::fs::write(
        data.join("figures.json"),
        serde_json::json!({
            "format": 1,
            "shares": {
                "MIXED.NS": {
                    "industry": "IT Services",
                    "entries": [
                        {
                            "published": "2026-09-01",
                            "source": "old.csv",
                            "figures": { "earnings_yield": "0.05" }
                        },
                        {
                            "published": "2026-11-01",
                            "source": "fund.csv",
                            "fund": true,
                            "figures": {}
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        stockwise_cmd(&data)
            .args(["ipo", "import", toml_file.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let out = stockwise_cmd(&data)
        .args(["ipo", "analyze", "fund-peer-2026", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["peer_comparison"].is_null(), "got: {json}");
    let _ = std::fs::remove_dir_all(&data);
}
