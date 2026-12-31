# Answers recorded from cardano-cli

These files hold what the real cardano-cli 11.7.0.0 of cardano-node 11.2.4 answered, and `n2c_pool_state_12.json`, `cardano_node_12`, `dijkstra_transaction`, `dijkstra_scripts`, `governance`, `tx_view` and `ledger_state` what cardano-cli 12.0.0.0 of cardano-node 12.0.1 did. Each names the version and git rev in its `cardano_cli` field, except `n2c_gov_replies.json`, which is a bare list. No dugite code took part in making them.

| File | Test |
|---|---|
| `kes_period_info/cardano_cli_11.json` | `query_n2c_commands.rs` |
| `stake_address_info/cardano_cli_11.json` | `query_n2c_commands.rs` |
| `n2c_gov_replies.json` | `query_n2c_commands.rs` |
| `n2c_pool_state_12.json` | `query_n2c_commands.rs` |
| `cardano_node_12/ledger_state.{cbor,json}` | `query_n2c_commands.rs` |
| `cardano_node_12/protocol_state.json` | `query_n2c_commands.rs`, `encoding.rs` in `dugite-node` |
| `n2c_yaml_replies.json` | `query_n2c_commands.rs` |
| `yaml_texts.json` | `yaml_text.rs` in `src/commands` |
| `n2c_chained_replies.json` | `query_n2c_commands.rs` |
| `n2c_ledger_peers.json` | `query_n2c_commands.rs` |
| `n2c_committee_state/filters.json` | `query_n2c_commands.rs` |
| `n2c_utxo_eras.json` | `query_n2c_commands.rs` |
| `n2c_command_lines.json` | `query_n2c_commands.rs`, `query_tip.rs` |
| `key_types/cardano-cli-11.7.json` | `key_types.rs` |
| `script_data/cardano-cli-11.7.json` | `script_data.rs`, `datum_bytes.rs` |
| `tx_outs/cardano-cli-11.7.json` | `tx_outs.rs` |
| `plutus_spend/cardano-cli-11.7.json` | `datum_bytes.rs` |
| `hash_strings/cardano-cli-11.7.json` | `hash_strings.rs` |
| `script_files/cardano-cli-11.7.json` | `script_files.rs` |
| `tx_ins/cardano-cli-11.7.json` | `tx_ins.rs` |
| `addresses/cardano-cli-11.7.json` | `addresses.rs` |
| `offline_files/cardano-cli-11.7.json` | `offline_files.rs` |
| `min_fee/cardano-cli-11.7.json` | `min_fee.rs` |
| `tx_files/cardano-cli-11.7.json` | `tx_files.rs` |
| `balance/cardano-cli-11.7.json` | `balance.rs` |
| `param_update/cardano-cli-11.7.json` | `param_update.rs` |
| `dijkstra_transaction/cardano-cli-12.json` | `dijkstra_transaction.rs`, `balance.rs` |
| `dijkstra_scripts/{transaction,sub-transaction}.json` | `dijkstra_scripts.rs` |
| `governance/cardano-cli-12.json` | `governance_files.rs` |
| `tx_view/cardano-cli-12.json` | `tx_view.rs` |
| `cost_models/cardano-cli-11.7.json` | `cost_models.rs` |
| `byron_keys/cardano-cli-11.7.json` | `byron_keys.rs` |
| `hash_strings/anchors-cardano-cli-11.7.json` | `hash_strings.rs` |
| `collection_sizes/cardano-cli-11.7.json` | `collection_sizes.rs` |
| `script_witnesses/cardano-cli-11.7.json` | `transactions.rs` |
| `tx_fields/cardano-cli-11.7.json` | `transactions.rs` |

## Upstream goldens

`n2c_committee_state/golden/` is cardano-ledger's, rev 8af7a3a915, `libs/cardano-ledger-api/golden/conway/`: `cbor.hex` is `cbor/queryCommitteeMembersState.cbor` in hex, and `empty.json` and `members.json` are the two elements of `json/queryCommitteeMembersState.json`, dedented by one level. `query_n2c_commands.rs` uses them.

## The two query files

No node ran. The replies are made by hand from the ledger's encodings (`GenesisConfig`, `PraosState`, the era history, the delegation maps, `GovActionState`), and a small responder served them to cardano-cli over a Unix socket. It speaks three of the node-to-client protocols:

- Handshake (0): it accepts the highest version offered, which for this cardano-cli is 23.
- Chain sync (5): cardano-cli reads the tip here, not with a query. `MsgFindIntersect` is answered with `MsgIntersectNotFound` (`[6, tip]`) and `MsgRequestNext` with `MsgRollBackward` to the origin (`[3, [], tip]`). `tip_slot` is that tip's slot, `null` for a chain at genesis.
- Local state query (7): every acquire is granted, and a query is answered by looking up its bytes. A query without a reply closes the connection.

