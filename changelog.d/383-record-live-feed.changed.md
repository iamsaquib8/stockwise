- `vault record` now saves every streamed Binance and Coinbase tick instead of one quote a second,
  writes every few seconds so a crash or Ctrl+C loses at most the last batch, skips unchanged
  quotes and ends with a per-symbol summary
  ([#383](https://github.com/iamsaquib8/stockwise/issues/383)).
