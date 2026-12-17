//! Zero-friction `ratatui` live trading desk and terminal utilities for StockWise.

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-tui");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
        assert_eq!(stockwise_vault::CRATE_NAME, "stockwise-vault");
        assert_eq!(stockwise_venues::CRATE_NAME, "stockwise-venues");
        assert_eq!(stockwise_engine::CRATE_NAME, "stockwise-engine");
    }
}
