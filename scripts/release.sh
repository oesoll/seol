#!/bin/zsh
# Build the Mac pieces from the pinned sources and publish them as a GitHub release, so installing needs no
# Xcode and no Rust. Usage: scripts/release.sh --pins vX.Y.Z   writes RELEASE, to commit before the tag
#                           scripts/release.sh vX.Y.Z          builds and publishes
#
# RELEASE records which sm, Fine, hold and agy-tui sources the archive was built from. install.sh uses the archive only
# while the checkout still matches; after any change to those, it builds from source until the next release.
#
# In this order nobody meets a main whose archive is not there yet: push sm, fine and peer; --pins, commit; push the
# tag alone; build in a fresh clone of the tag (no ../GhosttyTerminal beside sm and fine, as anyone else has it); push main.
set -euo pipefail
here=${0:A:h:h}
usage="usage: scripts/release.sh [--pins] vX.Y.Z"
pins=0; [[ ${1:-} == --pins ]] && { pins=1; shift; }
tag=${1:?$usage}
[[ $(uname -m) == arm64 ]] || { echo "build on Apple Silicon" >&2; exit 1; }
cd $here
write_pins() {
    echo "$tag"
    echo "sm $(git rev-parse HEAD:sm)"
    echo "fine $(git rev-parse HEAD:fine)"
    echo "hold $(git rev-parse HEAD:hold)"
    echo "agy-tui $(git rev-parse HEAD:agy-tui)"
}
if (( pins )); then write_pins > RELEASE; cat RELEASE; exit 0; fi
git submodule update --init --quiet
git diff --quiet --ignore-submodules=untracked HEAD -- bin hold agy-tui sm fine peer RELEASE \
    || { echo "commit first: the release must match the pins" >&2; exit 1; }
[[ "$(write_pins)" == "$(cat RELEASE)" ]] \
    || { echo "RELEASE is not this commit's: scripts/release.sh --pins $tag, then commit it" >&2; exit 1; }

out=$here/.build/release; rm -rf $out; mkdir -p $out/seol/bin
(cd hold && cargo build --release --quiet)
install -m 0755 hold/target/release/peer-hold $out/seol/bin/peer-hold
(cd agy-tui && cargo build --release --quiet)
install -m 0755 agy-tui/target/release/agy-tui $out/seol/bin/agy-tui
zsh sm/scripts/package-app.sh release > /dev/null
zsh fine/scripts/package-app.sh release > /dev/null
ditto sm/.build/SpaceManager.app $out/seol/SpaceManager.app
ditto fine/.build/Fine.app $out/seol/Fine.app
install -m 0755 sm/.build/release/sm $out/seol/bin/sm
install -m 0755 fine/.build/release/fine-cli $out/seol/bin/fine
# One signature for every binary: the macOS grants (Screen Recording, Accessibility) then survive updates.
identity="${SEOL_SIGN_IDENTITY:-$(security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Apple Development/ { print $2; exit }')}"
for b in $out/seol/bin/*; do codesign --force -s "${identity:--}" "$b"; done
asset=$out/seol-macos-arm64.zip
ditto -c -k --keepParent $out/seol $asset

gh release create "$tag" "$asset" --repo oesoll/seol --title "seol $tag" \
    --notes "Prebuilt for macOS on Apple Silicon: SpaceManager.app (sm), Fine.app, and the sm, fine, peer-hold and agy-tui binaries. install.sh downloads this; no Xcode or Rust needed."
echo "released $tag; now push main"