cardano-cli wraps the era queries in `GetCBOR` (`[9, query]`) and gets the reply in a CBOR tag 24. dugite-cli sends the plain query, so the files hold the plain query and reply, with the same bytes inside.

`stdout`, `exit` and `out_file` are cardano-cli's own. `error` is its message without the call stack and the usage text.

`n2c_gov_replies.json` is made the same way, for `gov-state`, `ratify-state`, `proposals`, `future-pparams` and `drep-state`: a list of the command's `args`, the plain `query`, the whole `reply` (`MsgResult`) and `stdout`, `null` where cardano-cli printed nothing and exited 1.

`yaml_texts.json` is made the same way too: each text was the URL of a pool, and beside it is what `pool-state --output-yaml` printed from behind `url:` to the end of the value. The first texts are chosen, the rest are random.

These have the same fields, in a list `cases` beside `cardano_cli`:

- `n2c_yaml_replies.json`: commands with `--output-yaml`, most with replies of the other files. The last one has texts with control characters.
- `n2c_pool_state_12.json`: `pool-state`, `pool-params` and `leios-committee`, which need version 24 of the node-to-client protocol. The pools are those that the fixtures for cardano-cli 11.7 had. One of them, `4b7c85..1fe5`, and its relay name are from preprod, and the texts of `005464..c713` were changed by hand. The BLS keys are those of pools of preview. `why` says what is wrong or special in a reply. cardano-cli waits for ever where a reply is shorter than its decoder expects, so those cases are not here.
- `n2c_chained_replies.json`: commands that ask again with the first reply. `then` has the later queries and replies.
- `n2c_ledger_peers.json`: `ledger-peer-snapshot`, also with replies that cardano-cli refuses.
- `n2c_committee_state/filters.json`: the query of `committee-state` for each selection of members. The reply is always that of `golden`.
- `ledger_state`: the reply to `ledger-state` without its frame, and what cardano-cli printed. `devnet-11` is the state of a cardano-node 11.2.4 on a private devnet with two pools and no governance actions. `devnet` is the same state in the form of cardano-node 12.0.1, made by hand. `hand` is `devnet` with parts made by hand where it is empty: DReps, votes of accounts, committee members, a VRF key, changed and retiring pools, genesis delegations, BLS keys, Leios committees, an announced endorser block, MIR and a finished reward update with infinite likelihoods and one that is no number. An anchor URL, a relay's name and a metadata URL have an escape sequence, U+009B and a line break; cardano-cli escapes them in YAML, but leaves U+009B as it is in JSON. No node wrote such a state.
- `cardano_node_12`: replies that a cardano-node 12.0.1 sent on private devnets, unchanged (`ledger_state.cbor` is without its frame), and what cardano-cli 12.0.0.0 printed at the same point. `dugite-node` encodes the two protocol states again to the same bytes.
- `n2c_utxo_eras.json`: `utxo` for a node in the era with the hard-fork index `era`, from Shelley (1) to Babbage (5).

`n2c_command_lines.json` holds what cardano-cli sent or wrote for a command line:

- `acquire`: the acquire message on each of its two connections. The first one only finds out the era.
- `utxo_sets`: the UTxO query for a node in each era, without `GetCBOR`. The tag 258 is there from Conway (6) on.
- `tip`: the output for the replies in `n2c_tip_replies`, which dugite-node's encoder wrote. With `--out-file` stdout is `stdout_with_out_file` and the file was the same as `stdout`.
- `protocol_parameters_out_file`: the same for a reply in `n2c_pparams_replies`. `out_file_is_stdout` says that the file was what is printed without the option.

## The files without a node

