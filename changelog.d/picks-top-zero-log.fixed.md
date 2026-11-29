- `picks --top 0` logs only the default list of 15 to the track record, not
  every stock of the scan, so `picks review` measures picks rather than the
  market; each logged list records its length, and `picks review --top N`
  (MCP `picks_review` `top`) keeps the picks ranked N or better, with a line
  per scope when lists of several scopes are mixed.
