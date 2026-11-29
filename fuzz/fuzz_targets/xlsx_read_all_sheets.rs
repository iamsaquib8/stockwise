#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    stockwise_fuzz::xlsx_read_all_sheets(data);
});
