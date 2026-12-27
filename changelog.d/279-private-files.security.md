- `paper.db`, the vault's `catalog.db` and `.swv` files and the `statusbar` cache
  are readable only by you (0600, in 0700 folders) on Linux and macOS; files that
  0.9.0 development builds left readable are tightened when next opened
  ([#279](https://github.com/iamsaquib8/stockwise/issues/279)).
