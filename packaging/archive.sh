#!/bin/sh
# Pack a local build like a release archive, to try the recipes on it:
#   packaging/archive.sh BINARY TARGET OUT
set -eu
binary=${1:?usage: archive.sh BINARY TARGET OUT}
target=${2:?usage: archive.sh BINARY TARGET OUT}
out=${3:?usage: archive.sh BINARY TARGET OUT}

name=stockwise-$target
mkdir -p "$out/$name"
cp "$binary" README.md LICENSE CHANGELOG.md DISCLAIMER.md "$out/$name/"
python3 packaging/notices.py "$out/$name/THIRD-PARTY-LICENSES.txt" --target "$target"
cd "$out"
case $target in
  *windows*) archive=$name.zip; python3 -m zipfile -c "$archive" "$name/" ;;
  *) archive=$name.tar.gz; tar czf "$archive" "$name" ;;
esac
if command -v sha256sum > /dev/null; then sha256sum "$archive"; else shasum -a 256 "$archive"; fi > "$archive.sha256"
