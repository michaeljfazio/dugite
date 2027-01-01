#!/usr/bin/env bash
# Verify a pinned cardano-node release directory before a round uses it.
# Sourced; defines functions only. Self-test: lib/test-oracle-pin.sh.
#
# The directory is a durable, unmodified copy of a cardano-node release:
#   <dir>/bin/   cardano-node, cardano-cli and the dylibs they load through
#                @executable_path
# The manifest is a `shasum -a 256` list of these files, paths relative to <dir>.
# It is a file of the repository, never one of the directory: whoever replaces a
# binary could write a new manifest beside it.
# Nothing here copies or modifies the directory.

# verify_pinned_oracle <dir> <version> <manifest> — prints one line per problem on
# stderr and returns 1 on the first failed step; returns 0 only when:
#   1. <manifest> exists, is not inside <dir>, and lists bin/cardano-node,
#      bin/cardano-cli and every bin/*.dylib in the directory (a file the
#      manifest leaves out would otherwise pass unchecked);
#   2. `shasum -a 256 -c <manifest>`, run in <dir>, passes for every line
#      (a missing file is a failure, as is a changed one);
#   3. `bin/cardano-node --version` reports exactly <version>;
#   4. `bin/cardano-cli --version` reports the same git rev as the node, so the
#      cli is from the same release.
verify_pinned_oracle() {
    local dir="$1" want="$2" manifest="${3:?manifest}" f rel out node_out cli_out node_ver node_rev cli_rev
    if [ ! -s "$manifest" ]; then
        echo "pinned oracle: no manifest at $manifest" >&2
        return 1
    fi
    manifest="$(cd "$(dirname "$manifest")" && pwd -P)/$(basename "$manifest")"
    case "$manifest" in
        "$(cd "$dir" 2>/dev/null && pwd -P)"/*)
            echo "pinned oracle: the manifest $manifest is inside the directory it has to check" >&2
            return 1 ;;
    esac
    for rel in bin/cardano-node bin/cardano-cli; do
        if ! awk -v p="$rel" '$2 == p || $2 == "*" p { found = 1 } END { exit !found }' "$manifest"; then
            echo "pinned oracle: $manifest does not list $rel" >&2
            return 1
        fi
    done
    for f in "$dir"/bin/*.dylib; do
        [ -e "$f" ] || continue
        rel="bin/$(basename "$f")"
        if ! awk -v p="$rel" '$2 == p || $2 == "*" p { found = 1 } END { exit !found }' "$manifest"; then
            echo "pinned oracle: $manifest does not list $rel" >&2
            return 1
        fi
    done

    if ! out="$(cd "$dir" && shasum -a 256 -c "$manifest" 2>&1)"; then
        echo "pinned oracle: checksum verification FAILED in $dir:" >&2
        printf '%s\n' "$out" | grep -v ': OK$' | sed 's/^/    /' >&2
        return 1
    fi

    # `|| true`: a binary killed at exec must reach the message, not end the
    # caller under `set -euo pipefail`.
    node_out="$("$dir/bin/cardano-node" --version 2>&1 || true)"
    node_ver="$(printf '%s\n' "$node_out" | awk 'NR == 1 && $1 == "cardano-node" { print $2 }')"
    node_rev="$(printf '%s\n' "$node_out" | awk '$1 == "git" && $2 == "rev" { print $3 }')"
    if [ "$node_ver" != "$want" ]; then
        echo "pinned oracle: $dir/bin/cardano-node reports version '${node_ver:-none}', expected $want. Output: $(printf '%s' "$node_out" | head -n 2 | tr '\n' ' ')" >&2
        return 1
    fi
    cli_out="$("$dir/bin/cardano-cli" --version 2>&1 || true)"
    cli_rev="$(printf '%s\n' "$cli_out" | awk '$1 == "git" && $2 == "rev" { print $3 }')"
    if [ -z "$node_rev" ] || [ "$cli_rev" != "$node_rev" ]; then
        echo "pinned oracle: cardano-cli git rev '${cli_rev:-none}' does not match cardano-node git rev '${node_rev:-none}' in $dir/bin" >&2
        return 1
    fi
    return 0
}
