//! Model Context Protocol (MCP) server and AI host installer for StockWise.

mod arguments;
mod bars;
pub mod connect;
mod cpcv;
pub mod evals;
mod orders;
mod paper_run;
mod quote;
mod ranges;
mod read_only;
pub mod real;
mod resources;
pub mod runs;
pub mod server;
mod sessions;
mod signals;
pub mod staged;
mod strategy_file;
mod strategy_text;
mod streams;
mod symbols;
mod tested;
mod tool_error;
pub mod watchlists;

pub use connect::{
    CLIENT_IDS, Client, ConnectReport, Format, SKILL, SKILLS, clients, register_client,
};
pub use orders::{Notes, Order, Outcome, SPLIT_IN_PREVIEW, ScratchLedger, preview_order};
pub use paper_run::{CompareRun, Compared, RunComparer};
pub use real::{AskReal, RealShares};
pub use server::{
    DISCLAIMER, McpContext, RiskSource, StockWiseMcpServer, TOOL_NAMES, all_tools, serve_http,
    serve_stdio,
};
pub use signals::{AskSignals, SignalReader};
pub use streams::StreamSettings;
pub use tool_error::{ToolError, error_code, io_code};
pub use watchlists::WatchlistStore;

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-mcp");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
        assert_eq!(stockwise_vault::CRATE_NAME, "stockwise-vault");
        assert_eq!(stockwise_venues::CRATE_NAME, "stockwise-venues");
        assert_eq!(stockwise_engine::CRATE_NAME, "stockwise-engine");
    }
}
