#!/usr/bin/env bash
# Self-test for lib/oracle-pin.sh, on a FAKE release directory built in a temp
# dir (stub cardano-node / cardano-cli scripts and a stub dylib). The real
# pinned release is never touched.
#
# Pins:
#   1. A good directory passes.
#   2. RED: a changed file -> refused.
#   3. RED: a file the manifest lists is missing -> refused.
#   4. RED: no manifest -> refused.
#   5. RED: manifest omits bin/cardano-node -> refused (would pass unchecked).
#   6. RED: a dylib in bin/ that the manifest omits -> refused.
#   7. RED: cardano-node reports another version -> refused.
#   8. RED: cardano-node dies at exec (no version output) -> refused.
#   9. RED: cardano-cli from another git rev -> refused.
#  10. RED: a replaced binary with a regenerated manifest -> refused.
#
# Cases 2-9 pin the manifest as it is, so each is refused for its own reason.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/oracle-pin.sh"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
FAIL=0
REV=206291115de9cc2c6661827e60748468062f421b

# make_release <dir> <node-version> <cli-rev> — a fresh fake release + manifest.
make_release() {
    local d="$1" ver="$2" cli_rev="$3"
    rm -rf "$d"; mkdir -p "$d/bin"
    printf '#!/bin/sh\necho "cardano-node %s - darwin-aarch64 - ghc-9.6"\necho "git rev %s"\n' "$ver" "$REV" > "$d/bin/cardano-node"
    printf '#!/bin/sh\necho "cardano-cli 11.7.0.0 - darwin-aarch64 - ghc-9.6"\necho "git rev %s"\n' "$cli_rev" > "$d/bin/cardano-cli"
    printf 'not really a dylib\n' > "$d/bin/libsodium.23.dylib"
    chmod +x "$d/bin/cardano-node" "$d/bin/cardano-cli"
    (cd "$d" && shasum -a 256 bin/cardano-node bin/cardano-cli bin/libsodium.23.dylib > SHA256-ALL.txt)
}

# expect <label> <want: pass|refuse> <dir> [manifest-sha256]
expect() {
    local got err pin="${4:-}"
    [ -n "$pin" ] || pin="$(shasum -a 256 "$3/SHA256-ALL.txt" 2>/dev/null | awk '{ print $1 }' || true)"
    if err="$(verify_pinned_oracle "$3" 11.2.4 "${pin:-none}" 2>&1)"; then got=pass; else got=refuse; fi
    if [ "$got" = "$2" ]; then
        echo "ok:   $1 -> $got${err:+ ($(printf '%s' "$err" | tr '\n' ' ' | sed 's/  */ /g'))}"
    else
        echo "FAIL: $1 -> got $got, want $2${err:+ ($err)}"
        FAIL=1
    fi
}

D="$TMP/rel"
make_release "$D" 11.2.4 "$REV"
expect "1. good release directory" pass "$D"

make_release "$D" 11.2.4 "$REV"
printf 'tampered\n' >> "$D/bin/libsodium.23.dylib"
expect "2. changed dylib" refuse "$D"

make_release "$D" 11.2.4 "$REV"
rm "$D/bin/cardano-cli"
expect "3. listed file missing" refuse "$D"

make_release "$D" 11.2.4 "$REV"
rm "$D/SHA256-ALL.txt"
expect "4. no manifest" refuse "$D"

make_release "$D" 11.2.4 "$REV"
grep -v ' bin/cardano-node$' "$D/SHA256-ALL.txt" > "$D/m" && mv "$D/m" "$D/SHA256-ALL.txt"
expect "5. manifest omits bin/cardano-node" refuse "$D"

make_release "$D" 11.2.4 "$REV"
printf 'unlisted\n' > "$D/bin/libextra.1.dylib"
expect "6. unlisted dylib in bin/" refuse "$D"

make_release "$D" 11.2.3 "$REV"
expect "7. cardano-node reports 11.2.3" refuse "$D"

make_release "$D" 11.2.4 "$REV"
printf '#!/bin/sh\nkill -9 $$\n' > "$D/bin/cardano-node"; chmod +x "$D/bin/cardano-node"
(cd "$D" && shasum -a 256 bin/cardano-node bin/cardano-cli bin/libsodium.23.dylib > SHA256-ALL.txt)
expect "8. cardano-node killed at exec" refuse "$D"

make_release "$D" 11.2.4 0000000000000000000000000000000000000000
expect "9. cardano-cli from another git rev" refuse "$D"

make_release "$D" 11.2.4 "$REV"
PIN="$(shasum -a 256 "$D/SHA256-ALL.txt" | awk '{ print $1 }')"
printf 'replaced\n' >> "$D/bin/libsodium.23.dylib"
(cd "$D" && shasum -a 256 bin/cardano-node bin/cardano-cli bin/libsodium.23.dylib > SHA256-ALL.txt)
expect "10. replaced file, regenerated manifest" refuse "$D" "$PIN"

if [ "$FAIL" = 0 ]; then
    echo "ALL PASS"
else
    echo "SELF-TEST FAILED"
    exit 1
fi
