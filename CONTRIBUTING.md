# Contributing to StockWise

Thanks for your interest! Contributions of all sizes are welcome — bug reports,
docs, new commands, broker integrations, and strategy ideas.

## Ground rules

- Be kind. See the [Code of Conduct](CODE_OF_CONDUCT.md).
- StockWise is a financial tool. Read the [Disclaimer](DISCLAIMER.md) — never
  hard-code real broker credentials, API keys, or personal portfolio data into
  the repo, tests, or fixtures.

## Where to start

Issues labelled [good first issue](https://github.com/iamsaquib8/stockwise/labels/good%20first%20issue) are small and
self-contained: each says what to change, links the code, and lists what
"done" looks like. Comment on one to claim it so two people don't work on the
same thing. Larger ideas are on the [roadmap](ROADMAP.md); open a discussion or
issue before starting one.

## Getting set up

```bash
git clone https://github.com/iamsaquib8/stockwise
cd stockwise
cargo build
cargo test --workspace
```

Requires Rust **1.97+** (edition 2024). We support the latest stable release and the two before it. Optional at runtime: a local
[Ollama](https://ollama.com) server for AI features and Redis for caching — both
degrade gracefully when absent.

Try your build without touching your real vault and paper account by giving it a
scratch home directory:

```bash
export SCRATCH=$(mktemp -d)
HOME=$SCRATCH target/debug/stockwise watch AAPL RELIANCE.NS
HOME=$SCRATCH target/debug/stockwise order buy AAPL 1
HOME=$SCRATCH target/debug/stockwise order positions
```

## Finding your way around

[docs/architecture.md](docs/architecture.md) maps the source tree. In short:
`src/main.rs` defines the CLI, `src/commands/` holds one file per command area
(`overview`, `technicals`, `markets`, `holdings`, `trade`, ...), and the
analysis engines (`technical.rs`, `tax.rs`, `rebalance.rs`, `verdict.rs`,
`backtest/`, `intraday.rs`, `longterm.rs`) are pure functions with unit tests.
The tools that `stockwise mcp` and `stockwise ask` give to AI assistants are in
`src/tools/`, the MCP server is `src/mcp.rs` and the `ask` loop is `src/ask.rs`.
Other folders: `docs/` (the documentation pages), `site/` and `site/build.py`
(the docs site), `changelog.d/` and `scripts/changelog.py` (the changelog),
`packaging/` (installers and package recipes), `skills/` (the Agent Skill).

## Before you open a PR

Run the same checks CI does — all of them must pass. Without
`--workspace`, cargo skips every crate under `crates/`.

```bash
cargo fmt --all            # format
cargo clippy --workspace --all-targets -- -D warnings   # lint (must be clean)
cargo clippy --workspace --all-targets --no-default-features -- -D warnings   # minimal build
cargo clippy --workspace --all-targets --features wasm-plugins -- -D warnings
cargo test --workspace     # all tests green
cargo test --workspace --features wasm-plugins
python3 scripts/test_changelog.py && python3 scripts/test_download_stats.py && python3 scripts/test_packaging.py
python3 scripts/changelog.py check   # changelog fragments are valid
cargo deny check           # advisories, licenses, sources (cargo install cargo-deny)
```

If you change an MCP tool, you can check how a local model uses it with a running
[Ollama](https://ollama.com). Tool results are canned, so nothing is executed:
`cargo run -p stockwise-mcp --example mcp_eval -- --model <name>`.

If you change `install.sh`, also run `shellcheck install.sh`.

If you change anything under `docs/`, `site/` or the top-level Markdown pages,
also run `python3 site/build.py` (it needs [mdBook](https://rust-lang.github.io/mdBook/))
and fix every warning and broken link it reports.

- Keep PRs focused: one issue per PR, ideally under about 400 changed lines, with
  `Closes #N` in the description. Split larger work into a series.
- Review your own diff before asking for review, and never merge with failing CI.
- Add tests for new behavior — CLI parsing tests live in `src/main.rs`, pure logic tests next to the code,
  and output snapshots of offline commands in `tests/cmd/` (see "CLI snapshot tests").
- Update `docs/` and `README.md`, and add a changelog fragment (see "Changelog entries"), when behavior
  changes.
- New commands: add the variant to `Commands` and to the `GROUPS` help table in
  `src/main.rs` (a test checks every command is grouped), write `cmd_<name>` in
  the matching `src/commands/*.rs` file, and document it in `docs/commands.md`.
  Every `stockwise ...` command you write in backticks in `docs/cheatsheet.md`
  and `skills/stockwise/SKILL.md` must parse: a test checks them.
- New AI tools: a tool is read-only and calls the function behind a command's
  `--json` output. Add it to `src/tools/`, list it in
  `packaging/mcpb/manifest.json` (a test compares the two lists) and in the tool
  table in `docs/ai.md`. The tool count (`stockwise mcp --list-tools`) is written in
  `README.md`, `docs/commands.md`, `docs/ai.md` and `docs/architecture.md`:
  update it.
- Errors: return `anyhow` errors (`bail!`) instead of printing and returning
  `Ok(())`, so scripts see a non-zero exit code. Empty states (nothing in the
  portfolio yet) are not errors.
- Anything that can place a live order or GTT must go through `place_live_order`
  in `src/commands/trade.rs` — never call `Broker::place_order` or
  `Broker::gtt_create` directly.

## CLI snapshot tests

`tests/cli_snapshots.rs` runs the real binary over the cases in `tests/cmd/`
with [trycmd](https://docs.rs/trycmd). Each `<case>.trycmd` file lists
`$ stockwise ...` commands with their expected output (stdout and stderr
together) and exit code (`? 1`; none means success). The commands of one file
run in order in a scratch copy of `<case>.in/` (an empty `config.toml` plus any
fixtures), which is both the data directory and the config file's folder;
`<case>.out/` turns that scratch copy on, and any file in it is compared with
the file the commands left behind.

Only offline commands belong there: every proxy variable points at a local
port that refuses connections and counts them, and the test fails if any
command tried to reach the network. Colour, language and time zone are fixed
and your own `STOCKWISE_*` variables are cleared.

When you change output on purpose, update the snapshots and review the diff
before committing:

```bash
TRYCMD=overwrite cargo test --test cli_snapshots
cargo test --test cli_snapshots -- cli_snapshots trycmd=portfolio   # one case file
```

In an expected line, `[..]` matches any text and `...` on its own line matches
any number of lines: use them for today's date, the version and long output
the case does not test. `[EXE]` stands for `.exe` on Windows (clap's usage
lines print the binary's file name). Overwriting keeps them where the output
still matches.

## Fuzzing

The parsers that read files users bring in (`.xlsx` workbooks, casparser CAS
JSON/CSV, Groww and Upstox exports, strategy conditions, trade dates) have fuzz
targets in `fuzz/`. A weekly workflow (`.github/workflows/fuzz.yml`) runs each
one for three minutes. To run one locally you need nightly Rust and
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz):

```bash
rustup toolchain install nightly
cargo install cargo-fuzz --locked
cargo +nightly fuzz list                                            # the targets
cargo +nightly fuzz run xlsx_read_all_sheets -- -max_total_time=60  # one minute
```

Each target starts from `fuzz/corpus/<target>/seed-*`, small copies of the test
fixtures; the inputs the fuzzer adds to that folder are not tracked. A crash is
saved under `fuzz/artifacts/<target>/`: replay it with
`cargo +nightly fuzz run <target> <file>`, shrink it with
`cargo +nightly fuzz tmin <target> <file>`, make the parser return an error
instead, and add the input as a unit test next to the parser.

StockWise has no library target, so `fuzz/src/lib.rs` compiles the parser
files directly with `#[path]`: `src/xlsx.rs`, `src/commands/imports/parse.rs`,
`src/backtest/rules/expr.rs` and `src/portfolio/trade_date.rs`. Keep those files
free of `crate::` paths outside their tests; `cargo +nightly fuzz build` fails
if one creeps in.

## Good first contributions

- `--json` / `--csv` output for another command (`analyze`, `peers`, `news`,
  `picks`, ...) — build rows once and render them with `src/output.rs`; see
  `cmd_portfolio_show` or `cmd_risk` for the pattern, and add the shape to
  `docs/commands.md`.
- More symbols in the India/US universes in `src/market.rs`, or a refresh when
  a ticker changes.
- Unit tests for an indicator in `src/technical.rs` against a known reference.
- Docs: a worked example for a command you use.

## Adding a data source or broker

Network access goes through `src/api.rs` (rate limiting, retry, caching). Broker
integrations implement the `Broker` trait in `src/brokers/` — see `zerodha.rs`
for a compact example. Keep secrets in `secrets::Secret` fields (stored in the OS
keyring via `src/brokers/secrets.rs`), never in source, logs or error messages.
Test against `brokers::mock::MockServer` with fixtures from the broker's docs, and
label anything not yet run against a live account "experimental". Give each read
endpoint a `Shape` (the fields the parser reads and the documented ones) and check
your fixtures with `mock::assert_fixture_shapes`, so `trade selftest` can tell
testers when a live response differs. Anything that only reads from a real account
(`trade selftest`, `trade sync`) must run on a `brokers::readonly::ReadOnly` session.

## Changelog entries

Changing a command, an output, a file format or an MCP tool? Check the proposed
[stability policy](docs/stability.md).

Do not edit `CHANGELOG.md` in a pull request: add one small file to
`changelog.d/` per user-visible change, so pull requests never conflict. Name it
`<issue-or-slug>.<type>.md` with a type of `added`, `changed`, `deprecated`,
`removed`, `fixed`, `performance` or `security`, and put one bullet in it:

```markdown
- `tax in` counts gold ETFs as non-equity, so they are no longer taxed as listed
  shares ([#87](https://github.com/iamsaquib8/stockwise/issues/87)).
```

- One to three lines, in plain language, saying what the user can now do or what
  was wrong. Start with the command name in backticks.
- Link the issue.
- No marketing words ("powerful", "2.0", "institutional-grade"), no formulas and
  no nested lists. Details belong in `docs/`.
- Credit outside contributors: `Thanks [@name](https://github.com/name).`

`python3 scripts/changelog.py check` validates the files (CI runs it). Maintainers
cut a release with `python3 scripts/changelog.py release X.Y.Z`; see
[changelog.d/README.md](changelog.d/README.md).

## CI workflows

The workflows in `.github/workflows/` pin every action to a full commit SHA
with its version in a comment (`uses: actions/checkout@<sha> # v7.0.1`), start
from a read-only token, and give write scopes only to the jobs that publish.
Dependabot updates the pinned SHAs weekly; `dtolnay/rust-toolchain` is pinned to
a commit of its `stable` branch and bumped by hand. Changes to the workflows are
checked by [zizmor](https://docs.zizmor.sh); justified exceptions go in
`.github/zizmor.yml`. CI runs cargo with `--locked`, so a pull request that
changes dependencies in `Cargo.toml` must include the updated `Cargo.lock`.

## Commit messages

Use a type and an optional scope, then a short imperative summary under about 72
characters: `fix(tax): treat gold ETFs as non-equity`. Types: `feat`, `fix`,
`docs`, `test`, `refactor`, `perf`, `build`, `ci`, `chore`. Explain the why in the
body when it isn't obvious.

## How this project is built

StockWise is maintained by one person with help from AI coding assistants
(commits made with one carry a `Co-Authored-By` line). The same rules apply to
every change, however it was written: a human reads the diff, CI must pass, new
behavior needs tests, and numbers that affect money (tax, XIRR, imports) are
checked against a hand calculation or a fixture. If you use an assistant for a
contribution, that's fine — you are responsible for understanding and testing
what you submit.

## Reporting bugs / requesting features

Use the [issue templates](https://github.com/iamsaquib8/stockwise/issues/new/choose).
For open-ended ideas, start a
[Discussion](https://github.com/iamsaquib8/stockwise/discussions).
