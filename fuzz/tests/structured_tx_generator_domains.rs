//! The structured transaction generator draws only values Haskell can represent, and still draws
//! every value it can. One block per root cause found by the 807-artifact triage of
//! `fuzz_structured_tx_encode`; each has a crash input replayed through the target's exact
//! prologue (`dugite_fuzz::check_structured_tx`: era byte, generation, then P1 decode, P3
//! idempotence, P2 survival) and a coverage test, because narrowing the generator below Haskell's
//! domain would hide bugs as surely as widening it above produces false ones.
//!
//! Haskell references are cardano-ledger rev `95b369053fd32422695a81fb7d5289d6dd35eee2`.

use std::collections::BTreeSet;

use dugite_fuzz::{check_structured_tx, Gen, ENCODABLE_ERAS};
use dugite_primitives::address::Address;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::network::NetworkId;
use dugite_primitives::transaction::{
    Certificate, MIRSource, MIRTarget, Rational, ScriptRef, Transaction, TransactionOutput,
};

fn seed_bytes(seed: u64, len: usize) -> Vec<u8> {
    // xorshift64*: a fixed, platform-independent entropy stream
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

/// Every generated transaction of `era` over a fixed seed range. The entropy is 16 KiB, the
/// `max_len` the workflow gives this target: with less, `Gen` runs dry and draws zeros, which
/// collapses every late field (witnesses, certificates) to one shape.
fn txs(era: Era, seeds: u64) -> impl Iterator<Item = Transaction> {
    (0..seeds).map(move |seed| {
        let data = seed_bytes(seed, 16384);
        Gen::new(&data).transaction(era)
    })
}

fn outputs(tx: &Transaction) -> impl Iterator<Item = &TransactionOutput> {
    tx.body
        .outputs
        .iter()
        .chain(tx.body.collateral_return.iter())
}

/// A crash input through the target's own prologue must come back `Ok` for the named era.
fn assert_target_accepts(data: &[u8], era: Era) {
    match check_structured_tx(data) {
        Ok(got) => assert_eq!(got, era, "the input selects the wrong era"),
        Err(message) => panic!("{message}"),
    }
}

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("fixtures/structured_tx_encode/", $name)) as &[u8]
    };
}

// ── C1: a reward address is not a transaction output address ────────────────────────────────────
// `data Addr = Addr Network (Credential Payment) StakeReference | AddrBootstrap BootstrapAddress`
// (`Cardano/Ledger/Address.hs` L167-169); `decodeAddrStateLenientT` (L655-663) refuses the reward
// header bits in every era.

#[test]
fn c1_crash_input_through_the_target_prologue() {
    assert_target_accepts(
        fixture!("crash-c1-shelley-reward-address-output"),
        Era::Shelley,
    );
}

