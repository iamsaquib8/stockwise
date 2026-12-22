- `watch --stream` now gets Binance and Coinbase prices over a live WebSocket connection instead of
  asking for them on a timer. If the connection fails it warns once, polls instead and keeps trying
  to reconnect ([#383](https://github.com/iamsaquib8/stockwise/issues/383)).
