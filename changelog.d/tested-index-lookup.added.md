- New entries in `tested.jsonl` also save the market index and its return. Older entries still read as before with the
  index unknown. The engine adds `last_test_for` and `last_tests_by_strategy` (`SavedTest`, `SavedIndex`, `VsHolding`) so
  the desk, dashboard and `stockwise tested --symbols` take the same numbers from one place, mark baskets, say when a test
  lost to holding, and say `not tested` for a share without a saved test ([#739](https://github.com/iamsaquib8/stockwise/issues/739)).
