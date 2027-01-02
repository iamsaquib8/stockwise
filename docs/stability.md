# What you can rely on

> **Proposal.** Nothing here is a promise until the maintainer approves it and
> 1.0 is released. Before 1.0, anything may change in any release.

"Stable" means: after 1.0, we break it only in a new major version (2.0).
Adding things is not a break. A security or safety fix may tighten behaviour
in any release, and the changelog will say so.

## Proposed for 1.0

| Part | Stable | May still change |
|---|---|---|
| Commands and flags | Names, arguments and what they do, for [these commands](#the-stable-commands) | New commands, flags and accepted names; help text; the screen layout of `tui` and of normal text output |
| Exit codes | `0` success, `1` the command failed, `2` the arguments could not be parsed, `3` `run --once --wait` decided on some shares and had no price for others | Nothing |
| `--json` errors | `{"error": {"code", "message"}}` as the last line on stderr. Codes: `usage`, `invalid_input`, `rejected`, `not_found`, `io`, `auth`, `network`, `rate_limited`, `venue`, `prices_missing`, `error` | The `message` text. New codes. A failure that is now `error` may get a more exact code. `--csv` errors stay plain text |
| `--json` and `--csv` output | Existing JSON keys and CSV column names, on the commands that offer them, within one [output version](#version-numbers) | New keys and columns, and their order: ignore keys you do not know and find columns by name. Free-text fields |
| `.swv` files and their index `catalog.db` (vault) | A newer StockWise reads files written since 1.0, converting them if needed | A new format gets a new [number](#version-numbers). Older versions need not read it |
| `paper.db` and `accounts/<name>/paper.db` (paper ledgers) | A newer StockWise opens a ledger written since 1.0, converting it if needed | The tables inside. Use `order` commands, not SQL |
| `signals.db` (saved signals) | A newer StockWise opens a log written since 1.0, converting it if needed. A saved signal never changes | The tables inside. Use `signal list`, not SQL |
| `screens.db` (saved screens) | A newer StockWise opens a file written since 1.0, converting it if needed. A saved screen never changes | The tables inside. Use `screen list --json`, whose keys are [documented](commands.md#saved-screens) |
| `alerts.db` (alerts told) | A newer StockWise opens a file written since 1.0, converting it if needed | The tables inside. Use `alert check`, not SQL |
| `tested.jsonl` (your backtests) | A newer StockWise reads a list written since 1.0 | The keys inside. Use `tested --json`. A line that cannot be read is left out, with a warning |
| `tested-curves/*.json` (their curves) | Nothing. They can be deleted, and a new test makes a new one | Everything. The dashboard shows a test without a curve when it cannot read one |
| `holdings/*.json`, `holdings/*-trades.json`, `paused.json`, `best-days.json`, `figures.json`, `watchlists.json` | A newer StockWise reads files written since 1.0 | The keys inside. Use `holdings`, `pause`, `resume` and `watchlist`, not the files directly |
| TOML strategy files | A file that works keeps loading and means the same | New optional settings. An older StockWise refuses a file that uses them |
| `stockwise.toml` | Same as strategy files | Same as strategy files |
| MCP (`stockwise mcp`) | Tool names, resource URIs and URI templates, their arguments, and existing result fields | New tools, resources, arguments and fields; descriptions and error text, but not the error `code`; the bundled agent skills |

Keys in `--json` output use `snake_case`. The exception is the event name of an
order event: `Accepted`, `Filled`, `Cancelled` or `Rejected`.

Backtest results and order cost estimates are not frozen. Charges change when
brokers and their charges change, and bug fixes change numbers. The changelog will
say when.

## The stable commands

Their options are stable too, except `run --live`, `--yes-live` and `--headless`, and the hidden options for
the exchanges' own files, which [are off in this version](data.md#indian-prices). A test fails when a command or
option of this list is gone.

- `tui`, `watch`, `dashboard`, `report`, `statusbar`, `backtest`, `tested`, `run`, `pause`, `resume`, `compare`, `mcp`, `connect`, `folder`, `folder copy`
- `holdings import`, `holdings trades`, `holdings returns`
- `vault pull`, `vault record`, `vault import`, `vault ls`, `vault verify`, `vault check`, `vault export`
- `signal check`, `signal list`, `signal score`
- `order buy`, `order sell`, `order cancel`, `order status`, `order positions`, `order note`, `order trades`, `order currency`, `order rename`, `order account new`, `order check`
- `alert check`, `alert set`, `alert forget`, `alert test`
- `venue ls`, `venue login`, `venue status`, `venue test`

The `venue` commands stay. What they say about a broker is as experimental as its connector.

## Version numbers

Each of these has a number, which goes up only when something changes that older readers would get
wrong. Adding something does not raise it. **A file with a higher number than your StockWise knows is refused,
unchanged, with a message to update** (except `tested.jsonl`, which leaves out lines from a newer version with a warning, and its curves, which are then not shown).

| What | Where the number is | Without a number |
|---|---|---|
| Strategy files, `stockwise.toml` | `format_version = 1`, above the first `[section]`. You may leave it out | Read as format 1 |
| `--json` and `--csv` output | Your script asks for it: `--output-version 1` | You get the version that this StockWise writes |
| `.swv` files | The first four bytes, `SWV1` | Not a price file |
| `catalog.db` | SQLite's `user_version` | Read as 1, and then numbered |
| `signals.db` | SQLite's `user_version` | An empty log |
| `screens.db` | SQLite's `user_version` | No screen was saved yet |
| `tested.jsonl` | `format` in each line | Left out |
| `tested-curves/*.json` | `format` in the JSON object | No curve is shown |
| `alerts.db` | SQLite's `user_version` | No alert was checked yet |
| `paper.db` | SQLite's `user_version`, already higher than 1 | [Converted after a copy is saved](paper.md#going-back-to-an-older-version) |
| `watchlists.json` | `format_version` in the JSON object: 2 with [notes](commands.md#notes-on-symbols), 1 without | Read as format 1 |
| `holdings/*.json`, `holdings/*-trades.json`, `paused.json`, `best-days.json` | `format` in the JSON object | Refused as unreadable |

The output does not carry its number. Many commands print a list or one line for each event, where a number has
no place that today's scripts would not trip over. Today it is version 1. A script that passes `--output-version 1` gets exactly what
it gets without it, and an error before the command starts once StockWise can no longer write version 1.

A settings file from version 0.8.2 is refused, not converted, because most of its settings belong to features
that are gone.

## Experimental: may change or be removed in any release

- **Broker connectors.** They have not been checked against real accounts.
- **`run --live` and `run --yes-live`.** `--live` is refused and `--yes-live` has no effect.
- **`holdings rebalance`**, which is new: its options and its `--json` keys can still change.
- **`screen check`, `screen list`, `screen score` and `screen figures`**, which are new.
- **Practice orders.** `order confirm`, `[practice_orders]` and the three MCP tools for an Alpaca practice
  account.
- **WASM strategies.** They do not load.
- **Rust crates** (`stockwise-*`). The supported interface is the `stockwise`
  program. The crate APIs carry no promise, so pin an exact version.

## How changes are announced

Every change you can see goes in the [changelog](../CHANGELOG.md), under
Changed, Deprecated or Removed when it can affect you. Proposed after 1.0: list
something as Deprecated in at least one minor release before removing it in the
next major one.

From now on, a command also warns when you use something deprecated. The warning is a line on stderr that starts with
`warning:`, never part of the output. With `--json` it comes after a command that worked, so that a failed one
ends with its error object.

**Deprecated today:** `run --headless`. It never had an effect, so leave it out. It goes away in 1.0.

## Before 1.0

The maintainer has to approve or change this page. The gaps it used to list are closed: files and output have
version numbers, AI tool errors have a `code`, and deprecated things warn.
