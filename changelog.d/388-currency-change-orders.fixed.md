- `run`, `tui` and the MCP order tools handle a share whose feed names another currency better: a
  refused order leaves no cash in the new currency, a basket does not trade its other shares on that
  price, and desk totals leave the share out ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
