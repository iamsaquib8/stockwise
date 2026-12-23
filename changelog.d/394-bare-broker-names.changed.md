- `order` and `run` refuse to buy a broker name that leaves the exchange open, such as `IBKR:AAPL` or
  `ZERODHA:INFY`, and say what to write instead (`AAPL`, `INFY.NS`). A position that has such a name
  can still be closed ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
