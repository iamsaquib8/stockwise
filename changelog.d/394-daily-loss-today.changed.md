- `max_daily_loss` counts only today's losses, from the start of the UTC day. A share that fell weeks
  ago no longer blocks every new order, an old gain no longer hides a loss made today, and selling
  at an old loss does not count as today's. US and Indian shares start the day at the venue's
  previous close. Where the start is not known, as for crypto and live orders, a loss still counts
  from the cost. `paper.db` moves to format 3, which older versions refuse to open ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
