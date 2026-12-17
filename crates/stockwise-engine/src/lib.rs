//! Unified strategy runtime, `Decimal` cost models, and quantitative statistics for StockWise.

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-engine");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
    }
}
