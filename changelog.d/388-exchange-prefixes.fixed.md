- `watch` and the other live-quote commands now refuse an unknown `VENUE:` prefix instead of
  ignoring it, and map prefixes such as `LON:`, `XETRA:`, `TSX:`, `ASX:` and `HKEX:` to the
  matching Yahoo ticker ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
