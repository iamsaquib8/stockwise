# A tour of the desk and one backtest, for the top of the README. Run from the repository root, with the released
# version as `stockwise` on your PATH:
#     vhs assets/demo.tape
# Uses live prices, a throwaway home folder, and the made-up holdings and trades in demo.toml and demo-trades.csv.
# Coins trade all week. To see share prices move, record from 09:15 to 15:30 in India.

Output assets/demo.gif

Set Shell "bash"
Set FontSize 19
Set Width 1200
Set Height 690
Set Padding 16
Set Theme "Dracula"
Set Framerate 12
Set TypingSpeed 45ms

Hide
Type@5ms "export HOME=$(mktemp -d) PS1='$ '; cp assets/demo.toml $HOME/stockwise.toml; cp assets/demo-trades.csv $HOME/trades.csv; cd $HOME"
Enter
# The first backtest downloads the prices; do it off camera.
Type@5ms "stockwise holdings trades trades.csv --broker csv --yes > /dev/null; stockwise backtest sma-cross --symbols AAPL --size 25% --from 2021-12-06 > /dev/null 2>&1; clear; echo saved"
Enter
Sleep 12s
Type@5ms "clear"
Enter
Sleep 500ms
Show

# Waiting for prices and downloads is cut from the recording.
Type "stockwise"
Sleep 400ms
Enter
Hide
Sleep 6s
Show
Sleep 3s

# Find a share, and see its chart with your buys and sells.
Type "/"
Sleep 400ms
Type@180ms "reli"
Sleep 800ms
Enter
Sleep 600ms
Enter
Hide
Sleep 5s
Type "a"
Sleep 3s
Show
Sleep 4s

# Live coins and the order book.
Type "1"
Sleep 300ms
Type "]"
Sleep 4s
Type "3"
Sleep 4s

# A paper order. Without a limit it fills at once.
Type "o"
Sleep 1s
Type@200ms "0.05"
Tab
Backspace@30ms 10
Sleep 2s
Enter
Sleep 1500ms
Type "4"
Sleep 3500ms
Hide
Type "q"
Sleep 500ms
Type@5ms "clear"
Enter
Sleep 300ms
Show

Type "stockwise backtest sma-cross --symbols AAPL --size 25% --from 2021-12-06"
Sleep 400ms
Enter
Hide
Sleep 5s
Show
Sleep 7s
