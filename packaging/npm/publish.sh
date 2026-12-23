#!/bin/sh
# Publish what build.py wrote: packaging/npm/publish.sh OUT VERSION
# Versions already on npm are skipped, so a run that stopped half way can be repeated.
set -eu
out=${1:?usage: publish.sh OUT VERSION}
version=${2:?usage: publish.sh OUT VERSION}
# npm reads a bare "a/b" as a GitHub repository.
case $out in /*) ;; *) out=./$out ;; esac
tag=latest
case $version in *-*) tag=next ;; esac

# The main package goes last: it must not point at packages that are not there yet.
for pkg in "$out"/platform/* "$out"/stockwise; do
  name=$(node -p 'require(require("path").resolve(process.argv[1], "package.json")).name' "$pkg")
  if [ "$(npm view "$name@$version" version 2>/dev/null || true)" = "$version" ]; then
    echo "$name@$version is already published"
  else
    npm publish "$pkg" --provenance --access public --tag "$tag"
  fi
done
