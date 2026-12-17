//! Deterministic sequenced event bus, clocks, and k-way replay queue for StockWise.

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Confirms linkage with [`stockwise_types`].
#[must_use]
pub const fn upstream_types_crate() -> &'static str {
    stockwise_types::CRATE_NAME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_links_types() {
        assert_eq!(CRATE_NAME, "stockwise-bus");
        assert_eq!(upstream_types_crate(), "stockwise-types");
    }
}
