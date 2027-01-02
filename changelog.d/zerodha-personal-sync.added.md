- `holdings sync --broker zerodha`, `venue login zerodha --exchange`, `order check --verify-kite`,
  and `[brokers.zerodha] holdings = true` add read-only Zerodha Personal tier support via the new
  shared `BrokerPortfolio` trait, with a double-counting guard when `holdings/zerodha.json` exists.
