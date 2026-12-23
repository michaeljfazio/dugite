# shellcheck shell=bash
# Block observers of soak.sh.

# record_cardano <observer> <log> <csv> follows a cardano-node log
# (MachineFormat, one JSON object per line) and appends one blocks.csv row for
# each block it forged or added to its chain.
#
# Almost every line is neither: the samplers' connections alone give hundreds
# of MB a round. So one grep drops those and one jq reads the rest. A shell
# loop that starts processes for each line falls behind, and the rows it has
# not reached when the round ends are lost.
record_cardano() {
    local observer="$1" log="$2" out="$3"
    tail -n 0 -F "$log" 2>/dev/null \
        | grep --line-buffered -F \
            -e 'Forge.Loop.AdoptedBlock' \
            -e 'Forge.Loop.ForgedBlock' \
            -e 'ChainDB.AddBlockEvent.AddedToCurrentChain' \
        | jq -rR --unbuffered --arg observer "$observer" '
            fromjson?
            | (.at // (now | todateiso8601)) as $ts
            | if .ns == "Forge.Loop.AdoptedBlock" or .ns == "Forge.Loop.ForgedBlock" then
                # AdoptedBlock has .data.blockHash, ForgedBlock has .data.block
                [$ts, $observer, "forge", (.data.slot // "?"),
                 (.data.blockHash // .data.block // "?"), "", "", ""]
              elif .ns == "ChainDB.AddBlockEvent.AddedToCurrentChain" then
                # newtip is "hash@slot"
                [$ts, $observer, "recv", (.data.newSuffixSelectView.slotNo // "?"),
                 ((.data.newtip // "?") | split("@")[0]), "", "", ""]
              else empty end
            | map(tostring) | join(",")' >> "$out"
}
