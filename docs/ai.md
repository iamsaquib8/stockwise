# MCP and AI hosts

`stockwise mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server. It lets an
AI assistant read market data, run backtests and place **paper** orders. It has no tool that
places a live order.

## Connect

```bash
stockwise connect --list          # hosts and whether each is detected
stockwise connect cursor          # register with one host
```

Hosts: `claude-desktop`, `claude-code`, `cursor`, `windsurf`, `vscode`, `cline`, `gemini-cli`,
`antigravity`, `codex`, `zed`, `lm-studio`, `opencode`, `goose`, `continue`. For `goose` and
`continue`, `connect` prints the steps and you add the entry yourself. A config file that changes
is backed up first (`.stockwise.bak`). `claude-code` and `antigravity` also get four StockWise
skills: `stockwise`, `stockwise-research`, `stockwise-testing` and `stockwise-paper-trading`.

To add it by hand, run the command `stockwise` with the argument `mcp`.

## HTTP

```bash
stockwise mcp --transport http --port 8787
```

The server is at `http://127.0.0.1:8787/mcp`. It listens on loopback only and has no password, so
any program on your machine can call it.

## Tools

There are 15 tools, grouped here by what they change.

| What it does | Tools |
|---|---|
| Only reads | `get_quote`, `get_bars`, `get_orderbook`, `list_venues`, `vault_list`, `vault_verify`, `vault_export`, `list_strategies`, `get_paper_fills`, `preview_order` |
| Changes saved price history | `vault_pull`, `run_backtest` |
| Changes the paper account | `get_paper_positions` (fills waiting orders first), `cancel_paper_order` |
| Places a paper order | `place_paper_order` |

There is no live order tool. `run_backtest` takes one symbol at a time.

## Resources

- `stockwise://risk/state`: risk limits and kill switch.
- `stockwise://paper/positions`: paper cash and open positions.

## Care

An assistant can be wrong. Check its numbers with the CLI. StockWise gives no advice, and neither
should an answer built on it. Your paper account and risk limits are sent to the assistant you
connect.
