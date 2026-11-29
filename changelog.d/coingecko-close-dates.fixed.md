- `history`, `risk` and every other price history of a coin from CoinGecko (the
  backup when Yahoo fails, or the configured provider) date each daily close on
  the day it closes: a 00:00 UTC price was filed under the next day, shifting
  every bar by one and dropping the last full day's close.
