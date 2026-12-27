#!/bin/sh
# Push the recipe that render.sh filled in to the AUR: packaging/aur/push.sh DIST VERSION [REMOTE]
# The first push creates the package. Does nothing when the AUR already has this recipe.
set -eu
dist=${1:?usage: push.sh DIST VERSION [REMOTE]}
version=${2:?usage: push.sh DIST VERSION [REMOTE]}
remote=${3:-ssh://aur@aur.archlinux.org/stockwise-bin.git}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git clone --quiet "$remote" "$work"
cp "$dist/aur/stockwise-bin/PKGBUILD" "$dist/aur/stockwise-bin/.SRCINFO" "$work/"
cd "$work"
git add PKGBUILD .SRCINFO
if git diff --cached --quiet; then
  echo "The AUR recipe is already up to date."
  exit 0
fi
git -c user.name="github-actions[bot]" \
  -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
  commit --quiet -m "stockwise-bin $version"
# The AUR only accepts the branch master.
git push --quiet origin HEAD:master
echo "Pushed stockwise-bin $version."
