- `order buy --limit` that waits now fills: `run` watches every open order, and each `order` command
  first checks the 1-minute prices since it was placed (daily ones where minutes no longer reach).
  `order status` lists waiting orders too ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
