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

/// Stack of the thread that runs the program. The main thread of Windows has 1 MB, and reading the command
/// line alone took more in a build without optimisation. It grows with every command and option. Memory is
/// only used for what is needed of it.
const STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    with_stack(STACK_BYTES, run)
}

/// Run `program` in a thread of its own with `bytes` of stack, the same on every system.
fn with_stack(bytes: usize, program: fn() -> ExitCode) -> ExitCode {
    // A panic names the thread, so it reads as before.
    let thread = std::thread::Builder::new().name("main".into());
    let ended = match thread.stack_size(bytes).spawn(program) {
        Ok(running) => running.join(),
        Err(err) => {
            eprintln!("Error: the program could not start: {err}");
            return ExitCode::FAILURE;
        }
    };
    // The panic has been printed. This is the exit code that Rust gives it.
    ended.unwrap_or(ExitCode::from(101))
}

#[tokio::main]
async fn run() -> ExitCode {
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
            ExitCode::from(cli::error::exit_code(&err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_ends_with_the_exit_code_of_rust() {
        let code = |program| format!("{:?}", with_stack(STACK_BYTES, program));
        assert_eq!(
            code(|| panic!("on purpose")),
            format!("{:?}", ExitCode::from(101))
        );
        assert_eq!(
            code(|| ExitCode::from(2)),
            format!("{:?}", ExitCode::from(2))
        );
    }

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
