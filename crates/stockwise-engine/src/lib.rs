//! Unified strategy runtime, `Decimal` cost models, and quantitative statistics for StockWise.

pub mod costs;
pub mod stats;
pub mod strategy;

pub use costs::{Brokerage, Charges, CostModel};
pub use stats::{deflated_sharpe, expected_max_sharpe, norm_cdf, norm_ppf, probabilistic_sharpe};
pub use strategy::Strategy;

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