- `key_types`: `keys` has one key file of each type, made with cardano-cli's own commands or by giving their bytes another type. `commands` has, for each command line, the key types that cardano-cli accepted and what it printed. Option names are dugite-cli's where they differ. `texts` are files with a key as text, in bech32 (named by the prefix) or in hex (named by the length), and `accepted_texts` what cardano-cli printed for those that it took. `certificate` is the description of the certificate that a command writes; its type is `Certificate`, and the file has the layout that the test spells out.
- `script_data`: `hash` is the output of `transaction hash-script-data`, `null` where it refused the input. `inline_datum` is the datum that `transaction build-raw` put into the output.
- `tx_outs`: `outputs` is the output list in the body that `transaction build-raw` wrote, `null` where it refused the command line.
- `plutus_spend`: `tx` is the whole transaction that `transaction build-raw` wrote for one input with a script, datum and redeemer. The names in `datum` and `redeemer` stand for the entries of `data`. The execution units were 22 memory and 11 steps, the protocol parameters `golden/tx-set-encoding/pp.json`, the script `46450101002499`.
- `hash_strings`: for each option the strings that cardano-cli took and those that it refused. All stand for `hash`, or for a hash that is a byte too short or too long: bech32 and bech32m, upper and mixed case, other prefixes, a wrong checksum, padding bits that are not zero.
- `script_files`: `file` is the content of the script file. `raw`, `once`, `twice` and `thrice` in the names count the byte strings around the flat program. `hash` is the output of `hash script` and of `transaction policyid`, `credential` the script hash in a stake registration certificate, `reference` the reference script in an output, `witness` the whole transaction with the script as witness of the input. The datum and the redeemer were `{"int":42}`, the units 1 memory and 2 steps, the protocol parameters `golden/tx-set-encoding/pp.json`. `null` where cardano-cli refused the file.
- `tx_ins`: `tx` is the whole transaction that `transaction build-raw` wrote for `args` followed by a collateral input (if `args` has none), one output, the fee 5 and the protocol parameters `golden/tx-set-encoding/pp.json`, `null` where it refused the command line. `without_tx_out` had no output. Execution units are in cardano-cli's form `(steps, memory)`.
- `script_witnesses` and `tx_fields`: `tx` is the whole transaction that `conway transaction build-raw` wrote for `args`, `null` where it refused them, with the start of its message in `error`. `script_witnesses` has the scripts of inputs, mints, certificates, withdrawals, votes and proposals, `tx_fields` the datums of outputs and the other fields of the body. The protocol parameters were `golden/tx-set-encoding/pp.json`, but for the cases with `without_params`. `files` and `binary_files` (in hex) are the files that `args` names. `transactions/gen.py` makes both files from the `cases.txt` beside each. In the message for `bad` cardano-cli prints a memory address, another one in each run; `gen.py` writes `0x<address>` for it, so that a new run gives the same file. A line of `cases.txt` is a case and its `name`, in this shorthand:
  - `~` is a space inside an argument, `|t` a tab and `|n` a newline. `Ia#0` is the output 0 of the transaction `aa..aa`, and so on for the digits `a` to `f` and `0`.
  - Behind `@@` are the inputs and the collateral. Without `@@` they are `--tx-in Ia#0 --tx-in-collateral I0#0`. `--fee 5` is added where the part before `@@` has no fee.
  - `##` leaves out the protocol parameters.
  - `s0`, `s1` and `s2` are scripts of PlutusV1, V2 and V3, `n1`, `n2` and `n3` native scripts: a signature, an empty `all` and `after` slot 7. `H:`, `A:` and `R:` before one of them stand for its hash, its address and its reward account; `A:k` and `R:k` are those of the key hash `66..66`.
  - `ne` is `n1` in a text envelope, `bad` an envelope of PlutusV2 whose bytes are no program. `j1` and `j2` are data as JSON, `c1`, `cl`, `ci` and `cx` data as CBOR: an integer, a list, a list of indefinite length, and an integer with a byte behind it. `m1` is metadata, `skey` and `vkey` are a payment key.
  - `reg-`, `unreg-`, `oldreg-` (without a deposit), `drep-` and `hot-` are certificates for the script or key behind the dash, `ct` and a number is the certificate with that tag, for `s2`.
  - `vd-`, `vd0-` and `vc-` are votes of a DRep on the action 1, of a DRep on the action 0 and of a committee member. `vk` and `vp` are votes of a DRep with a key and of a pool. `vtwo`, `vrev` and `vrev2` have two voters, the last two not in the ledger's order.
  - `pi` is an info action. `pt-` is a treasury withdrawal with that guardrail script, `pt0` one without.
  - The other names are key types; the files are those of `key_types`. `nofile` does not exist, and `nope` is no address.
