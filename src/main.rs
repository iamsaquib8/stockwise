//! StockWise binary entrypoint linking all 7 workspace crates.

mod cli;

use anyhow::Result;
use clap::Parser;

/// Linked workspace crates compiled into the `stockwise` binary.
pub const LINKED_CRATES: [&str; 7] = [
    stockwise_types::CRATE_NAME,
    stockwise_bus::CRATE_NAME,
    stockwise_vault::CRATE_NAME,
    stockwise_venues::CRATE_NAME,
    stockwise_engine::CRATE_NAME,
    stockwise_tui::CRATE_NAME,
    stockwise_mcp::CRATE_NAME,
];

#[tokio::main]
async fn main() -> Result<()> {
    let _ = LINKED_CRATES;
    let args = cli::Cli::parse();
    cli::dispatch(&args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_binary_links_all_seven_workspace_crates() {
        assert_eq!(
            LINKED_CRATES,
            [
                "stockwise-types",
                "stockwise-bus",
                "stockwise-vault",
                "stockwise-venues",
                "stockwise-engine",
                "stockwise-tui",
                "stockwise-mcp",
            ]
        );
    }
}
