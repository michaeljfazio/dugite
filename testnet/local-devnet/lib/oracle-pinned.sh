# shellcheck shell=bash
# Selects the pinned cardano-node 12.0.1 release copy as the oracle of a round.
# Source it BEFORE lib/common.sh, which reads CARDANO_NODE_BIN / CARDANO_CLI_BIN
# when it is sourced, then call require_pinned_oracle.
#
# LD_ORACLE is set too: a shell that selected another line would refuse these binaries.

LD_PINNED_ORACLE_VERSION=12.0.1
LD_GENESIS_ORACLE_DIR="${LD_GENESIS_ORACLE_DIR:-$HOME/.cache/dugite-oracle/cardano-node-$LD_PINNED_ORACLE_VERSION}"
LD_ORACLE=12.0.1
CARDANO_NODE_BIN="$LD_GENESIS_ORACLE_DIR/bin/cardano-node"
CARDANO_CLI_BIN="$LD_GENESIS_ORACLE_DIR/bin/cardano-cli"
export LD_ORACLE LD_GENESIS_ORACLE_DIR CARDANO_NODE_BIN CARDANO_CLI_BIN

# lib/oracle-12.0.1.sha256 holds the SHA-256 of the two binaries and their dylibs, taken from the
# macOS arm64 copy (git rev 3d11801b2dbec354dfcd66943981f553a6b0093b). The SHA256-ALL.txt of this
# release lists the release archives, not the files in them, so it cannot check the directory.
require_pinned_oracle() {
    # shellcheck source=oracle-pin.sh
    . "$LD_ROOT/lib/oracle-pin.sh"
    verify_pinned_oracle "$LD_GENESIS_ORACLE_DIR" "$LD_PINNED_ORACLE_VERSION" \
        "$LD_ROOT/lib/oracle-$LD_PINNED_ORACLE_VERSION.sha256" \
        || die "the cardano-node $LD_PINNED_ORACLE_VERSION copy in $LD_GENESIS_ORACLE_DIR failed verification"
    require_oracle
}
