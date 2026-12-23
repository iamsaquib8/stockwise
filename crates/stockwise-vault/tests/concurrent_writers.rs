//! Two writers of one month must not lose each other's records.

use rust_decimal_macros::dec;
use stockwise_types::{Bar, InstrumentId, Price, private_fs};
use stockwise_vault::{SegmentKind, Vault};

const EACH: i64 = 40;

#[test]
fn two_handles_writing_the_same_month_keep_every_bar() {
    let root = std::env::temp_dir().join(format!("stockwise-writers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    private_fs::create_dir_all(&root).unwrap();
    let id: InstrumentId = "AAPL".parse().unwrap();
    let price = Price::try_new(dec!(10)).unwrap();

    // Separate handles share nothing in memory, as two processes would.
    std::thread::scope(|scope| {
        for writer in 0..2 {
            let vault = Vault::open(&root).unwrap();
            let id = id.clone();
            scope.spawn(move || {
                for i in 0..EACH {
                    let open_ts_ns = (i * 2 + writer) * 60_000_000_000;
                    let bar = Bar {
                        instrument: id.clone(),
                        open_ts_ns,
                        close_ts_ns: open_ts_ns + 59_999_999_999,
                        open: price,
                        high: price,
                        low: price,
                        close: price,
                        volume: dec!(1),
                    };
                    vault.write_bars(&id, SegmentKind::Bars1m, &[bar]).unwrap();
                }
            });
        }
    });

    let vault = Vault::open(&root).unwrap();
    let bars = vault
        .read_bars(&id, SegmentKind::Bars1m, i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(bars.len() as i64, 2 * EACH);
    // Windows does not delete open files.
    drop(vault);
    std::fs::remove_dir_all(&root).unwrap();
}
