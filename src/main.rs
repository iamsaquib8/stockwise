//! StockWise binary entrypoint linking all 7 workspace crates.

// First, so its output macros replace the standard ones in every module below.
#[macro_use]
mod terminal;

mod cli;

use clap::Parser;
use std::process::ExitCode;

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
async fn main() -> ExitCode {
    cli::complete::answer_shell();
    let _ = LINKED_CRATES;
    let args = match cli::Cli::try_parse() {
        Ok(args) => args,
        // `--help` and `--version` also arrive here; only real errors use stderr.
        Err(err) if err.use_stderr() && std::env::args_os().any(|a| a == "--json") => {
            eprintln!("{}", cli::error::json_usage_error(&err));
            return ExitCode::from(2);
        }
        Err(err) => err.exit(),
    };
    cli::deprecated::warn(&args, false);
    match cli::dispatch(&args).await {
        Ok(()) => {
            cli::deprecated::warn(&args, true);
            ExitCode::SUCCESS
        }
        Err(err) => {
            if args.json {
                eprintln!("{}", cli::error::json_error(&err));
            } else {
                eprintln!("Error: {err:?}");
            }
            ExitCode::FAILURE
        }
    }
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
