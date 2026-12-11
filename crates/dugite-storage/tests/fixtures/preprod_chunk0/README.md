# preprod ImmutableDB chunk 00000, first five blocks

`blocks.txt`: one block per line, `<header hash hex> <block CBOR hex>`.

Source: the first five entries of `immutable/00000.chunk` of a preprod
ImmutableDB (a Mithril-imported database, chunk written 2023-06-09), cut at the
offsets of `00000.secondary`. The chunk was read through an APFS clone; nothing
was modified or downloaded.

| # | kind | header hash | parent |
|---|------|-------------|--------|
| 0 | epoch-0 EBB | 9ad7ff320c9cf74e0f5ee78d22a85ce42bb0a487d0506bf60cfb5a91ea4497d2 | d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937 (the Byron genesis hash) |
| 1 | main block | 1d031daf47281f69cd95ab929c269fd26b1434a56a5bbbd65b7afe85ef96b233 | the EBB |
| 2 | main block | 9972ffaee13b4afcf1a133434161ce25e8ecaf34b7a76e06b0c642125cf911a9 | block 1 |
| 3 | main block | f3d7cd6f93cb4c59b61b28ac974f4a4dccfc44a4c83c1998aad17bb6b7b03446 | block 2 |
| 4 | main block | ab0a64eaf8bc9e96e4df7161d3ace4d32e88cab2315f952665807509e49892eb | block 3 |

The parent column is read from each block's own header bytes.
