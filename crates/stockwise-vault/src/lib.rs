//! Local chunked binary `.swv` market-data vault and SQLite WAL catalog for StockWise.

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-vault");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
    }
}
