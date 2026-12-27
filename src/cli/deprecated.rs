//! What still works and will be removed. The user is told once per command, on stderr.

use super::{Cli, Command};

/// One line for each deprecated thing that `cli` uses. To deprecate something, add it here, to its
/// `--help` and to the changelog.
fn used(cli: &Cli) -> Vec<&'static str> {
    let mut found = Vec::new();
    if let Some(Command::Run { headless: true, .. }) = &cli.command {
        found.push(
            "`run --headless` is deprecated. It has no effect, and a later version will refuse it, \
             so leave it out",
        );
    }
    found
}

/// With `--json` the warning waits until the command has `worked`, because stderr belongs to the
/// error object of one that fails.
fn due(cli: &Cli, worked: bool) -> Vec<&'static str> {
    if cli.json == worked {
        used(cli)
    } else {
        Vec::new()
    }
}

/// Called before the command, and again when it has `worked`.
pub fn warn(cli: &Cli, worked: bool) {
    for text in due(cli, worked) {
        eprintln!("warning: {text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn a_warning_comes_once_and_with_json_only_after_the_command_worked() {
        let times = |args: &str| {
            let cli = Cli::try_parse_from(args.split(' ')).unwrap();
            [false, true].map(|worked| due(&cli, worked).len())
        };
        assert_eq!(times("stockwise run sma-cross --headless"), [1, 0]);
        assert_eq!(times("stockwise --csv run sma-cross --headless"), [1, 0]);
        assert_eq!(times("stockwise --json run sma-cross --headless"), [0, 1]);
        assert_eq!(times("stockwise --json run sma-cross"), [0, 0]);
        assert_eq!(times("stockwise run sma-cross"), [0, 0]);
    }
}
