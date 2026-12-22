//! Every strategy file shipped in `examples/strategies/` must still load.

#[test]
fn every_example_strategy_loads() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/strategies");
    let mut loaded = 0;
    for entry in std::fs::read_dir(&dir).expect("examples/strategies") {
        let path = entry.expect("directory entry").path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            if let Err(err) = stockwise_engine::load_toml_strategy(&path) {
                panic!("{}: {err}", path.display());
            }
            loaded += 1;
        }
    }
    assert!(loaded > 0, "no strategy files in {}", dir.display());
}