- `addresses`: `base16` is what `address info` printed for `text`, `null` where it refused it. `tx-out`, `withdrawal`, `return` (`--deposit-return-stake-address`), `treasury` (`--funds-receiving-stake-address`), `stake-reg` (`--stake-address`), `change` (`--change-address`), `query-utxo`, `query-stake` (`stake-address-info`) and `min-utxo` (`calculate-min-required-utxo`) say whether the option took it; for `change` and the queries that is whether cardano-cli went on to connect to a socket that does not exist. `output` is the output list of the body. The Byron addresses are made by hand and have the root `22..22`.
- `balance`: `body` is the transaction body that `transaction build` wrote for `args`, `null` where it refused them, with the reason in `error`. No node ran: a small responder answered with `utxo`, `pools`, `deposits` (stake credential to lovelace) and the parameters of `n2c_pparams_replies/conway.hex`, and served the document of the anchors.
- `tx_files`: `file` is the whole file that the command wrote, `null` where it refused. The `steps` read the files of the `builds` (`tx-` and the name) and of the steps before (`out`). `PARAMS` stands for `golden/tx-set-encoding/pp.json`. The keys are `42..42`, `43..43` and `44..44`. The `f-` files are `plain` with parts changed by hand. `witness_sets` has the transaction `plain` with a witness set made by hand, and what `sign` with `key1` made of it. `txids` has what `txid` printed for files of each type.
- `dijkstra_transaction`: `file` is the whole file that `dijkstra transaction` wrote for `args`, `null` where it refused them. `utxo`, `parameters` (the whole reply) and the transactions are of a private devnet of cardano-node 12.0.1, where a transaction with `sub1` and `sub2` that dugite-cli built was accepted. `steps` go on from the transaction `case`. The key is the bytes `42..42`.
- `dijkstra_scripts`: the same as `script_witnesses`, with the same names, for `dijkstra transaction build-raw` and `dijkstra sub-transaction build-raw`. `gen.py` in `transactions` made both from the lines in the `.txt` files. The protocol parameters are those of `dijkstra_transaction`. `s3` is a script of PlutusV4 and `K:` before a digit a key hash. `fee` is what `calculate-min-fee` printed for one witness. A sub-transaction was signed with `skey`, taken into a transaction with one input and the fee 5, and the same with `--out-canonical-cbor`: `signed`, `outer` and `canonical` are the Blake2b-256 of these, `null` where cardano-cli refused.
- `cost_models`: `hash` is the script integrity hash of the transaction that `build-raw` made with these `costModels` in the file `golden/tx-set-encoding/pp.json`, `null` where it refused the file. The transaction has one input with the script `s1`, `s2` or `s3` of that folder, for `language`. In `costModels`, `#2` stands for the costs 1, 2, 3 and so on of PlutusV2 as a list, `@2` for the same costs with their names and `~2` for those without the first. `null` stands for a file without `costModels`. The names in `src/commands/cost_model_names` are those that this cardano-cli listed as missing for a model `{}`, in its order.
- `byron_keys`: `key` is the file of `byron key keygen`, made for this test, in hex. `legacy` is the same key in cardano-sl's form, made by hand; cardano-cli took it with `--byron-legacy-formats`. `vkey` is the file of `to-verification`. `public` is the hex line of `signing-key-public`, `addresses` are those of `signing-key-address`, `migrated` is the file of `migrate-delegate-key-from`, in hex. `converted` and `genesis_vkey` are the files of `key convert-byron-key` and `key convert-byron-genesis-vkey`. `forms` has files made from the two by hand, and the public key that cardano-cli printed for each without an option and with `--byron-legacy-formats`, `null` where it refused the file.
- `stake_credentials`: command lines of `stake-address` with each way to name a stake credential, a pool and a DRep, with none and with two. `cborHex` and `description` are those of the certificate, `stdout` is what was printed. A case without them was refused, with exit code 1. The keys are `42..42`, `43..43` and `44..44`.
- `param_update`: `cborHex` is the action that `governance action create-protocol-parameters-update` wrote for `options` (and `more`), with the deposit and the return address at the top, the anchor URL `http://a` and the hash `ab..ab`. `changes` is the same as a file for dugite-cli. `cm.json`, `cm2.json` and `cm4.json` have the models under `costModels` beside them.
- `governance`: `create` has the whole `file` that cardano-cli wrote for the same as `args`, which have dugite-cli's names of the options. `view` has what `governance action view` and `governance vote view` printed for `file`, in the `era` or in both, `null` where they refused it. Some of these files were made by hand. `gen.py` made all of it and can make it again.
- `tx_view`: `json` and `yaml` are what `debug transaction view --tx-file` printed for the transaction `cborHex`, which was made by hand. With `--tx-body-file` cardano-cli printed the same without `witnesses`.
- `min_fee`: `fees` has rows of transaction, key witnesses, Byron witnesses, reference script size and the fee that `transaction calculate-min-fee` printed. `b1` to `b4` were made with `transaction build-raw`, `b1s` is signed. The others are `b1` with a witness set made by hand.
- `hash_strings/anchors-cardano-cli-11.7.json`: for each option the right hash (`5a..5a`) and others that are too short, too long or not hex, with the certificate, vote or proposal that cardano-cli wrote. The commands also had the credential `5a..5a`, the deposit 1, the stake address `test-stake14` of `addresses` and the URLs `https://a.b` and `https://c.d`. `half_an_anchor_or_action_id` has the errors when one of two options that go together is missing.
- `collection_sizes`: `cborHex` is what cardano-cli wrote for a collection of the size in the name. `gen.py` made the file and can make it again. `args` has the names of dugite-cli's options. Where `body_only` is set only the transaction body can be the same: cardano-cli also takes the minting scripts.
