#!/bin/sh
# Publish the workspace crates to crates.io: packaging/crates/publish.sh VERSION
# Versions already on crates.io are skipped, so a run that stopped half way can be repeated.
# Run `cargo package --workspace --locked` first: it compiles every crate as it will be
# published. Nothing is compiled here, where the crates.io token is in the environment.
set -eu
version=${1:?usage: publish.sh VERSION}

# crates.io lets an account add 5 new names at once and then one every 10 minutes. New
# versions of known names: 30, then one a minute. https://crates.io/docs/rate-limits
burst=5
pause=620

# HTTP status of a crates.io API path. crates.io asks for one request a second at most.
status() {
  sleep 1
  curl --silent --show-error --retry 5 --user-agent stockwise-release \
    --output /dev/null --write-out '%{http_code}' "https://crates.io/api/v1/crates/$1" || true
}

on_crates_io() {
  code=$(status "$1")
  case $code in
    200) return 0 ;;
    404) return 1 ;;
    *) echo "publish.sh: crates.io answered '$code' for $1" >&2; exit 1 ;;
  esac
}

log=$(mktemp)
trap 'rm -f "$log"' EXIT
new=0
# Each crate after the ones it needs.
for pkg in \
  stockwise-types \
  stockwise-bus \
  stockwise-vault \
  stockwise-engine \
  stockwise-venues \
  stockwise-tui \
  stockwise-mcp \
  stockwise-personal \
  stockwise; do
  if on_crates_io "$pkg/$version"; then
    echo "$pkg $version is already published"
    continue
  fi
  if ! on_crates_io "$pkg"; then
    new=$((new + 1))
    if [ "$new" -gt "$burst" ]; then
      echo "$pkg is new name number $new: waiting $pause seconds for the crates.io limit"
      sleep "$pause"
    fi
  fi
  tries=1
  until cargo publish -p "$pkg" --locked --no-verify 2> "$log"; do
    cat "$log" >&2
    # An earlier run may have used up the limit already.
    if [ "$tries" -ge 3 ] || ! grep -q 'status 429' "$log"; then exit 1; fi
    tries=$((tries + 1))
    echo "crates.io limit reached: trying $pkg again in $pause seconds"
    sleep "$pause"
  done
  cat "$log" >&2
done