/// Judges the addresses of at least `MIN_SEEDS` transactions, and goes on until every form was
/// seen. The rarest ones (a pointer in at most five bytes, then a pointer address of one network
/// and credential kind) are in 3 to 5 % of the transactions up to Conway, but in 0.2 to 0.3 % of
/// Dijkstra's: its sub-transactions are drawn first, and what is left of the entropy seldom
/// reaches many outputs. (Counted over 20,000 seeds an era.) 600 seeds miss a form of 0.25 % more
/// than one time in five; `MAX_SEEDS` miss one of 0.2 % with a probability of 1e-17, so a form
/// that is missing there is one the generator no longer makes.
#[test]
fn c1_every_valid_output_address_form_in_every_era_and_no_reward() {
    const MIN_SEEDS: usize = 600;
    const MAX_SEEDS: u64 = 20_000;
    for (era, _) in ENCODABLE_ERAS {
        // (kind, network, payment credential is a script)
        let mut seen: BTreeSet<(&'static str, bool, bool)> = BTreeSet::new();
        // (the type is a redeem address, it names a network magic)
        let mut byron: BTreeSet<(bool, bool)> = BTreeSet::new();
        let mut pointer_bytes: BTreeSet<usize> = BTreeSet::new();
        // The shortest pointer is three bytes (1 + 1 + 1), the longest eleven (5 + 3 + 3).
        let short = |bytes: &BTreeSet<usize>| bytes.iter().any(|n| *n <= 5);
        let long = |bytes: &BTreeSet<usize>| bytes.iter().any(|n| *n >= 7);
        for (done, tx) in txs(era, MAX_SEEDS).enumerate() {
            if done >= MIN_SEEDS
                && seen.len() == 12
                && byron.len() == 4
                && short(&pointer_bytes)
                && long(&pointer_bytes)
            {
                break;
            }
            for out in outputs(&tx) {
                match &out.address {
                    Address::Base(a) => {
                        seen.insert((
                            "base",
                            a.network == NetworkId::Mainnet,
                            matches!(a.payment, Credential::Script(_)),
                        ));
                    }
                    Address::Enterprise(a) => {
                        seen.insert((
                            "enterprise",
                            a.network == NetworkId::Mainnet,
                            matches!(a.payment, Credential::Script(_)),
                        ));
                    }
                    // `StakeRefPtr`: a `Word32` slot and two `Word16` indices, never wider.
                    Address::Pointer(a) => {
                        assert!(a.pointer.slot <= u64::from(u32::MAX), "{era:?}: {a:?}");
                        assert!(a.pointer.tx_index <= u64::from(u16::MAX), "{era:?}: {a:?}");
                        assert!(
                            a.pointer.cert_index <= u64::from(u16::MAX),
                            "{era:?}: {a:?}"
                        );
                        // header, 28-byte credential, then the three variable-length numbers
                        pointer_bytes.insert(out.address.to_bytes().len() - 29);
                        seen.insert((
                            "pointer",
                            a.network == NetworkId::Mainnet,
                            matches!(a.payment, Credential::Script(_)),
                        ));
                    }
                    // `AddrBootstrap`: the bytes are an address cardano-ledger decodes.
                    Address::Byron(a) => {
                        let payload = a
                            .decode()
                            .unwrap_or_else(|| panic!("{era:?}: not a Byron address: {a:?}"));
                        byron.insert((a.is_redeem(), payload.network_magic() != Some(None)));
                    }
                    other => panic!("{era:?}: output address {other:?} is not an Addr"),
                }
            }
        }
        assert_eq!(
            seen.len(),
            12,
            "{era:?}: output address forms reached: {seen:?}"
        );
        assert_eq!(byron.len(), 4, "{era:?}: Byron address forms: {byron:?}");
        assert!(
            short(&pointer_bytes),
            "{era:?}: no short pointer: {pointer_bytes:?}"
        );
        assert!(
            long(&pointer_bytes),
            "{era:?}: no long pointer: {pointer_bytes:?}"
        );
    }
}

// ── C2: a script_ref carries only the languages the era's `mkPlutusScript` accepts ──────────────
// Babbage `eraMaxLanguage = PlutusV2` (`Babbage/Scripts.hs` L58-68), Conway `PlutusV3`
// (`Conway/Scripts.hs` L91-104), Dijkstra adds V4; native scripts in all of them.

fn script_ref_languages(era: Era) -> BTreeSet<&'static str> {
    let mut seen = BTreeSet::new();
    for tx in txs(era, 600) {
        for out in outputs(&tx) {
            if let Some(r) = &out.script_ref {
                seen.insert(match r {
                    ScriptRef::NativeScript { .. } => "native",
                    ScriptRef::PlutusV1(_) => "v1",
                    ScriptRef::PlutusV2(_) => "v2",
                    ScriptRef::PlutusV3(_) => "v3",
                    ScriptRef::PlutusV4(_) => "v4",
                });
            }
        }
    }
    seen
}

#[test]
fn c2_crash_inputs_through_the_target_prologue() {
    assert_target_accepts(
        fixture!("crash-c2-babbage-script-ref-plutusv3"),
        Era::Babbage,
    );
    assert_target_accepts(fixture!("crash-c2-conway-script-ref-plutusv4"), Era::Conway);
}

