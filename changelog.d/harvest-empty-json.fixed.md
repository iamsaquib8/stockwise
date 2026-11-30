- `harvest --json` on an empty portfolio prints the full documented object (zero
  totals, empty lists, the exemption left) instead of only `loss_candidates` and
  `gain_harvest_candidates`, as `rebalance --json` and the `harvest` AI tool do.
