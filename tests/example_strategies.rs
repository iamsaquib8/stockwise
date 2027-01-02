//! Every strategy file shipped in `examples/strategies/` must still load.

use stockwise_engine::{DEFAULT_ORDER_QTY, Figures, Weights, resolve_strategy_spec};
use stockwise_types::{InstrumentId, Qty};

#[test]
fn every_example_strategy_loads() {
    let symbols: Vec<InstrumentId> = [
        "AAPL", "MSFT", "JNJ", "JPM", "XOM", "KO", "PG", "WMT", "HD", "CVX",
    ]
    .iter()
    .map(|s| s.parse().unwrap())
    .collect();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/strategies");
    let mut loaded = 0;
    for entry in std::fs::read_dir(&dir).expect("examples/strategies") {
        let path = entry.expect("directory entry").path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            let built =
                resolve_strategy_spec(&path.display().to_string(), Qty::new(DEFAULT_ORDER_QTY))
                    // Baskets take their symbols from the command line, and the commands load the prices
                    // of other symbols that rules look at.
                    .and_then(|spec| {
                        // A table of weights names its symbols itself.
                        let named = matches!(spec.weights, Some(Weights::Table(_)));
                        // One sells short, which only a backtest does.
                        spec.with_symbols(if named { &[] } else { &symbols })
                            .for_backtest()
                            .with_references(Vec::new())
                            .with_figures(Figures::default())
                            .build()
                    });
            if let Err(err) = built {
                panic!("{}: {err}", path.display());
            }
            loaded += 1;
        }
    }
    assert!(loaded > 0, "no strategy files in {}", dir.display());
}

/// A basket file can offer another `hold_if` in a comment. It has to work as it stands there.
#[test]
fn the_lines_to_opt_in_to_load() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/strategies");
    for file in ["momentum_basket.toml", "screen_near_high.toml"] {
        let text = std::fs::read_to_string(dir.join(file)).unwrap();
        let plain = text.lines().filter(|line| !line.starts_with("hold_if"));
        let chosen: Vec<&str> = plain
            .map(|line| line.strip_prefix("# hold_if").map_or(line, |_| &line[2..]))
            .collect();
        let spec = stockwise_engine::TomlStrategySpec::from_toml(&chosen.join("\n")).unwrap();
        assert!(
            format!("{:?}", spec.hold_if).contains("3 * atr(14)"),
            "{file}"
        );
        let symbols: Vec<InstrumentId> = ["AAPL", "MSFT", "JNJ", "JPM"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        spec.with_symbols(&symbols).build().unwrap();
    }
}

/// The sample portfolio is a settings file, and unknown keys are refused.
#[test]
fn the_sample_portfolio_loads() {
    let sample = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/sample-portfolio");
    let home = std::env::temp_dir().join(format!("stockwise-sample-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(["--json", "dashboard"])
        .current_dir(sample)
        .env("HOME", &home)
        .env("STOCKWISE_DATA_DIR", &home)
        // Nothing may be downloaded, so the holdings have no price but are named.
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("https_proxy")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let said = String::from_utf8_lossy(&out.stdout);
    for symbol in [
        "RELIANCE.NS",
        "TCS.NS",
        "HDFCBANK.NS",
        "INFY.NS",
        "AAPL",
        "MSFT",
    ] {
        assert!(said.contains(symbol), "{symbol}: {out:?}");
    }
}
