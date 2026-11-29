- `options chain` and `options oi` read the price change of BSE options (BSE
  sends it as `NetChange`), so SENSEX and BANKEX contracts get a build-up
  label (`LB`, `SC`, `SB`, `LU`) instead of none.
