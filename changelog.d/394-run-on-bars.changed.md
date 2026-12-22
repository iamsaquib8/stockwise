- `run` trades what `backtest` tested: the strategy sees the same finished bars (`--resolution 1d`,
  the default, or `1m`), starts with its history loaded and fills on live quotes. Before, every polled
  quote counted as a bar. It also takes `--symbols`, prints one line per bar, and after a restart
  carries on without trading the bars it missed ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
