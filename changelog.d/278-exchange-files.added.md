- `vault pull RELIANCE.NS --source nse` reads the exchange's official daily files instead of the
  default feed, and `vault pull --market nse` loads every share for a date range; `--source bse`
  works from 2024, and `^NSEI` comes from NSE's index file ([#278](https://github.com/iamsaquib8/stockwise/issues/278)).
