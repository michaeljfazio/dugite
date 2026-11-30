# The whole preprod Byron era

`preprod_byron_era.hex` is a copy, byte for byte, of
`crates/dugite-serialization/tests/fixtures/byron_blocks/preprod_byron_era.hex` from the
`byron-body-proof` branch (PR #1312, commit `9b47120637`), where it was added. The original
provenance, from that branch's README:

> the ENTIRE preprod Byron era, one block per line, 46 blocks: the epoch-0 boundary block (EBB,
> first line) followed by 45 signed main blocks, up to slot 84242. Fetched from the public preprod
> relay `preprod-node.play.dev.cardano.org:3001` over node-to-node ChainSync from Origin plus
> BlockFetch of the whole range (each header's hash and slot taken from the chain, no
> re-encoding).

Each line is one real, unmodified block as stored (`[era tag, block]`, hex; tag 0 is the EBB, 1 a
main block). Tests that need a wrong block number change the decoded value in memory.

It is copied here, not referenced, so these tests do not depend on that branch being merged. The
two copies are identical; if #1312 lands, this directory can point at its path instead.

Numbers: the EBB is block number 0 and main blocks are 1 to 45, so the first Shelley block after
this era must be 46.
