#!/usr/bin/env bash
#
# Regenerate fuzz/seeds/<target>/ from material already committed to the repo.
#
# Why a script rather than hand-copied blobs: seeds are derived data. Every
# input here exists somewhere else in the tree as a test fixture or a network
# config, and this script is the record of which one. Re-run it after adding a
# fixture worth fuzzing from.
#
# Why fuzz/seeds/ rather than fuzz/corpus/ (issue #972): cargo-fuzz owns
# corpus/fuzz_<target>/ and writes minimised inputs into it during a run, so it
# is gitignored. The three real-block seeds this repo shipped for months lived
# in corpus/decode_block/ — a directory cargo-fuzz never reads, because it
# derives the path from the BIN name (fuzz_decode_block). They were loaded by
# nothing. seeds/ is tracked; CI copies it into corpus/fuzz_<target>/ before
# fuzzing.
#
# Usage: scripts/dev/regen-fuzz-seeds.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO_ROOT"

SEEDS="fuzz/seeds"

# Targets declared as [[bin]] in fuzz/Cargo.toml, without the fuzz_ prefix.
#
# Seeds are only written for targets that exist. A seed directory naming a
# target that does not exist is never read by anything — that is #972's
# original defect (corpus/decode_block/ held three real blocks for months while
# cargo-fuzz read corpus/fuzz_decode_block/). xtask/tests/fuzz_matrix_coverage.rs
# asserts the same property from the other side.
DECLARED="$(sed -n 's/^name = "fuzz_\(.*\)"$/\1/p' fuzz/Cargo.toml)"

declared() {
    printf '%s\n' "$DECLARED" | grep -qx "$1"
}

# hex fixture -> raw bytes
unhex() {
    local src="$1" dst="$2"
    tr -d '[:space:]' < "$src" | xxd -r -p > "$dst"
}

# Copy a file verbatim into one or more target seed dirs.
seed_raw() {
    local src="$1" name="$2"
    shift 2
    for target in "$@"; do
        declared "$target" || continue
        mkdir -p "$SEEDS/$target"
        cp "$src" "$SEEDS/$target/$name"
    done
}

# Decode a hex fixture into one or more target seed dirs.
seed_hex() {
    local src="$1" name="$2"
    shift 2
    for target in "$@"; do
        declared "$target" || continue
        mkdir -p "$SEEDS/$target"
        unhex "$src" "$SEEDS/$target/$name"
    done
}

echo "==> regenerating $SEEDS from repo fixtures"
rm -rf "$SEEDS"

# ---------------------------------------------------------------------------
# Which targets are worth seeding with real CBOR
#
# Only targets whose input IS the wire bytes. `tx_validation`, `block_apply`
# and `mempool_admission` build their structures from a fixed byte-struct
# layout (hash at [0..32], fee at [32..40], control bytes, ...) rather than
# decoding CBOR, so real transaction bytes are no better than random there —
# seeding them would just inflate the corpus.
#
# `body_hash` reads a 33-byte prefix (32-byte claimed hash + control byte)
# before the block bytes, so its seeds are prefixed to stay aligned.
# ---------------------------------------------------------------------------
BLOCK_TARGETS=(decode_block encode_roundtrip)
TX_TARGETS=(decode_transaction encode_roundtrip)

# body_hash seed = 32 zero bytes + control 0x03 (round_trip | test_extract,
# so the recomputed hash is used and both code paths run) + block CBOR.
seed_body_hash() {
    local src="$1" name="$2"
    declared body_hash || return 0
    mkdir -p "$SEEDS/body_hash"
    {
        head -c 32 /dev/zero
        printf '\x03'
        cat "$src"
    } > "$SEEDS/body_hash/$name"
}

# ---------------------------------------------------------------------------
# Blocks — real on-chain CBOR, one per era plus the awkward-encoding fixtures.
# ---------------------------------------------------------------------------
for era in shelley mary alonzo babbage conway; do
    src="crates/dugite-serialization/tests/test_vectors/$era.hex"
    [ -f "$src" ] || continue
    seed_hex "$src" "block-$era" "${BLOCK_TARGETS[@]}"
    tmp="$(mktemp)"; unhex "$src" "$tmp"; seed_body_hash "$tmp" "block-$era"; rm -f "$tmp"
done

