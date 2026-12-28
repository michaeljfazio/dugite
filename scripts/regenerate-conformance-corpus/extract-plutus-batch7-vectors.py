#!/usr/bin/env python3
"""Vendor plutus's conformance vectors for the builtins of protocol version 12.

The conformance corpus that CI downloads is pinned at plutus 1.71.0.0, which
has no vectors for `multiIndexArray`, `policies`, `assetCount`, `keepPolicies`
and `dropPolicies`. This copies them, unmodified, from a plutus source tree of
1.73.0.0 (the one cardano-node 12.0.1 builds with) into one JSON file, together
with the costs that the reference cost model gives those five builtins and
`unionValue`, which some of the vectors use and 1.72 re-costed (the budgets of
the vectors are computed with them).

Usage:
    extract-plutus-batch7-vectors.py <plutus-source-tree> [<out.json>]
"""

import json
import sys
from pathlib import Path

BUILTINS = ["multiIndexArray", "policies", "assetCount", "keepPolicies", "dropPolicies"]
CASES = "plutus-conformance/test-cases/uplc/evaluation/builtin/semantics"
MODEL = "plutus-core/cost-model/data/builtinCostModelE.json"
VERSION = "1.73.0.0"


def main() -> int:
    if len(sys.argv) not in (2, 3):
        print(__doc__, file=sys.stderr)
        return 2
    tree = Path(sys.argv[1])
    default = Path(__file__).resolve().parents[2]
    default = default / "tests/conformance/upstream/plutus-batch7-vectors.json"
    out = Path(sys.argv[2]) if len(sys.argv) == 3 else default

    vectors = []
    for builtin in BUILTINS:
        for flat in sorted((tree / CASES / builtin).glob("*/*.flat")):
            vectors.append(
                {
                    "name": flat.stem,
                    "flat": flat.read_bytes().hex(),
                    "expected": flat.with_suffix(".flat.expected").read_bytes().hex(),
                    "budget": flat.with_suffix(".budget.expected").read_text(),
                }
            )
    model = json.loads((tree / MODEL).read_text())
    doc = {
        "source": f"IntersectMBO/plutus {VERSION}: {CASES}",
        "cost_model_source": f"IntersectMBO/plutus {VERSION}: {MODEL}",
        "cost_model": {b: model[b] for b in [*BUILTINS, "unionValue"]},
        "vectors": vectors,
    }
    out.write_text(json.dumps(doc, indent=1) + "\n")
    print(f"{len(vectors)} vectors -> {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
