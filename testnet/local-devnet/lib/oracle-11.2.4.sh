# shellcheck shell=bash
# Selects the pinned cardano-node 11.2.4 release copy as the oracle of a round.
# Source it BEFORE lib/common.sh, which reads CARDANO_NODE_BIN / CARDANO_CLI_BIN
# when it is sourced, then call require_pinned_11_2_4.

LD_GENESIS_ORACLE_DIR="${LD_GENESIS_ORACLE_DIR:-$HOME/.cache/dugite-oracle/cardano-node-11.2.4}"
CARDANO_NODE_BIN="$LD_GENESIS_ORACLE_DIR/bin/cardano-node"
CARDANO_CLI_BIN="$LD_GENESIS_ORACLE_DIR/bin/cardano-cli"
export LD_GENESIS_ORACLE_DIR CARDANO_NODE_BIN CARDANO_CLI_BIN

# The manifest's SHA-256 is the one run-genesis.sh pins (macOS arm64 copy).
require_pinned_11_2_4() {
    # shellcheck source=oracle-pin.sh
    . "$LD_ROOT/lib/oracle-pin.sh"
    verify_pinned_oracle "$LD_GENESIS_ORACLE_DIR" 11.2.4 \
        24780e25abeb1aa7a357afaadb2c7b6afaca5784dae7c9924be5c6ee5b6dd8f2 \
        || die "the cardano-node 11.2.4 copy in $LD_GENESIS_ORACLE_DIR failed verification"
    require_oracle
}
