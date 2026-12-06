#!/bin/sh
# Build peer-hold for this machine and put it next to peer (bin/peer-hold, not in git: per-arch binary).
set -e
here=$(cd "$(dirname "$0")" && pwd)
cd "$here" && cargo build --release --quiet
dest=${1:-"$here/../bin"}
# An unchanged binary is left alone: sm restarts idle agents when peer-hold is newer than them.
if cmp -s "$here/target/release/peer-hold" "$dest/peer-hold"; then echo "$dest/peer-hold is up to date"; exit 0; fi
install -m 0755 "$here/target/release/peer-hold" "$dest/peer-hold.new" && mv -f "$dest/peer-hold.new" "$dest/peer-hold"
echo "installed $dest/peer-hold"
