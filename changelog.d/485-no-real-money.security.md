- `venue login alpaca` refuses keys that begin with `AK`, as those of accounts with real money are said to do,
  and the address of such accounts is gone from the code. `run --live`, which never traded, is refused at once
  ([#485](https://github.com/iamsaquib8/stockwise/issues/485)).
