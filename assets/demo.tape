# The desk and one backtest, for the top of the README. Run from the repository root:
#     cargo build --release && vhs assets/demo.tape
# Uses live prices, a throwaway home folder and the sample holdings in demo.toml.
# Record while a market is open, so that prices move: from 09:15 to 15:30 in India for the NSE.

Output assets/demo.gif

Set Shell "bash"
Set FontSize 17
Set Width 1200
Set Height 700
Set Padding 16
Set Theme "Dracula"
Set Framerate 12
Set TypingSpeed 45ms

Hide
Type `export PATH="$PWD/target/release:$PATH" HOME="$(mktemp -d)" PS1='$ '; cp assets/demo.toml "$HOME/stockwise.toml"; cd "$HOME"`
Enter
# The first backtest downloads five years of prices; do it off camera.
Type "stockwise backtest sma-cross --symbols AAPL --size 25% > /dev/null 2>&1; clear; echo saved"
Enter
Wait+Screen@90s /\nsaved|^saved/
Type "clear"
Enter
Sleep 500ms
Show

# Waiting for prices and downloads is cut from the recording.
Type "stockwise"
Sleep 400ms
Enter
Hide
Wait+Screen@60s /USDINR=X/
Wait+Screen@60s /live/
Show
Sleep 4500ms
Hide
Enter
Wait+Screen@60s /Bars: [1-9]/
Show
Sleep 3500ms
Type "1"
Sleep 1500ms
Hide
Type "q"
Sleep 500ms
Type "clear"
Enter
Sleep 300ms
Show

Type "stockwise backtest sma-cross --symbols AAPL --size 25%"
Sleep 400ms
Enter
Hide
Wait+Screen@90s /DISCLAIMER/
Show
Sleep 7s
