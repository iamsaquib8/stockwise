# Sample portfolio

Four NSE stocks and two US stocks with purchase dates, so `portfolio`,
`portfolio review`, `tax in` and `portfolio analyze` have something to show.
The devcontainer (`.devcontainer/devcontainer.json`) copies it into
`STOCKWISE_HOME`. To try it on your own machine without touching your data:

```bash
export STOCKWISE_HOME="$(mktemp -d)"
cp examples/sample-portfolio/sample-portfolio.json "$STOCKWISE_HOME/portfolio.json"
stockwise portfolio review
```

The figures are illustrative, not anyone's real holdings.
