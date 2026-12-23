- Backtests and paper trading no longer spend cash the account does not have.
  A buy gets what the free cash pays for, charges included, and the rest is
  refused as "not enough cash". An order that fills the moment it is placed is
  refused whole. Money from a sale or a dividend counts from the next bar.
  Results change for tests that used to overspend. A paper account below zero
  can sell and close a short, but buy nothing new until it is positive again
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
