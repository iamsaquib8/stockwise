- `venue`: the Angel One, Dhan and Upstox connectors send the broker's own instrument id, from the list
  each broker publishes daily, and `.BO` shares go to the BSE. Without today's list and one exact match
  no order is sent ([#382](https://github.com/iamsaquib8/stockwise/issues/382)).
