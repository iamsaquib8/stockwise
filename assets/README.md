# Assets

## Brand

- `logo.svg` — square app icon (256×256).
- `banner.svg` — README header.
- `social-preview.svg` / `.png` — 1280×640 card for link previews. Upload the PNG
  in GitHub → Settings → General → Social preview.

To re-render the PNG after editing the SVG (needs Google Chrome):

```bash
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless=new \
  --hide-scrollbars --window-size=1280,640 \
  --screenshot=assets/social-preview.png "file://$PWD/assets/social-preview.svg"
```

## Pictures in the README

`demo.gif` is recorded by `demo.tape` with [VHS](https://github.com/charmbracelet/vhs), using live
prices and the sample holdings in `demo.toml`. Record it while New York is open:

```bash
brew install vhs
cargo build --release
vhs assets/demo.tape
```

`report.png` is the top of a real report page:

```bash
stockwise backtest sma-cross --symbols AAPL --size 25% --report aapl.html
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless=new \
  --hide-scrollbars --window-size=1000,930 --force-device-scale-factor=1.6 \
  --screenshot=assets/report.png "file://$PWD/aapl.html"
```

The other pictures here (`tui.svg`, `markets.svg`, `history.svg`, `backtest.svg`, `sim-card.svg`,
`web-dashboard.png`, `banner.svg`) show version 0.8.2 and are not used in the README.
