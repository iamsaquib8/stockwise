//! Exact `Decimal` and integer minor-unit financial domain primitives for StockWise.

pub mod error;
pub mod instrument;
pub mod money;

pub use error::*;
pub use instrument::*;
pub use money::*;

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_compiles() {
        assert_eq!(env!("CARGO_PKG_NAME"), "stockwise-types");
        assert_eq!(CRATE_NAME, "stockwise-types");
    }
}