# Indefinite-length and bignum encodings — the shapes that produced #932/#937.
for f in crates/dugite-serialization/tests/fixtures/*.cbor; do
    [ -f "$f" ] || continue
    name="block-$(basename "$f" .cbor)"
    seed_raw "$f" "$name" "${BLOCK_TARGETS[@]}"
    seed_body_hash "$f" "$name"
done

# ---------------------------------------------------------------------------
# Transactions — standalone tx CBOR.
#
# tx-96ae78f7 is the 324-asset preprod transaction pinned by #930: it is the
# only fixture in the tree that straddles the encodeMap 255/256 header-width
# boundary, which is exactly the boundary #930 and #938 got wrong.
# ---------------------------------------------------------------------------
for f in crates/dugite-ledger/src/validation/fixtures/tx-*.hex; do
    [ -f "$f" ] || continue
    seed_hex "$f" "$(basename "$f" .hex)" "${TX_TARGETS[@]}"
done

for f in crates/dugite-serialization/test_data/*.hex \
         crates/dugite-serialization/tests/fixtures/*.hex; do
    [ -f "$f" ] || continue
    seed_hex "$f" "tx-$(basename "$f" .hex)" "${TX_TARGETS[@]}"
done

# ---------------------------------------------------------------------------
# Ledger snapshot payloads (bincode, no DUGT header: the target frames them).
#
# crash-*: the nightly fuzz_ledger_snapshot crashes (an imbl collection whose
# length prefix dwarfed the input aborted the allocator). Their home is the
# ledger crate's test fixtures, where snapshot_decode_alloc_bound.rs asserts
# they decode to an error; this copies them in so they also seed the fuzzer.
# valid-minimal: a payload that decodes, so mutation starts from valid shape.
# Re-run after any fixture change; `rm -rf "$SEEDS"` above would otherwise
# delete them.
# ---------------------------------------------------------------------------
for f in crates/dugite-ledger/tests/fixtures/snapshot_alloc_bound/*; do
    [ -f "$f" ] || continue
    seed_raw "$f" "$(basename "$f")" ledger_snapshot
done

# ---------------------------------------------------------------------------
# Genesis + topology JSON (#975).
#
# Every network's real genesis, so the fuzzer mutates from a document that
# parses rather than from random bytes. The float->rational fields that broke
# in v2.2.0 (priceSteps, a0, rho, tau, the governance thresholds) only appear
# in a document this shape.
# ---------------------------------------------------------------------------
for net in mainnet preview preprod; do
    for kind in shelley alonzo conway; do
        src="config/$net/$kind-genesis.json"
        [ -f "$src" ] && seed_raw "$src" "$net-$kind-genesis.json" genesis_parse
    done
    for topo in topology cn-topology; do
        src="config/$net/$topo.json"
        # fuzz_topology_parse reads the first 8 bytes as a current-slot value
        # and the rest as the document, so a bare JSON seed is misaligned — the
        # opening `{"Producers"` gets eaten as the slot and the parse fails.
        # Prefix 8 zero bytes to match the layout. (Same class as body_hash's
        # 33-byte prefix; a seed that does not match the target's input layout
        # is not a seed.)
        if [ -f "$src" ] && declared topology_parse; then
            mkdir -p "$SEEDS/topology_parse"
            { head -c 8 /dev/zero; cat "$src"; } > "$SEEDS/topology_parse/$net-$topo.json"
        fi
    done
done

# Preview's Conway genesis with one number that a `Word64` ratio takes or refuses.
seed_conway() {
    local name="$1" edit="$2"
    declared genesis_parse || return 0
    perl -0pe "$edit" config/preview/conway-genesis.json > "$SEEDS/genesis_parse/$name"
}
seed_conway conway-committee-threshold-above-one.json 's/"threshold": \{.*?\}/"threshold": 1.5/s'
seed_conway conway-committee-threshold-decimal.json 's/"threshold": \{.*?\}/"threshold": 0.5/s'
seed_conway conway-min-fee-ref-script-fractional.json 's/("minFeeRefScriptCostPerByte": 15)/$1.5/'

# ---------------------------------------------------------------------------
# CLI key material (#975).
#
# Synthesised, not copied: the repo holds no committed key material and must
# not start. These are structurally real key encodings over all-zero bytes.
#
# fuzz_cli_envelope reads byte 0 as a selector of the envelope type and everything
# after it as the payload, so each seed carries that prefix. Index 3 of the target's
# TYPES table is a stake verification key: 32 bytes.
# ---------------------------------------------------------------------------
seed_cli() {
    local name="$1" hexbody="$2"
    declared cli_envelope || return 0
    mkdir -p "$SEEDS/cli_envelope"
    { printf '\x03'; printf '%s' "$hexbody" | xxd -r -p; } > "$SEEDS/cli_envelope/$name"
}
seed_cli_text() {
    local name="$1" text="$2"
    declared cli_envelope || return 0
    mkdir -p "$SEEDS/cli_envelope"
    { printf '\x03'; printf '%s' "$text"; } > "$SEEDS/cli_envelope/$name"
}
ZERO32="0000000000000000000000000000000000000000000000000000000000000000"
# 0x58 0x20 — the canonical 2-byte CBOR header for a 32-byte payload, the shape
# that is a key.
seed_cli "cbor-wrapped-32" "5820$ZERO32"
# The same 32 bytes with NO CBOR wrapper. Its first byte is 0x00 here, but the
# pre-#935 `& 0xe0` heuristic ate the first byte of any raw key starting
# 0x40..=0x5f — so mutation around this seed walks straight into that range.
seed_cli "raw-32" "$ZERO32"
# A raw key that BEGINS 0x58, i.e. one that looks like a CBOR header and is not.
seed_cli "raw-32-leading-0x58" "58${ZERO32:2}"
# Text forms: a key and a pool id, in hex and bech32.
seed_cli_text "hex-32.txt" "$ZERO32"
seed_cli_text "bech32-vkey.txt" \
    "stake_vk1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq4ayre4"
seed_cli_text "bech32-pool-id.txt" \
    "pool1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq8a7a2d"

# ---------------------------------------------------------------------------
# What a local client sends: one message after the other.
# ---------------------------------------------------------------------------
seed_messages() {
    local target="$1" name="$2" hex="$3"
    declared "$target" || return 0
    mkdir -p "$SEEDS/$target"
    printf '%s' "$hex" | xxd -r -p > "$SEEDS/$target/$name"
}
# MsgSubmitTx of a Conway tx (even and odd length) and of a Byron one, then MsgDone.
seed_messages n2c_tx_submission two-then-done "82008206d8184200008200""8206d81841008103"
seed_messages n2c_tx_submission byron "820082008200d8184100"
# MsgAcquire (volatile tip, immutable tip, origin, a point that is not there), MsgQuery
# (GetSystemStart), MsgReAcquire, MsgRelease, MsgDone.
seed_messages n2c_query acquire-query-done "8108820381018109820381018105810a81058107"
seed_messages n2c_query acquire-points "8200808200821907d15820$(printf '00%.0s' $(seq 1 32))"
seed_messages lsq_query_dispatch queries "82038101820381028203810382038200820082068101"
seed_messages lsq_query_dispatch release-acquire "8105820080820381018107"

# ---------------------------------------------------------------------------
# LeiosNotify and LeiosFetch, as cardano-node 12.0.1 sent them.
# ---------------------------------------------------------------------------
LEIOS=crates/dugite-network/tests/fixtures/cardano-node-12.0.1-leios
for f in "$LEIOS"/notify-*; do seed_raw "$f" "$(basename "$f")" leios_notify_msg; done
for f in "$LEIOS"/fetch-*; do seed_raw "$f" "$(basename "$f")" leios_fetch_msg; done
for f in "$LEIOS"/fetch-{body-of,6,57}-*; do seed_raw "$f" "$(basename "$f")" leios_endorser_block; done
# MsgDone, MsgQuit, MsgCanceled and MsgRequestNext.
seed_messages leios_notify_msg done "8100"
seed_messages leios_notify_msg quit "8101"
seed_messages leios_notify_msg canceled "8102"
seed_messages leios_notify_msg request-next "8103"
seed_messages leios_fetch_msg done "8100"
# A vote has 86 bytes here; the message has 3 before the first.
two="$(xxd -p "$LEIOS/notify-two-votes" | tr -d '\n')"
seed_messages leios_vote first-of-two "${two:6:172}"
seed_messages leios_vote second-of-two "${two:178:172}"
seed_messages leios_vote one "$(xxd -p "$LEIOS/notify-one-vote" | tr -d '\n' | cut -c7-)"
# The certificates at the end of three blocks: 53 bytes of Leios, and none of Peras.
sed -n 's/.*"certifying": "[0-9a-f]*\([0-9a-f]\{108\}\)".*/\1/p' \
    crates/dugite-ledger/tests/fixtures/leios_certificates_12_0_1.json |
    while read -r certs; do
        n=$((${n:-0} + 1))
        seed_messages leios_certificate "block-$n" "$certs"
        # The same with a bit past the last seat: it is valid.
        [ "$n" = 3 ] && seed_messages leios_certificate unused-bit "8241f0${certs:6}"
    done

