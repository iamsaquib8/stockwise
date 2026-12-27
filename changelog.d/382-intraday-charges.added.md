- `order buy|sell --intraday` prices an Indian order with intraday instead of delivery charges, in
  the preview and in the paper fill; the MCP `preview_order` and `place_paper_order` tools take
  `intraday` too. Orders that would wait for a price are refused with it
  ([#382](https://github.com/iamsaquib8/stockwise/issues/382)).
