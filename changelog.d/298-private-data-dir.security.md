- The data directory is created owner-only (0700) and every data file is
  written owner-only (0600), not only broker credentials; an existing 0755
  directory is tightened once with a notice
  ([#123](https://github.com/iamsaquib8/stockwise/issues/123)).