# ---------------------------------------------------------------------------
# Handshake messages. The input is the message itself for both targets.
# ---------------------------------------------------------------------------
seed_handshake() {
    local name="$1" hex="$2"
    for target in propose_versions handshake; do
        declared "$target" || continue
        mkdir -p "$SEEDS/$target"
        printf '%s' "$hex" | xxd -r -p > "$SEEDS/$target/$name"
    done
}
# `times <hex byte> <n>`
times() { printf "$1%.0s" $(seq 1 "$2"); }
seed_handshake n2n-propose "8200a20e84182af400f40f84182af500f4"
seed_handshake n2n-query "8200a10f84182af500f5"
seed_handshake n2n-peras "8200a10f85182af500f4f5"
seed_handshake n2n-peer-sharing-2 "8200a10f84182af502f4"
# Every kind of CBOR term, which the refusal quotes (crates/dugite-network/src/handshake/term.rs).
seed_handshake n2n-every-term "8200a10e981a01201b80000000000000003b8000000000000000c2410fc3410fd802410f4300ff315f41614162ff62c3a97f6122ff81019f01ffa10102bf0102ffc5f6f4f6f7f820f93e00f98000fa3dcccccdfbc002000000000000f97e00f97c00"
# The deepest and the widest term in the 5760 bytes of a message (0x1679 = 5753).
seed_handshake n2n-deep "8200a10e$(times d7 5755)f6"
seed_handshake n2n-wide "8200a10e991679$(times 37 5753)"
seed_handshake n2c-propose "8200a119801782182af4"
seed_handshake n2c-query "8200a119801782182af5"
seed_handshake n2c-no-query "8200a119801781182a"
# The answers a client reads.
seed_handshake n2n-accept "83010f84182af400f4"
seed_handshake n2c-accept "830119801782182af4"
seed_handshake refuse-version "82028200820e0f"
seed_handshake refuse-decode-error "820283010f781e7065657253686172696e67206973206f7574206f6620626f756e643a2032"
seed_handshake refuse-refused "820283020f6178"
seed_handshake n2n-query-reply "8203a20e84182af400f40f84182af400f4"
seed_handshake n2c-query-reply "8203a119801782182af4"

