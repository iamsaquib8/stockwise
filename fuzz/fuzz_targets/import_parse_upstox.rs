#![no_main]

// The importers read UTF-8 text and refuse anything else before parsing.
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        stockwise_fuzz::import_parse_upstox(text);
    }
});
