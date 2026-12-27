#!/bin/sh
# Pack, install and run the npm packages for one platform, from an archive made by
# packaging/archive.sh: packaging/npm/try.sh VERSION PLATFORM ARCHIVES OUT
set -eu
version=${1:?usage: try.sh VERSION PLATFORM ARCHIVES OUT}
platform=${2:?usage: try.sh VERSION PLATFORM ARCHIVES OUT}
archives=${3:?usage: try.sh VERSION PLATFORM ARCHIVES OUT}
out=${4:?usage: try.sh VERSION PLATFORM ARCHIVES OUT}

python3 packaging/npm/build.py "$version" "$archives" "$out/packages" --only "$platform"
mkdir -p "$out/try"
cd "$out/try"
npm pack "../packages/platform/$platform" ../packages/stockwise
# Offline: the other platform packages must never be fetched from the public registry.
npm install --ignore-scripts --offline ./*.tgz
test "$(npx --no-install stockwise --version)" = "stockwise $version"

# As an AI app starts it. The pause keeps the input open until the answer is out.
STOCKWISE_DATA_DIR=$PWD/data
export STOCKWISE_DATA_DIR
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"try","version":"1"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
  sleep 5
} | npx --no-install stockwise mcp > answers.jsonl
grep -q '"name":"run_backtest"' answers.jsonl
echo "stockwise $version runs from npm on $platform and lists its tools."