# ---------------------------------------------------------------------------
# Committed crash fixtures: fuzz/tests/fixtures/<target>/<file> -> fuzz/seeds/<target>/<file>.
#
# A crash input that once failed a target is a regression test AND a seed, and it is not derivable
# from another fixture, so it must live somewhere this script does not delete. `rm -rf "$SEEDS"`
# above would otherwise erase every crash seed on the next regen. The tests include_bytes! the
# fixture; this loop copies the same bytes into the seed directory, in the layout the target reads
# (structured targets consume the input as an Arbitrary entropy stream, so a fixture is that raw
# stream with no prefix; an empty file is a valid input).
#
# Adding a crash seed = drop the file under fuzz/tests/fixtures/<target>/ and re-run this script.
# ---------------------------------------------------------------------------
for dir in fuzz/tests/fixtures/*/; do
    [ -d "$dir" ] || continue
    target="$(basename "$dir")"
    declared "$target" || { echo "warning: fixtures for undeclared target $target" >&2; continue; }
    mkdir -p "$SEEDS/$target"
    for f in "$dir"*; do
        [ -f "$f" ] || continue
        cp "$f" "$SEEDS/$target/$(basename "$f")"
    done
done

# ---------------------------------------------------------------------------
# Crash regressions (fuzz/regressions/<target>/ holds the exact bytes libFuzzer saved).
#
# fuzz_genesis_parse reads the input as the JSON text itself, so each crash input is
# already in the target's layout. They are Alonzo execution prices that do not fit a
# Word64 ratio (3.1e48, 1.7e56, 6.8e66, 3.3e31) which an earlier float conversion
# saturated into a different number.
# ---------------------------------------------------------------------------
for src in fuzz/regressions/genesis_parse/*; do
    [ -f "$src" ] && seed_raw "$src" "$(basename "$src")" genesis_parse
done

# ---------------------------------------------------------------------------
echo
printf '%-34s %s\n' "TARGET" "SEEDS"
for d in "$SEEDS"/*/; do
    printf '%-34s %s\n' "$(basename "$d")" "$(find "$d" -type f | wc -l | tr -d ' ')"
done
echo
echo "total: $(find "$SEEDS" -type f | wc -l | tr -d ' ') files, $(du -sh "$SEEDS" | cut -f1)"
