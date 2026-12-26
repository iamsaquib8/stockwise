- `run --once` trades a paper strategy without staying open: started once between each close and the next open,
  it decides on the finished day, places the orders for that open and ends. It names days it missed. The docs show
  how to start it with launchd, systemd or cron ([#548](https://github.com/iamsaquib8/stockwise/issues/548)).
