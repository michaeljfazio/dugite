# LeiosNotify and LeiosFetch as cardano-node 12.0.1 speaks them

One whole message a file, as a pool of a local network of three cardano-node 12.0.1 pools (network
magic 42, blocks of 2 KiB) sent it over NodeToNodeV_16, without the mux headers. `notify-*` are the
replies of LeiosNotify, `fetch-*` those of LeiosFetch. The two requests, `fetch-*-request`, are the
ones that it answered; the client that recorded this wrote them. The votes are by the pools whose
keys are the `committee` of `crates/dugite-ledger/tests/fixtures/leios_certificates_12_0_1.json`.
Nothing in the files was edited.
