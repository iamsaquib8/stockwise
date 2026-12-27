# Sample portfolio

Made-up holdings, four shares on NSE and two in the US, so that the views of your holdings have
something to show. StockWise reads `stockwise.toml` in the folder where you start it:

```bash
cd examples/sample-portfolio
stockwise watch --portfolio
stockwise statusbar --portfolio
stockwise dashboard
```

To keep your own data apart, name an empty folder for everything StockWise saves:

```bash
export STOCKWISE_DATA_DIR="$(mktemp -d)"
```

For your own holdings write `[[lots]]` like these in [your settings](../../docs/commands.md#configuration),
or load your broker's file with [`stockwise holdings import`](../../docs/commands.md#holdings).
