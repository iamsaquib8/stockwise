# Security Policy

StockWise can hold broker credentials. This version sends no real orders, but
security reports are taken seriously.

## Reporting a vulnerability

**Please do not open a public issue for security problems.**

Use GitHub's private vulnerability reporting:
[**Report a vulnerability**](https://github.com/iamsaquib8/stockwise/security/advisories/new).
If that form is unavailable, email the maintainer privately at
[saquibulhassan6@gmail.com](mailto:saquibulhassan6@gmail.com) (the contact
published in `Cargo.toml`). Do not include credentials or other secrets in a
public issue.

Include reproduction steps, affected version/commit, and impact. We aim to
acknowledge within a few days and to coordinate a fix and disclosure timeline
with you.

## Scope — please pay special attention to

- **Venue credentials** for Alpaca, Interactive Brokers, Zerodha, Angel One,
  Upstox, Dhan, Fyers and OpenAlgo. `stockwise venue login <VENUE>` reads them from
  standard input and stores them only in the OS keyring. Report any way they
  reach a file, a log, an error message, a URL or an MCP reply.
- **The real-money boundary.** StockWise does not trade with real money, and its
  code has no address of an Alpaca account that has any. `order buy`, `order sell`, `tui`,
  `mcp` and `run` use the paper ledger on your computer, and `run --live` is
  refused. One command sends orders to a broker: `order confirm`, to an Alpaca
  practice account. It is off by default. (`venue test` reads the balances of
  your real account at an Indian broker, and orders nothing.) Report anything
  that makes StockWise send an order to an account with real money, that makes
  another command send an order to a broker, or that gets an order past the risk limits.
- **Only a person confirms.** An AI app can prepare a practice order over MCP. It
  is sent only after somebody types a code that `order confirm` makes up and
  shows in the terminal. Report any way for an AI app to learn that code, to
  change an order after it was shown, or to have one sent twice. **What this
  cannot stop:** an AI that can also run programs as your user, such as a coding
  agent with a shell. It can open a terminal of its own, read the code and type
  it, change the settings and the waiting orders, replace `stockwise`, or use
  the saved keys without it. The commands that such tools start are refused when
  they can be recognised, which is easy to get around. Because of this, orders
  only go to a practice account.
- **Local data.** `paper.db` (cash, orders and fills), `runs` (what each running
  strategy did last), `run-days` (which days each strategy decided on), `run-history` (settings, strategy text and orders of each start of `run`), `reports` (your monthly pages), `staged` (practice orders that wait for you, and what became
  of earlier ones) and the market vault (`catalog.db` and `.swv` files) are in the `stockwise` folder of your user data
  directory; imported holdings and trades (`holdings`) are in the `stockwise` folder of your user settings
  directory; `statusbar` keeps a small quote cache in your user cache directory. With
  `STOCKWISE_DATA_DIR` all of it is in the folder you name.
  On Linux and macOS, StockWise creates these folders owner-only (0700) and these
  files owner-only (0600), and tightens a readable file when it next opens it. It
  does not change folders that already exist. On Windows, access follows the
  permissions of your user profile.
- **The MCP server.** `stockwise mcp` uses standard input and output.
  `stockwise mcp --transport http` listens on `127.0.0.1` only and checks the
  `Host` header, but uses plain HTTP and has no login: any program or user on the
  same machine can connect, read paper positions and place paper orders. It never
  offers the tools that prepare a practice order.
- **Your real shares and AI apps.** Imported and typed holdings, dated trades and what they earned are private. The MCP
  server shows them only after you write `real_holdings = true` under `[ai_apps]` in the `config.toml` of your settings
  folder. Your AI app and the company behind it then see all three. Without that line the tools do not exist, and
  nothing says whether there is any data. **With the line, an app that is connected with `--read-only` sees them too:**
  that option limits what an app can change, not what it can see. It never switches them on. They are never offered
  over HTTP, and `connect` never adds the line. Report any other way for an AI app to see these numbers or to switch this on, and any
  name, client code, broker, order id or path in an answer, an error or a log. **What this cannot stop:** an AI that can also
  run programs or change files as your user.
- **`stockwise connect <CLIENT>`**, which registers StockWise with an AI app. When
  it edits an existing configuration file, it first copies it to a
  `.stockwise.bak` file beside it. For some apps it runs `claude mcp add`, adds a
  `SKILL.md`, or only prints the command to use.
- **Text from venues.** Terminal control characters, except line breaks and tabs,
  are removed before commands print it. Report any way around this, and any CSV
  output that a spreadsheet would run as a formula.
- The `install.sh` installer and the published release files.

## Good security hygiene for users

- Never commit `stockwise.toml` if it lists your holdings (`[[lots]]`), and never
  commit `paper.db`.
- Type or pipe credentials into `stockwise venue login`; do not put them in
  `stockwise.toml` or on a command line. Delete any file you piped them from.
- If an earlier version created your data folder, make it private once with
  `chmod 700`. Until then other accounts may list its contents and read vault
  files that StockWise has not opened since; `stockwise vault verify` opens every
  file in the catalog.
- Files written by `vault export --out` get your normal file permissions.
- Use `--transport http` only on a machine whose users and programs you trust,
  and do not forward the port to a network. Prefer the default `stdio`.
- An AI app connected to the MCP server can read your paper positions and fills,
  and may send them to its model provider. With `real_holdings = true` this is also true of your real shares.
- Try a strategy with `backtest` and `run --paper` first, and set `[risk]` limits
  in `stockwise.toml`.

## Supported versions

This is a pre-1.0 project. Security fixes target the most recent **tagged
release** (`v0.9.0` as of this update); older release tags are not maintained
unless explicitly announced. Check the
[releases](https://github.com/iamsaquib8/stockwise/releases) for the current
supported tag.
