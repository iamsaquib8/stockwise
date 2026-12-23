- Backtests and paper trading no longer spend cash the account does not have.
  A buy gets what the free cash pays for, charges included, and the rest is
  refused as "not enough cash"; with `--fill close`, and on paper against a live
  price, it is refused whole. Money from a sale or a dividend counts from the
  next bar. Results change for tests
  that used to overspend. A paper account below zero can sell, but not buy,
  until it is positive again
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
