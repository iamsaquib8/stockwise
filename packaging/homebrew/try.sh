#!/bin/sh
# Audit, install and test the formula with an archive made by packaging/archive.sh:
#   packaging/homebrew/try.sh VERSION TARGET ARCHIVES OUT
# For CI: it adds the tap ci/stockwise and installs StockWise with Homebrew.
set -eu
version=${1:?usage: try.sh VERSION TARGET ARCHIVES OUT}
target=${2:?usage: try.sh VERSION TARGET ARCHIVES OUT}
archives=$(cd "${3:?usage: try.sh VERSION TARGET ARCHIVES OUT}" && pwd)
out=${4:?usage: try.sh VERSION TARGET ARCHIVES OUT}

# The other platforms get this archive's checksum: nothing downloads them here.
mkdir -p "$out/sums"
for asset in x86_64-unknown-linux-gnu.tar.gz aarch64-unknown-linux-gnu.tar.gz \
  x86_64-apple-darwin.tar.gz aarch64-apple-darwin.tar.gz x86_64-pc-windows-msvc.zip; do
  cp "$archives/stockwise-$target.tar.gz.sha256" "$out/sums/stockwise-$asset.sha256"
done
packaging/render.sh "$version" "$out/sums" "$out"

brew tap-new --no-git ci/stockwise
# Homebrew loads only trusted taps. Installing by the full name, as users do, needs no such step.
brew trust --tap ci/stockwise
formula=$(brew --repository ci/stockwise)/Formula/stockwise.rb
cp "$out/homebrew/stockwise.rb" "$formula"
brew audit --strict --formula ci/stockwise/stockwise
# This version is not released yet, so install the local archive. Its address has no version.
sed -e "s|https://.*/stockwise-$target|file://$archives/stockwise-$target|" \
  -e "s|^  license .*|  version \"$version\"\n&|" "$out/homebrew/stockwise.rb" > "$formula"
grep -q "file://" "$formula"
brew install --formula ci/stockwise/stockwise
brew test ci/stockwise/stockwise
