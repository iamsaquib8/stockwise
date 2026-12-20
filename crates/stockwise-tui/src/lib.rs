//! Zero-friction `ratatui` live trading desk and terminal utilities for StockWise.

use anyhow::{Context, Result, bail};

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Parse `COLSxROWS`, e.g. `120x40`, enforcing bounds `20..=500` by `5..=200`.
pub fn parse_size(s: &str) -> Result<(u16, u16)> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .context("Size must look like 100x30")?;
    let w: u16 = w.trim().parse().context("Bad column count")?;
    let h: u16 = h.trim().parse().context("Bad row count")?;
    if !(20..=500).contains(&w) || !(5..=200).contains(&h) {
        bail!("Size must be between 20x5 and 500x200");
    }
    Ok((w, h))
}

/// Restores the terminal state when dropped (normal exit, error return, or early `?`).
pub struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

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

    #[test]
    fn parse_size_validates_format_and_bounds() {
        assert_eq!(parse_size("120x40").unwrap(), (120, 40));
        assert_eq!(parse_size(" 100 X 30 ").unwrap(), (100, 30));
        assert_eq!(parse_size("20x5").unwrap(), (20, 5));
        assert_eq!(parse_size("500x200").unwrap(), (500, 200));

        assert!(parse_size("19x40").is_err());
        assert!(parse_size("501x40").is_err());
        assert!(parse_size("120x4").is_err());
        assert!(parse_size("120x201").is_err());
        assert!(parse_size("120").is_err());
        assert!(parse_size("axb").is_err());
    }
}
