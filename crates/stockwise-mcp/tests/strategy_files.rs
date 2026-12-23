//! `run_backtest` reads strategy files and nothing else, and never quotes them.

mod common;

use common::{TempDir, call, offline};
use rust_decimal_macros::dec;
use serde_json::json;
use stockwise_mcp::StockWiseMcpServer;
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const SECRET: &str = "sk-live-0123456789";

#[tokio::test]
async fn only_strategy_files_are_read_and_their_text_is_not_shown() {
    const DAY: i64 = 86_400_000_000_000;
    let dir = TempDir::new();
    let ctx = offline(&dir);
    let id: InstrumentId = "AAPL".parse().unwrap();
    let px = Price::try_new(dec!(100)).unwrap();
    let bars: Vec<Bar> = (0..60)
        .map(|i| Bar {
            instrument: id.clone(),
            open_ts_ns: i * DAY,
            close_ts_ns: i * DAY,
            open: px,
            high: px,
            low: px,
            close: px,
            volume: dec!(1),
        })
        .collect();
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    drop(vault);
    let server = StockWiseMcpServer::new(ctx);
    let file = |name: &str, text: &str| {
        let path = dir.0.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    let run = |strategy: String| {
        let server = &server;
        async move {
            call(
                server,
                "run_backtest",
                json!({ "strategy": strategy, "symbol": "AAPL" }),
            )
            .await
        }
    };

    let good = "name = \"mine\"\nkind = \"sma_cross\"\norder_qty = \"1\"\nfast = 5\nslow = 15\n";
    let good = file("good.toml", good);
    assert_eq!(run(good.clone()).await.unwrap()["strategy"], "mine");

    let env = file(".env", &format!("API_KEY={SECRET}\n"));
    std::fs::create_dir(dir.0.join("sub.toml")).unwrap();
    let folder = dir.0.join("sub.toml").to_str().unwrap().to_string();
    let around = format!("{folder}/../.env");
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut refused = vec![env.clone(), around, folder];
    #[cfg(unix)]
    {
        let link = dir.0.join("link.toml");
        std::os::unix::fs::symlink(&env, &link).unwrap();
        refused.push(link.to_str().unwrap().to_string());
        let link = dir.0.join("good-link.toml");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(run(link.to_str().unwrap().to_string()).await.is_ok());
    }
    for path in refused {
        let err = run(path.clone()).await.unwrap_err();
        assert!(err.contains(".toml strategy file"), "{path}: {err}");
        assert!(!err.contains(SECRET), "{path}: {err}");
    }

    // The right name, but not a strategy: say where it fails, not what is written there.
    for (n, text) in [
        format!("API_KEY={SECRET}\n"),
        format!("name = \"x\"\napi_key = \"{SECRET}\"\n"),
        format!("name = \"x\"\n{SECRET} = 1\n"),
        format!("name = \"x\"\nfast = \"{SECRET}\"\n"),
        format!("name = \"x\"\nkind = \"{SECRET}\"\n"),
    ]
    .iter()
    .enumerate()
    {
        let err = run(file(&format!("bad{n}.toml"), text)).await.unwrap_err();
        assert!(!err.contains(SECRET), "{text}: {err}");
        assert!(err.contains("line "), "{text}: {err}");
    }
}
