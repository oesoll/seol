#!/bin/sh
# Run the session layer's tests against the layout install.sh makes: bin/, peer/bin/ and peer-hold in one folder
# (they import each other from the folder they run in). peer-hold: $PEER_HOLD, else hold/target/release, else built.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
hold=${PEER_HOLD:-$here/hold/target/release/peer-hold}
[ -x "$hold" ] || (cd "$here/hold" && cargo build --release --quiet)
bin=$(mktemp -d "${TMPDIR:-/tmp}/seol-test.XXXXXX")
trap 'rm -rf "$bin"' EXIT
# Files only, as install.sh copies them: running peer's own tests leaves a __pycache__ folder in peer/bin, and cp
# refusing that folder used to skip peer-hold, so test_sm_session.py stopped at "build peer-hold first".
for f in "$here"/bin/* "$here"/peer/bin/*; do [ -f "$f" ] && cp "$f" "$bin/"; done
cp "$hold" "$bin/peer-hold"
status=0
for t in "$here"/tests/test_*.py; do
    echo "== $(basename "$t")"
    SEOL_BIN=$bin python3 "$t" || status=1
done
exit $status
