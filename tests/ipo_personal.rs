#![cfg(feature = "personal")]

use std::path::PathBuf;
use std::process::Command;

fn temp_data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stockwise-ipo-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

    let bin = env!("CARGO_BIN_EXE_stockwise");

    let import_out = Command::new(bin)
        .args(["ipo", "import", toml_file.to_str().unwrap(), "--json"])
        .env("STOCKWISE_DATA_DIR", &data)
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

    let list_json_out = Command::new(bin)
        .args(["ipo", "list", "--json", "--avoid-lockin-days", "30"])
        .env("STOCKWISE_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(list_json_out.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_json_out.stdout).unwrap();
    assert_eq!(list_json["ipos"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["ipos"][0]["ofs_pct"], 80.0);

    let list_csv_out = Command::new(bin)
        .args(["ipo", "list", "--csv"])
        .env("STOCKWISE_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(list_csv_out.status.success());
    let csv = String::from_utf8(list_csv_out.stdout).unwrap();
    assert!(csv.starts_with("id,name,market,"));
    assert!(csv.contains("acme-tech-2026"));

    let show_out = Command::new(bin)
        .args(["ipo", "show", "acme-tech-2026"])
        .env("STOCKWISE_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(show_out.status.success());
    let show_text = String::from_utf8(show_out.stdout).unwrap();
    assert!(show_text.contains("Acme Tech Ltd"));
    assert!(show_text.contains("OFS 80.0%"));

    let analyze_out = Command::new(bin)
        .args(["ipo", "analyze", "acme-tech-2026", "--json"])
        .env("STOCKWISE_DATA_DIR", &data)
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

    // Unknown IPO ID must return coded invalid_input error in --json mode.
    let missing_out = Command::new(bin)
        .args(["ipo", "show", "does-not-exist", "--json"])
        .env("STOCKWISE_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(!missing_out.status.success());
    let err_json: serde_json::Value = serde_json::from_slice(&missing_out.stderr).unwrap();
    assert_eq!(err_json["error"]["code"], "invalid_input");

    let _ = std::fs::remove_dir_all(&data);
}
