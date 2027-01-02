- `MarketFeed::fetch_book` reads up to 5 levels of NSE and BSE depth from a connected OpenAlgo server, preserving exact `Decimal` prices and quantities, recording the local fetch timestamp, and returning explicit errors without stale fallback
  ([#735](https://github.com/iamsaquib8/stockwise/issues/735)).
