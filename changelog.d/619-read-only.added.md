- `connect --read-only` and `mcp --read-only` let an AI app look at everything and test strategies, but give it no tool that
  changes the paper account or prepares an order, for example while `run` trades a strategy there.
  `connect` says so when an app that could only read gets all tools again
  ([#619](https://github.com/iamsaquib8/stockwise/issues/619)).
