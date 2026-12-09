#!/bin/sh
# Build agy-tui for this machine and put it next to peer (not in git: a per-arch binary).
set -e
here=$(cd "$(dirname "$0")" && pwd)
cd "$here" && cargo build --release --quiet
dest=${1:-"$HOME/.smux/bin"}
if cmp -s "$here/target/release/agy-tui" "$dest/agy-tui"; then echo "$dest/agy-tui is up to date"; exit 0; fi
install -m 0755 "$here/target/release/agy-tui" "$dest/agy-tui.new" && mv -f "$dest/agy-tui.new" "$dest/agy-tui"
echo "installed $dest/agy-tui"
