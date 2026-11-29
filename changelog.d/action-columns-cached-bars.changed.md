- The Action columns of `portfolio`, `checkup`, `today`, `hot` and the digest
  use the daily bars already cached by `portfolio review`, `history` or the
  worker, so they apply the same ATR and 20-day rules as `portfolio review`
  instead of the 200-day average alone.