#[test]
fn c2_every_language_the_era_allows_including_its_max_and_none_above() {
    let set = |xs: &[&'static str]| xs.iter().copied().collect::<BTreeSet<_>>();
    assert_eq!(
        script_ref_languages(Era::Babbage),
        set(&["native", "v1", "v2"])
    );
    assert_eq!(
        script_ref_languages(Era::Conway),
        set(&["native", "v1", "v2", "v3"])
    );
    assert_eq!(
        script_ref_languages(Era::Dijkstra),
        set(&["native", "v1", "v2", "v3", "v4"])
    );
}

// ── C3: a Shelley transaction body always has a ttl ─────────────────────────────────────────────
// `stbrTtl :: !SlotNo`, `Key 3 (To ttl)` unconditional (`Shelley/TxBody.hs` L212-217). Allegra
// on make it a `ValidityInterval` bound, optional.

#[test]
fn c3_crash_input_through_the_target_prologue() {
    assert_target_accepts(fixture!("crash-c3-shelley-no-ttl"), Era::Shelley);
}

#[test]
fn c3_shelley_always_has_a_ttl_and_later_eras_still_draw_both() {
    assert!(txs(Era::Shelley, 300).all(|tx| tx.body.ttl.is_some()));
    for era in [
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
        Era::Conway,
    ] {
        let some = txs(era, 300).filter(|tx| tx.body.ttl.is_some()).count();
        assert!(
            some > 0 && some < 300,
            "{era:?}: ttl must be drawn both present and absent, present in {some}/300"
        );
    }
}

// ── C4: key and signature are fixed-size; the chain code is fixed from decoder version 12 ───────
// `VKey` wraps an `Ed25519DSIGN` verification key (32 bytes), `SignedDSIGN` is 64 bytes
// (`Keys/Internal.hs` L58). A bootstrap `chain_code` must be 32 bytes only when the decoder
// version is at least 12 (`Keys/Bootstrap.hs` L79-86, `whenDecoderVersionAtLeast (natVersion
// @12)`), so before Dijkstra any length is valid; the Byron `attributes` is always variable.

#[test]
fn c4_crash_input_through_the_target_prologue() {
    assert_target_accepts(fixture!("crash-c4-mary-empty-vkey"), Era::Mary);
}

#[test]
fn c4_witness_sizes_are_fixed_where_haskell_fixes_them_and_variable_elsewhere() {
    let mut attribute_lengths = BTreeSet::new();
    let (mut vkeys, mut boots) = (0usize, 0usize);
    for (era, _) in ENCODABLE_ERAS {
        let mut chain_code_lengths = BTreeSet::new();
        for tx in txs(era, 1500) {
            for w in &tx.witness_set.vkey_witnesses {
                vkeys += 1;
                assert_eq!(w.vkey.len(), 32, "{era:?}: vkey");
                assert_eq!(w.signature.len(), 64, "{era:?}: vkey signature");
            }
            for b in &tx.witness_set.bootstrap_witnesses {
                boots += 1;
                assert_eq!(b.vkey.len(), 32, "{era:?}: bootstrap vkey");
                assert_eq!(b.signature.len(), 64, "{era:?}: bootstrap signature");
                chain_code_lengths.insert(b.chain_code.len());
                attribute_lengths.insert(b.attributes.len());
            }
        }
        if era >= Era::Dijkstra {
            assert_eq!(
                chain_code_lengths,
                BTreeSet::from([32]),
                "{era:?}: chain code"
            );
        } else {
            assert!(
                chain_code_lengths.len() > 1,
                "{era:?}: chain codes must stay variable-length below decoder version 12: \
                 {chain_code_lengths:?}"
            );
            // No size is checked below version 12, so both sides of 32 must be drawn.
            assert!(
                chain_code_lengths.iter().any(|len| *len < 32)
                    && chain_code_lengths.contains(&32)
                    && chain_code_lengths.iter().any(|len| *len > 32),
                "{era:?}: chain codes shorter than, of and longer than 32 bytes must be drawn: \
                 {chain_code_lengths:?}"
            );
        }
    }
    assert!(
        vkeys > 100 && boots > 50,
        "vkeys {vkeys}, bootstrap {boots}"
    );
    assert!(
        attribute_lengths.len() > 3,
        "Byron attributes must stay variable-length: {attribute_lengths:?}"
    );
}

#[test]
fn c4_pre_dijkstra_variable_chain_code_round_trips() {
    // 0-, 5-, 33- and 48-byte chain codes decode and re-encode unchanged in Shelley..Conway.
    use dugite_primitives::transaction::BootstrapWitness;
    use dugite_serialization::{decode_transaction, encode_transaction};
    for (era, era_id) in ENCODABLE_ERAS
        .into_iter()
        .filter(|(e, _)| *e < Era::Dijkstra)
    {
        for chain_code in [vec![], vec![7u8; 5], vec![7u8; 33], vec![7u8; 48]] {
            let mut tx = Gen::new(&seed_bytes(1, 4096)).transaction(era);
            tx.witness_set.bootstrap_witnesses = vec![BootstrapWitness {
                vkey: vec![1; 32],
                signature: vec![2; 64],
                chain_code: chain_code.clone(),
                attributes: vec![],
            }];
            let decoded = decode_transaction(era_id, &encode_transaction(&tx))
                .unwrap_or_else(|e| panic!("{era:?} chain code {chain_code:?}: {e}"));
            assert_eq!(
                decoded.witness_set.bootstrap_witnesses[0].chain_code,
                chain_code
            );
        }
    }
}

// ── C5: `account_balance_intervals` is a Map ────────────────────────────────────────────────────
// `Map.Map AccountAddress (AccountBalanceInterval era)` (`Dijkstra/Scripts.hs` L715-719): unique
// keys held as raw account-address bytes; dugite writes them in ledger order, script credentials first.

fn is_ledger_ordered(keys: &[&Credential]) -> bool {
    let rank = |c: &Credential| match c {
        Credential::Script(h) => (0u8, h.as_ref().to_vec()),
        Credential::VerificationKey(h) => (1u8, h.as_ref().to_vec()),
    };
    keys.windows(2).all(|w| rank(w[0]) < rank(w[1]))
}

#[test]
fn c5_crash_input_through_the_target_prologue() {
    assert_target_accepts(
        fixture!("crash-c5-dijkstra-balance-interval-order"),
        Era::Dijkstra,
    );
}

#[test]
fn c5_intervals_are_keyed_by_account_address_and_still_cover_every_shape() {
    let mut shapes = BTreeSet::new();
    let mut kinds = BTreeSet::new();
    let mut multi = 0;
    for tx in txs(Era::Dijkstra, 400) {
        let mut lists = vec![&tx.body.account_balance_intervals];
        lists.extend(
            tx.body
                .sub_transactions
                .iter()
                .map(|s| &s.account_balance_intervals),
        );
        for list in lists {
            multi += usize::from(list.len() > 1);
            let keys: Vec<&Vec<u8>> = list.iter().map(|(a, _)| a).collect();
            assert!(
                keys.windows(2).all(|w| {
                    dugite_primitives::redeemer_order::cmp_reward_account_ledger(w[0], w[1])
                        == std::cmp::Ordering::Less
                }),
                "intervals not unique/ordered: {keys:?}"
            );
            for (c, i) in list.iter() {
                // Bit 4 of the account header marks a script credential.
                kinds.insert(c[0] & 0x10 != 0);
                shapes.insert((i.lower.is_some(), i.upper.is_some()));
            }
        }
    }
    assert_eq!(kinds.len(), 2, "both credential kinds must be reached");
    assert_eq!(
        shapes.len(),
        3,
        "lower-only, upper-only and both: {shapes:?}"
    );
    assert!(
        multi > 20,
        "multi-entry interval maps reached {multi} times"
    );
}

// ── C6: a MIR credential map has unique keys ────────────────────────────────────────────────────
// `StakeAddressesMIR !(Map (Credential Staking) DeltaCoin)` (`Shelley/TxCert.hs` L359-361).

#[test]
fn c6_crash_input_through_the_target_prologue() {
    assert_target_accepts(
        fixture!("crash-c6-babbage-mir-duplicate-credentials"),
        Era::Babbage,
    );
}

#[test]
fn c6_mir_targets_are_unique_and_still_cover_both_pots_and_both_targets() {
    let mut pots = BTreeSet::new();
    let mut shapes = BTreeSet::new();
    let mut multi = 0;
    for era in [
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
    ] {
        for tx in txs(era, 400) {
            for cert in &tx.body.certificates {
                if let Certificate::MoveInstantaneousRewards { source, target } = cert {
                    pots.insert(matches!(source, MIRSource::Reserves));
                    match target {
                        MIRTarget::StakeCredentials(m) => {
                            let keys: Vec<&Credential> = m.iter().map(|(c, _)| c).collect();
                            let unique: BTreeSet<_> = keys.iter().collect();
                            assert_eq!(unique.len(), keys.len(), "duplicate MIR credentials");
                            multi += usize::from(m.len() > 1);
                            shapes.insert("credentials");
                        }
                        MIRTarget::OtherAccountingPot(_) => {
                            shapes.insert("pot");
                        }
                    }
                }
            }
        }
    }
    assert_eq!(pots.len(), 2);
    assert_eq!(shapes.len(), 2);
    assert!(multi > 20, "multi-credential MIRs reached {multi} times");
}

// ── C7: UnitInterval fields stay within [0, 1] ──────────────────────────────────────────────────
// `spsMargin`/`sppMargin :: !UnitInterval` (`State/StakePool.hs` L170, L467), the committee
// threshold of `UpdateCommittee`, rho/tau/d and every voting threshold; `UnitInterval` has bounds
// `0 % 1 .. 1 % 1` (`BaseTypes.hs` L544-561).

fn in_unit(r: &Rational) -> bool {
    r.denominator != 0 && r.numerator <= r.denominator
}

#[test]
fn c7_crash_input_through_the_target_prologue() {
    // the generator stream that drew a pool margin of u64::MAX/1
    assert_target_accepts(
        fixture!("crash-c7-conway-pool-margin-above-one"),
        Era::Conway,
    );
}

#[test]
fn c7_pool_margin_stays_in_the_unit_interval_and_hits_both_edges() {
    use std::collections::BTreeSet;
    let mut seen = BTreeSet::new();
    for tx in txs(Era::Conway, 600) {
        for cert in &tx.body.certificates {
            if let Certificate::PoolRegistration(p) = cert {
                assert!(in_unit(&p.margin), "margin {:?} above 1", p.margin);
                seen.insert((
                    p.margin.numerator == 0,
                    p.margin.numerator == p.margin.denominator,
                ));
            }
        }
    }
    assert!(
        seen.contains(&(true, false)),
        "margin 0 must be reached: {seen:?}"
    );
    assert!(
        seen.contains(&(false, true)),
        "margin 1 must be reached: {seen:?}"
    );
    assert!(
        seen.contains(&(false, false)),
        "interior margins must be reached: {seen:?}"
    );
}

#[test]
fn c7_committee_threshold_stays_in_the_unit_interval() {
    use dugite_primitives::transaction::GovAction;
    let mut reached = 0;
    for era in [Era::Conway, Era::Dijkstra] {
        for tx in txs(era, 600) {
            for p in &tx.body.proposal_procedures {
                if let GovAction::UpdateCommittee { threshold, .. } = &p.gov_action {
                    reached += 1;
                    assert!(
                        in_unit(threshold),
                        "committee threshold {threshold:?} above 1"
                    );
                }
            }
        }
    }
    assert!(
        reached > 20,
        "UpdateCommittee proposals reached {reached} times"
    );
}

// ── C8 (found while fixing C1-C7): metadata leaves are at most 64 bytes from Allegra ────────────
// `text .size (0..64)` and `bytes .size (0..64)` (`Cardano/Ledger/Metadata.hs` L153, L168-179) are
// checked only when `dv > natVersion @2` (L157), so from Allegra on and not in Shelley. The
// generator lossily decoded 64 random bytes, which can be 192 bytes of text.

#[test]
fn c8_metadata_leaves_are_bounded_from_allegra_and_unbounded_in_shelley() {
    use dugite_primitives::transaction::TransactionMetadatum;
    #[derive(Default)]
    struct Seen {
        longest_text: usize,
        longest_bytes: usize,
        text_64: bool,
        bytes_64: bool,
        multibyte: bool,
    }
    fn walk(m: &TransactionMetadatum, seen: &mut Seen) {
        match m {
            TransactionMetadatum::Text(t) => {
                seen.longest_text = seen.longest_text.max(t.len());
                seen.text_64 |= t.len() == 64;
                seen.multibyte |= t.len() > t.chars().count();
            }
            TransactionMetadatum::Bytes(b) => {
                seen.longest_bytes = seen.longest_bytes.max(b.len());
                seen.bytes_64 |= b.len() == 64;
            }
            TransactionMetadatum::List(l) => l.iter().for_each(|x| walk(x, seen)),
            TransactionMetadatum::Map(kv) => kv.iter().for_each(|(k, v)| {
                walk(k, seen);
                walk(v, seen);
            }),
            _ => {}
        }
    }
    for (era, _) in ENCODABLE_ERAS {
        let mut seen = Seen::default();
        for tx in txs(era, 600) {
            if let Some(a) = &tx.auxiliary_data {
                a.metadata.values().for_each(|m| walk(m, &mut seen));
            }
        }
        if era == Era::Shelley {
            assert!(
                seen.longest_text > 64,
                "Shelley texts over 64 bytes must be drawn"
            );
            assert!(
                seen.longest_bytes > 64,
                "Shelley byte strings over 64 must be drawn"
            );
        } else {
            assert!(
                seen.longest_text <= 64,
                "{era:?}: text of {} bytes",
                seen.longest_text
            );
            assert!(
                seen.longest_bytes <= 64,
                "{era:?}: bytes of {}",
                seen.longest_bytes
            );
            // Dijkstra's late fields often run the entropy dry (a known generator limit), so the
            // reach assertions cover Allegra to Conway; the bound above covers every era.
            if era < Era::Dijkstra {
                assert!(
                    seen.text_64,
                    "{era:?}: a text of exactly 64 bytes must be drawn"
                );
                assert!(
                    seen.bytes_64,
                    "{era:?}: a byte string of exactly 64 must be drawn"
                );
                assert!(
                    seen.multibyte,
                    "{era:?}: multi-byte UTF-8 text must be drawn"
                );
            }
        }
    }
}

#[test]
fn c8_crash_input_through_the_target_prologue() {
    assert_target_accepts(
        fixture!("crash-c8-metadata-text-over-64-bytes"),
        Era::Allegra,
    );
}

// ── C10 (found by the second fork run): bootstrap witnesses are keyed without the signature ─────
// `instance Ord BootstrapWitness where compare = comparing bootstrapWitKeyHash`
// (`Keys/Bootstrap.hs` L115-116): vkey, chain code and attributes identify the element, so a set
// cannot hold two that differ only in signature. With fixed-size fields (C4) the generator, on a
// low-entropy input, drew exactly that.

#[test]
fn c10_crash_inputs_through_the_target_prologue() {
    for data in [
        fixture!("crash-c10-dijkstra-duplicate-bootstrap-witness"),
        fixture!("crash-c10-babbage-bootstrap-witness-not-idempotent"),
        fixture!("crash-c10-babbage-bootstrap-key-hash-concatenation"),
    ] {
        match check_structured_tx(data) {
            Ok(_) => {}
            Err(message) => panic!("{message}"),
        }
    }
}

#[test]
fn c10_the_set_rule_ignores_the_signature() {
    use dugite_primitives::transaction::BootstrapWitness;
    let w = |sig: u8, cc: u8| BootstrapWitness {
        vkey: vec![1; 32],
        signature: vec![sig; 64],
        chain_code: vec![cc; 32],
        attributes: vec![3],
    };
    // same key hash, different signature: one element
    assert_eq!(
        dugite_fuzz::unique_bootstrap_witnesses(vec![w(1, 9), w(2, 9)]).len(),
        1
    );
    // different chain code: two elements
    assert_eq!(
        dugite_fuzz::unique_bootstrap_witnesses(vec![w(1, 9), w(1, 8)]).len(),
        2
    ); // `bootstrapWitKeyHash` hashes `chain code ++ attributes`: below decoder version 12 the
       // boundary can move without changing the key (`Keys/Bootstrap.hs` L158-190)
    let shifted = |cc: &[u8], attrs: &[u8]| BootstrapWitness {
        vkey: vec![1; 32],
        signature: vec![0; 64],
        chain_code: cc.to_vec(),
        attributes: attrs.to_vec(),
    };
    assert_eq!(
        dugite_fuzz::unique_bootstrap_witnesses(vec![shifted(b"ab", b"c"), shifted(b"a", b"bc")])
            .len(),
        1
    );
}

#[test]
fn c10_generated_bootstrap_witnesses_are_unique_by_key_and_still_reach_several_per_set() {
    let mut multi = 0;
    for (era, _) in ENCODABLE_ERAS {
        // low-entropy inputs are where the duplicates came from: truncate the entropy as well
        for len in [64usize, 256, 1024, 16384] {
            for seed in 0..150u64 {
                let data = seed_bytes(seed, len);
                let tx = Gen::new(&data).transaction(era);
                let witnesses = &tx.witness_set.bootstrap_witnesses;
                // `Ord BootstrapWitness` keys on (vkey, chain code, attributes), not the signature
                let keys: BTreeSet<_> = witnesses
                    .iter()
                    .map(|b| (b.vkey.clone(), dugite_fuzz::bootstrap_key_tail(b)))
                    .collect();
                assert_eq!(
                    keys.len(),
                    witnesses.len(),
                    "{era:?}: two bootstrap witnesses share a key hash"
                );
                multi += usize::from(witnesses.len() > 1);
            }
        }
    }
    assert!(
        multi > 10,
        "multi-witness bootstrap sets reached {multi} times"
    );
}

// ── C9 (found by the post-fix fork run): UpdateCommittee `members_to_remove` is a Set ───────────
// `!(Set (Credential ColdCommitteeRole))` (`Conway/Governance/Procedures.hs` L896-901): no order,
// no duplicates; the codec writes and returns ledger order (script credentials first).

#[test]
fn c9_crash_input_through_the_target_prologue() {
    // 98 of the 98 artifacts of the first post-fix fork run were this one field.
    match check_structured_tx(fixture!(
        "crash-c9-update-committee-members-to-remove-order"
    )) {
        Ok(_) => {}
        Err(message) => panic!("{message}"),
    }
}

#[test]
fn c9_members_to_remove_are_a_ledger_ordered_set_and_still_cover_both_kinds() {
    use dugite_primitives::transaction::GovAction;
    let (mut kinds, mut multi) = (BTreeSet::new(), 0);
    for era in [Era::Conway, Era::Dijkstra] {
        for tx in txs(era, 600) {
            for p in &tx.body.proposal_procedures {
                if let GovAction::UpdateCommittee {
                    members_to_remove, ..
                } = &p.gov_action
                {
                    let keys: Vec<&Credential> = members_to_remove.iter().collect();
                    assert!(
                        is_ledger_ordered(&keys),
                        "not a ledger-ordered set: {keys:?}"
                    );
                    multi += usize::from(keys.len() > 1);
                    kinds.extend(keys.iter().map(|c| matches!(c, Credential::Script(_))));
                }
            }
        }
    }
    assert_eq!(kinds.len(), 2);
    assert!(multi > 10, "multi-member removals reached {multi} times");
}
