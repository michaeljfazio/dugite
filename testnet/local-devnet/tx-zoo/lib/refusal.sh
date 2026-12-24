#!/usr/bin/env bash
# What a refused `cardano-cli transaction submit` proves. No devnet and no cardano-cli needed;
# the self-test is testnet/local-devnet/lib/test-zoo-refusal.sh.

# Prints what is wrong with a signed transaction file and returns 0, or returns 1 if it can be sent.
zoo_signed_tx_problem() { # <file>
    if [ -z "$1" ]; then echo "no-signed-tx: no file named"
    elif [ ! -f "$1" ]; then echo "no-signed-tx: $(basename "$1") does not exist"
    elif [ ! -s "$1" ]; then echo "no-signed-tx: $(basename "$1") is empty"
    elif ! jq -e '.cborHex | type == "string" and test("^([0-9a-fA-F]{2})+$")' "$1" >/dev/null 2>&1; then
        echo "no-signed-tx: $(basename "$1") holds no transaction"
    else return 1
    fi
}

# zoo_refusal_verdict <submit-exit-code> <expected-rule> <submit-output>
#
# <expected-rule> is an extended regex for the text that cardano-node's refusal has to contain,
# or empty while no refusal by cardano-node has been recorded for the case. Prints one line:
#   accepted          the submit succeeded
#   no-answer         it failed, but no ledger refused the transaction
#   not-measured      a ledger refused it; there is no recorded reason to compare with
#   named <text>      refused, and the refusal names the expected rule
#   other-reason      refused for something else
# The rule may stand anywhere in the answer. Failures that come on top of it, or that cardano-node
# gives and dugite does not, are not noticed here.
zoo_refusal_verdict() {
    local rc="$1" want="$2" out="$3" got
    if [ "$rc" -eq 0 ]; then echo accepted; return; fi
    # "Error while submitting tx" is no proof: cardano-cli says that without a socket too.
    if ! grep -q 'ShelleyTxValidationError' <<<"$out"; then echo no-answer; return; fi
    if [ -z "$want" ]; then echo not-measured; return; fi
    got=$(grep -oE "$want" <<<"$out" || true)
    if [ -n "$got" ]; then echo "named ${got%%$'\n'*}"; else echo other-reason; fi
}
