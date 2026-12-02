#![no_main]

// Strategy files are read as UTF-8 text.
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        stockwise_fuzz::strategy_parse(text);
    }
});
