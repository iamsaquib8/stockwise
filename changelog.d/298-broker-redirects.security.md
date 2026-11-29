- `trade` broker requests no longer follow a redirect to another host, so
  custom credential headers and order bodies cannot leave the broker's host;
  public instrument lists still download through CDN redirects
  ([#124](https://github.com/iamsaquib8/stockwise/issues/124)).
