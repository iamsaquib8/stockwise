- `order` books US shares in dollars whatever `currency` your config sets; before, `currency = "INR"`
  booked a $200 share as 200 rupees. If you set another currency, paper US positions and cash from
  then are wrong: you can sell them, but to buy those shares again start a new paper ledger by removing
  `paper.db` ([#388](https://github.com/iamsaquib8/stockwise/issues/388)).
