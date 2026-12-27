- `alert check` checks every `[[alerts]]` of your settings once, sends what is new and ends, so that cron, launchd or
  systemd can do it on a schedule. The same alert is told again only after its condition was clearly false, and a
  message that did not go out is sent by the next check ([#608](https://github.com/iamsaquib8/stockwise/issues/608)).
