# Contributing to StockWise

Thanks for your interest! Contributions of all sizes are welcome — bug reports,
docs, broker testing and strategy ideas.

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

Requires Rust **1.89+** (edition 2024); see
[Oldest supported Rust version](#oldest-supported-rust-version). No database, server or API key is needed.

Try your build without touching your real vault and paper account by giving it a
scratch home directory:

```bash
export SCRATCH=$(mktemp -d)
HOME=$SCRATCH target/debug/stockwise watch AAPL RELIANCE.NS
HOME=$SCRATCH target/debug/stockwise order buy AAPL 1
HOME=$SCRATCH target/debug/stockwise order positions
```

## Finding your way around

[docs/architecture.md](docs/architecture.md) maps the source tree: `src/` is the
CLI and `crates/` holds seven libraries. Other folders: `docs/` (the
documentation pages), `site/` and `site/build.py` (the docs site), `changelog.d/`
and `scripts/changelog.py` (the changelog), `packaging/` (installers and package
recipes), `skills/` (the agent skill).

## Before you open a PR

Run the checks CI runs. Without `--workspace`, cargo skips every crate under
`crates/`.

```bash
cargo fmt --all
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo clippy --workspace --locked --all-targets --no-default-features -- -D warnings
cargo clippy --workspace --locked --all-targets --features wasm-plugins -- -D warnings
cargo test --workspace --locked
cargo test --workspace --locked --features wasm-plugins
python3 scripts/changelog.py check
python3 scripts/test_changelog.py && python3 scripts/test_download_stats.py && python3 scripts/test_packaging.py
```

If you change `install.sh`, also run `shellcheck install.sh`. If you change
anything under `docs/`, `site/` or the top-level Markdown pages, also run
`python3 site/build.py` (it needs [mdBook](https://rust-lang.github.io/mdBook/))
and fix broken links.

- Keep PRs focused: one issue per PR, with `Closes #N` in the description.
- Review your own diff before asking for review, and never merge with failing CI.
- Add tests for new behaviour. Tests run offline.
- Update `docs/`, and add a changelog fragment (see "Changelog entries"), when
  behaviour changes. `tests/docs_commands.rs` fails if a page names a
  `stockwise` subcommand that does not exist.
- Money uses `rust_decimal::Decimal`.
- Never add a way to send an order to an account with real money, or for an AI
  assistant to send an order to a broker by itself, and never weaken the risk checks, without
  the maintainer's agreement.

## Good first contributions

- Test a broker connector with your own account ([how](docs/brokers.md#help-verify-a-broker)).
- A unit test for an indicator against a known reference.
- Docs: a worked strategy file.

## Adding a data source or broker

Feeds and broker connectors live in `crates/stockwise-venues`, behind the
`MarketFeed` and `ExecutionVenue` traits. Keep credentials in the redacted
`Secret` type, stored in the OS keyring. Test against a local mock server, and
call anything not yet run against a real account experimental.

## Oldest supported Rust version

Many people build StockWise with the Rust of their Linux distribution, which can be a year old or
more. So `rust-version` in `Cargo.toml` is the oldest Rust that builds the code, not the newest
one we have. Raise it only when all of these hold:

- Our code or a dependency needs it, and the way around it is not small and clear. Say in the pull
  request what needs it.
- That Rust release is at least six months old.
- The change ships in a minor release (0.10.0, not 0.9.1), with a `changed` changelog fragment.

Today it is 1.89: `File::lock`, which guards the vault, and `rusqlite` both need it. The `msrv` job
in CI builds the code with exactly this version, and clippy warns about a standard library function
that is newer.

## Checking how AI models use the tools

`crates/stockwise-mcp/evals/cases.json` holds questions with prepared tool results and live
resources. A check asks them to a local [Ollama](https://ollama.com) model and grades which tools it
calls, the numbers it reports, and that it gives no trading advice. No tool runs, and no market data
is fetched.

```bash
ollama list                                    # the models you have
cargo run -p stockwise-mcp --example mcp_eval -- --model <name>
```

Run it when a pull request changes what a model reads: the name, description or arguments of a tool
in `crates/stockwise-mcp/src/server.rs`, or the server's instructions. It takes about half an hour with a
4B model on a recent Mac; `--case <id>` asks one question while you work.

1. Run it on `main` and on your branch, with the same model and the same version of Ollama. The last line
   of the output names both. Close other programs that use the GPU, and ask nothing else at the same time.
2. Put a table like this in the pull request:

   | | Commit | Questions | Checks | Failed questions |
   |---|---|---|---|---|
   | Before | `1a2b3c4` | 30/45 | 220/250 | `quote-spread`, ... |
   | After | `5d6e7f8` | 31/45 | 223/250 | ... |

   Add the last line of the output, which has the exact model, and the date.
3. Explain each question that passed before and fails now.
4. If your model is the one in [`evals/scores.md`](crates/stockwise-mcp/evals/scores.md), add a line with the
   new score there.

Small models miss many questions, so compare the two scores and do not aim for full marks. Never make a
question easier to raise a score. The command ends with an error unless every question passes.

A new tool needs a question: a test fails without one. A question must never reward trading
advice. CI checks the questions and the grading, but asks no model.

## Changelog entries

Changing a command, an output, a file format or an MCP tool? Check the proposed
[stability policy](docs/stability.md).

Do not edit `CHANGELOG.md` in a pull request: add one small file to
`changelog.d/` per user-visible change, so pull requests never conflict. Name it
`<issue-or-slug>.<type>.md` with a type of `added`, `changed`, `deprecated`,
`removed`, `fixed`, `performance` or `security`, and put one bullet in it:

```markdown
- `order buy --dry-run` shows the breakeven price ([#87](https://github.com/iamsaquib8/stockwise/issues/87)).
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
characters: `fix(engine): count refused orders`. Types: `feat`, `fix`,
`docs`, `test`, `refactor`, `perf`, `build`, `ci`, `chore`. Explain the why in the
body when it isn't obvious.

## How this project is built

StockWise is maintained by one person with help from AI coding assistants
(commits made with one carry a `Co-Authored-By` line). The same rules apply to
every change, however it was written: a human reads the diff, CI must pass, new
behavior needs tests, and numbers that affect money (fills, fees, cash) are
checked against a hand calculation or a fixture. If you use an assistant for a
contribution, that's fine — you are responsible for understanding and testing
what you submit.

## Reporting bugs / requesting features

Use the [issue templates](https://github.com/iamsaquib8/stockwise/issues/new/choose).
For open-ended ideas, start a
[Discussion](https://github.com/iamsaquib8/stockwise/discussions).
