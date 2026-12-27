- `run` on daily bars never fills an order at a price from the day it was decided on. Before a US half day, after the
  computer had slept over the close, it could fill at once at the old closing price
  ([#394](https://github.com/iamsaquib8/stockwise/issues/394)).
