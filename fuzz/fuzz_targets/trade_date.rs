#![no_main]

// Dates come from CSV cells, which are UTF-8 text.
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        stockwise_fuzz::trade_date(text);
    }
});
