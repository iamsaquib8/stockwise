#!/bin/sh
# Check a published release: packaging/check-release.sh DIR [gh attestation verify options]
# DIR holds every file of the release:
#
#   gh release download v0.9.0 -R iamsaquib8/stockwise --dir release
#   packaging/check-release.sh release -R iamsaquib8/stockwise
#
# Fails when a file is missing, a checksum is wrong, a signed build record is missing, or a
# download does not contain the licences of the bundled crates.
set -eu
cd "${1:?usage: check-release.sh DIR [gh attestation verify options]}"
shift

archives="stockwise-aarch64-apple-darwin.tar.gz stockwise-x86_64-apple-darwin.tar.gz
stockwise-aarch64-unknown-linux-gnu.tar.gz stockwise-x86_64-unknown-linux-gnu.tar.gz
stockwise-aarch64-linux-android.tar.gz stockwise-x86_64-pc-windows-msvc.zip"
packages="stockwise_amd64.deb stockwise_arm64.deb stockwise-x86_64.rpm stockwise-aarch64.rpm"
bundles="stockwise-aarch64-apple-darwin.mcpb stockwise-x86_64-apple-darwin.mcpb
stockwise-aarch64-unknown-linux-gnu.mcpb stockwise-x86_64-unknown-linux-gnu.mcpb
stockwise-x86_64-pc-windows-msvc.mcpb"

failed=0
bad() { echo "FAILED $*" >&2; failed=1; }

files() {
  case $1 in
    *.tar.gz) tar tzf "$1" ;;
    *.zip | *.mcpb) unzip -Z1 "$1" ;;
    *.deb) dpkg-deb --contents "$1" ;;
    *.rpm) rpm -qlp "$1" ;;
  esac
}

for file in $archives $packages $bundles stockwise.json; do
  if [ ! -f "$file" ]; then
    bad "$file: not in the release"
    continue
  fi
  case $file in
    *.mcpb | *.json) ;;
    *) sha256sum --check --quiet "$file.sha256" || bad "$file: checksum" ;;
  esac
  case $file in
    *.json) ;;
    *) files "$file" | grep 'THIRD-PARTY-LICENSES.txt$' > /dev/null || bad "$file: no licence file" ;;
  esac
  gh attestation verify "$file" "$@" > /dev/null || bad "$file: no valid build record"
  echo "checked $file"
done
for archive in $archives; do
  sbom=${archive%.tar.gz}
  sbom=${sbom%.zip}.cdx.json
  [ -f "$sbom" ] || bad "$sbom: not in the release"
done
exit "$failed"
