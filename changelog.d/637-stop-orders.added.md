- `order buy` and `order sell` take `--stop <PRICE>`: the paper order waits until the price is there, over days, restarts
  and splits, and fills at the real price after a gap. With `--limit` it is a stop order with a limit. The desk's ticket
  has a field for it ([#637](https://github.com/iamsaquib8/stockwise/issues/637)).
