//! Shell completion. The shell runs `stockwise` with `COMPLETE=<shell>` set, so this
//! stays offline, writes no file and prints nothing but the candidates.

use clap::{Command, CommandFactory};
use clap_complete::engine::{
    ArgValueCandidates, ArgValueCompleter, CompletionCandidate, PathCompleter, ValueCompleter,
};
use std::collections::HashSet;
use std::ffi::OsStr;

use super::{Cli, PLANNED_VENUES, load_config, symbols};

const STRATEGIES: [&str; 3] = ["sma-cross", "rsi-reversion", "breakout"];

/// Answer a completion request and exit; return at once when there is none.
pub fn answer_shell() {
    clap_complete::env::CompleteEnv::with_factory(command).complete();
}

fn command() -> Command {
    attach(Cli::command())
}

/// Arguments that mean the same thing share a name across subcommands.
fn attach(command: Command) -> Command {
    command
        .mut_args(|arg| match arg.get_id().as_str() {
            "watch" | "symbols" | "symbol" => arg.add(ArgValueCandidates::new(symbol_candidates)),
            "strategy" => arg.add(ArgValueCompleter::new(strategy_candidates)),
            "venue" => arg.add(ArgValueCandidates::new(|| {
                PLANNED_VENUES
                    .iter()
                    .map(|v| CompletionCandidate::new(v.id))
                    .collect()
            })),
            "client" => arg.add(ArgValueCandidates::new(client_candidates)),
            _ => arg,
        })
        .mut_subcommands(attach)
}

/// The watch list and lots from the default config, then the known tickers. A config
/// that does not load is left out.
fn symbol_candidates() -> Vec<CompletionCandidate> {
    let cfg = load_config(None).unwrap_or_default();
    let mine = cfg
        .all_watch_symbols()
        .into_iter()
        .chain(cfg.lots.iter().map(|lot| lot.symbol.clone()))
        .map(|id| match id.venue() {
            "AUTO" => id.symbol().to_string(),
            _ => id.to_string(),
        });
    let mut seen = HashSet::new();
    mine.chain(symbols::known_tickers().map(str::to_string))
        // Bash inserts a candidate unquoted, so `M&M.NS` would split the command in two.
        .filter(|symbol| !symbol.contains('&') && seen.insert(symbol.clone()))
        .enumerate()
        .map(|(order, symbol)| CompletionCandidate::new(symbol).display_order(Some(order)))
        .collect()
}

/// A built-in name, or a `.toml` rule file.
fn strategy_candidates(current: &OsStr) -> Vec<CompletionCandidate> {
    let typed = current.to_string_lossy();
    let mut found: Vec<CompletionCandidate> = STRATEGIES
        .iter()
        .filter(|name| name.starts_with(typed.as_ref()))
        .map(|&name| CompletionCandidate::new(name))
        .collect();
    found.extend(
        PathCompleter::file()
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
            .complete(current),
    );
    found
}

fn client_candidates() -> Vec<CompletionCandidate> {
    dirs::home_dir()
        .map(|home| stockwise_mcp::clients(&home))
        .unwrap_or_default()
        .iter()
        .map(|c| CompletionCandidate::new(c.id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(words: &[&str]) -> Vec<String> {
        let args = words.iter().map(Into::into).collect();
        clap_complete::engine::complete(&mut command(), args, words.len() - 1, None)
            .unwrap()
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn symbols_strategies_venues_and_clients_complete() {
        command().debug_assert();
        for (words, want) in [
            (vec!["watch", "INFY"], "INFY.NS"),
            (vec!["-w", "AAPL,INFY"], "AAPL,INFY.NS"),
            (
                vec!["backtest", "sma-cross", "--symbols", "AAPL,INFY"],
                "AAPL,INFY.NS",
            ),
            (vec!["order", "buy", "INFY"], "INFY.NS"),
            (vec!["vault", "export", "INFY"], "INFY.NS"),
            (vec!["vault", "verify", "--symbol", "INFY"], "INFY.NS"),
            (vec!["backtest", "sma"], "sma-cross"),
            (vec!["run", "rsi"], "rsi-reversion"),
            (vec!["venue", "login", "zer"], "zerodha"),
            (vec!["connect", "curs"], "cursor"),
        ] {
            let typed: Vec<&str> = std::iter::once("stockwise").chain(words).collect();
            let found = complete(&typed);
            assert!(found.iter().any(|f| f == want), "{typed:?}: {found:?}");
        }
        let all = complete(&["stockwise", "watch", ""]);
        assert!(!all.iter().any(|f| f.contains('&')), "{all:?}");
    }
}
