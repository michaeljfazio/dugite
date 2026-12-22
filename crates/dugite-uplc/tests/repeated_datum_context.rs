//! Below decoder version 12 a witness set may hold one datum twice. Haskell keeps the datums in a
//! map by hash (`Alonzo/TxWits.hs` L344-357, cardano-ledger 8af7a3a915) and builds `txInfoData`
//! from that map (`transTxWitsDatums`), so a script sees the datum once. Native scripts are not
//! part of the script context at all.

use dugite_primitives::transaction::Transaction;
use dugite_uplc::phase_two::SlotConfig;
use dugite_uplc::populate_v1_v2::{populate_tx_info_v1, populate_tx_info_v2};
use dugite_uplc::populate_v3::populate_tx_info_v3;

/// A Conway transaction with no inputs, and these datums and native scripts as witnesses.
fn tx(datums: &[&[u8]], native_scripts: &[&[u8]]) -> Transaction {
    let set =
        |elements: &[&[u8]]| [&[0x80 | elements.len() as u8], &elements.concat()[..]].concat();
    let bytes = [
        &[0x84, 0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0xa2, 0x01][..],
        &set(native_scripts),
        &[0x04],
        &set(datums),
        &[0xf5, 0xf6],
    ]
    .concat();
    dugite_serialization::decode_transaction(6, &bytes).expect("decodes")
}

#[test]
fn a_repeated_datum_or_native_script_does_not_change_the_script_context() {
    let slots = SlotConfig {
        network_start_unix_seconds: 1_666_656_000,
        slot_zero_offset: 0,
        slot_length_ms: 1_000,
        safe_zone_horizon_slot: None,
    };
    // 0 and 1, and 0 again in two bytes, which has another hash.
    let (zero, one, wide_zero): (&[u8], &[u8], &[u8]) = (&[0x00], &[0x01], &[0x18, 0x00]);
    let script: &[u8] = &[0x82, 0x01, 0x80];
    let once = tx(&[zero, one, wide_zero], &[script]);
    let repeated = tx(&[zero, one, zero, wide_zero, one], &[script, script]);
    assert_eq!(repeated.witness_set.plutus_data.len(), 5, "as written");
    assert_eq!(once.hash, repeated.hash);

    let v1 = populate_tx_info_v1(&once, &[], &slots).expect("V1");
    assert_eq!(v1.data.len(), 3);
    assert_eq!(v1, populate_tx_info_v1(&repeated, &[], &slots).expect("V1"));
    let v2 = populate_tx_info_v2(&once, &[], &slots, 10).expect("V2");
    assert_eq!(v2.data.len(), 3);
    assert_eq!(
        v2,
        populate_tx_info_v2(&repeated, &[], &slots, 10).expect("V2")
    );
    let v3 = populate_tx_info_v3(&once, &[], &slots, 10).expect("V3");
    assert_eq!(v3.datums.len(), 3);
    assert_eq!(
        v3,
        populate_tx_info_v3(&repeated, &[], &slots, 10).expect("V3")
    );
}
