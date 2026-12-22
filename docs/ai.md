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
is backed up first (`.stockwise.bak`). `claude-code` and `antigravity` also get the StockWise
agent skill.

To add it by hand, run the command `stockwise` with the argument `mcp`.

## HTTP

```bash
stockwise mcp --transport http --port 8787
```

The server is at `http://127.0.0.1:8787/mcp`. It listens on loopback only and has no password, so
any program on your machine can call it.

## Tools

There are 15 tools.

| Tool | What it does |
|---|---|
| `get_quote` | Latest price |
| `get_bars` | OHLCV bars |
| `get_orderbook` | Order book levels |
| `list_venues` | Venues and whether credentials are stored (never the values) |
| `vault_list`, `vault_verify`, `vault_export` | Read the local vault |
| `vault_pull` | Download bars into the vault |
| `list_strategies` | Built-in strategies and the file format |
| `run_backtest` | Backtest on bars already in the vault |
| `get_paper_positions`, `get_paper_fills` | Read the paper account |
| `preview_order` | Risk check and costs without trading |
| `place_paper_order`, `cancel_paper_order` | Change the paper account |

## Resources

- `stockwise://risk/state`: risk limits and kill switch.
- `stockwise://paper/positions`: paper cash and open positions.

## Care

An assistant can be wrong. Check its numbers with the CLI. StockWise gives no advice, and neither
should an answer built on it. Your paper account and risk limits are sent to the assistant you
connect.
