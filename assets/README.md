# Assets

## Brand

- `logo.svg` — square app icon (256×256).
- `banner-light.svg`, `banner-dark.svg` — README header. `chart.svg` is the same chart on the first page of the
  documentation site, coloured by `site/theme.css`. `banner.py` draws all three from a real report (below).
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
prices, the made-up holdings in `demo.toml` and the made-up trades in `demo-trades.csv`. Use the released version,
because the README shows what people can install. Share prices only move while a market is open:

```bash
brew install vhs
vhs assets/demo.tape
```

`dashboard.gif` is recorded from the real page by `dashboard.mjs`. It needs Node 22, Google Chrome and
ffmpeg. In a folder with `demo.toml` saved as `stockwise.toml`, run a backtest, then
`stockwise dashboard --no-open`, and give the address to the script:

```bash
node assets/dashboard.mjs "http://127.0.0.1:8788/k/.../"
```

The banner, the chart, `report-light.png` and `report-dark.png` come from one real report. Make them together, so that
they show the same numbers, and change the numbers in the alternative texts of `README.md` too:

```bash
stockwise backtest sma-cross --symbols AAPL --size 25% --from 2021-12-06 --report aapl.html
python3 assets/banner.py aapl.html
for theme in dark:0 light:1; do
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless=new \
    --hide-scrollbars --window-size=1000,566 --force-device-scale-factor=1.6 \
    --blink-settings=preferredColorScheme=${theme#*:} \
    --screenshot=assets/report-${theme%:*}.png "file://$PWD/aapl.html"
done
```

The other pictures here (`tui.svg`, `markets.svg`, `history.svg`, `backtest.svg`, `sim-card.svg`,
`web-dashboard.png`, `banner.svg`) show version 0.8.2 and are not used in the README. Keep `banner.svg`: the page of
0.8.2 on crates.io loads it from here.
