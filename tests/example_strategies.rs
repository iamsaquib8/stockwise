//! Every strategy file shipped in `examples/strategies/` must still load.

use stockwise_engine::{DEFAULT_ORDER_QTY, resolve_strategy_spec};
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
                        // One sells short, which only a backtest does.
                        spec.with_symbols(&symbols)
                            .for_backtest()
                            .with_references(Vec::new())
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
