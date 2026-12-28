//! The parameters Dijkstra adds, against bytes cardano-node 12.0.1 and cardano-cli 12.0.0.0 wrote.
//!
//! - The updates are the `PParamsUpdate DijkstraEra` inside the proposals `cardano-cli dijkstra
//!   governance action create-protocol-parameters-update` built, every key with a value of its own.
//! - `fixtures/preview_dijkstra_fork/` holds `PParams` cut from the ledger states cardano-node
//!   12.0.1 stored on preview around the fork: slot 131759954, the last Conway block, and slot
//!   131760020, the first Dijkstra block.

use dugite_primitives::dijkstra_params::{DijkstraParamUpdate, DIJKSTRA_PARAM_COUNT};
use dugite_primitives::genesis::DijkstraGenesis;
use dugite_primitives::transaction::{ExUnits, ProtocolParamUpdate, Rational};
use dugite_primitives::Era;
use dugite_serialization::decode::ppu_from_cbor;
use dugite_serialization::encode::{encode_dijkstra_pparams_tail, encode_protocol_param_update};
use dugite_serialization::haskell_snapshot::pparams::decode_pparams;

const CLI_ALL_KEYS: &str = "b718221a000f426218231a00030d6318241964241825d81e821825181f1826d81e821826031827d81e8201182718281904101829190fc9182a191b82182b190283182cd81e82182b182c182d199c6d182e1a0003f7ce182f821901d6182f18301a00061ab0183118311832d81e82011832183318331834190354183518351836d81e820118361837183718381838";
const CLI_UNSET: &str = "a21826f61835f6";

const CUR_1525: &[u8] = include_bytes!("fixtures/preview_dijkstra_fork/epoch1525-cur-pparams.cbor");
const CUR_1524: &[u8] = include_bytes!("fixtures/preview_dijkstra_fork/epoch1524-cur-pparams.cbor");

fn rat(numerator: u64, denominator: u64) -> Option<Rational> {
    Some(Rational {
        numerator,
        denominator,
    })
}

fn update(dijkstra: DijkstraParamUpdate) -> ProtocolParamUpdate {
    ProtocolParamUpdate {
        dijkstra,
        ..Default::default()
    }
}

/// The values given to cardano-cli.
fn cli_all_keys() -> ProtocolParamUpdate {
    update(DijkstraParamUpdate {
        max_ref_script_size_per_block: Some(1_000_034),
        max_ref_script_size_per_tx: Some(200_035),
        ref_script_cost_stride: std::num::NonZeroU32::new(25_636),
        ref_script_cost_multiplier: rat(37, 31),
        max_pledge_leverage: Some(rat(38, 3)),
        min_pool_margin: rat(1, 39),
        leios_announcement_period_length: Some(1_040),
        leios_vote_period_length: Some(4_041),
        leios_diffusion_period_length: Some(7_042),
        leios_committee_size: Some(643),
        leios_quorum_stake_threshold: rat(43, 44),
        max_endorser_block_references_size: Some(40_045),
        max_endorser_block_txs_size: Some(260_046),
        max_endorser_block_ex_units: Some(ExUnits {
            mem: 470,
            steps: 47,
        }),
        max_ref_script_size_per_endorser_block: Some(400_048),
        peras_min_candidate_block_age: Some(49),
        peras_healing_factor: rat(1, 50),
        peras_cert_boost: Some(51),
        peras_target_committee_size: Some(852),
        peras_bootstrap_round: Some(Some(53)),
        peras_quorum_threshold_safety_margin: rat(1, 54),
        ref_inputs_cost_per_multi_asset_byte: Some(55),
        ref_inputs_cost_per_datum_byte: Some(56),
    })
}

#[test]
fn every_update_key_is_read_and_written_as_cardano_cli_writes_it() {
    let bytes = hex::decode(CLI_ALL_KEYS).unwrap();
    assert_eq!(cli_all_keys().dijkstra.len(), DIJKSTRA_PARAM_COUNT);
    assert_eq!(
        ppu_from_cbor(&bytes, Era::Dijkstra).unwrap(),
        cli_all_keys()
    );
    assert_eq!(
        hex::encode(encode_protocol_param_update(&cli_all_keys())),
        CLI_ALL_KEYS
    );
    ppu_from_cbor(&bytes, Era::Conway).expect_err("Conway has none of these keys");
}

#[test]
fn the_two_parameters_that_can_be_unset_are_null_in_an_update() {
    let unset = update(DijkstraParamUpdate {
        max_pledge_leverage: Some(None),
        peras_bootstrap_round: Some(None),
        ..Default::default()
    });
    let bytes = hex::decode(CLI_UNSET).unwrap();
    assert_eq!(ppu_from_cbor(&bytes, Era::Dijkstra).unwrap(), unset);
    assert_eq!(hex::encode(encode_protocol_param_update(&unset)), CLI_UNSET);
}

/// A value the type of its parameter does not hold is refused: too wide, zero where it must not
/// be, out of the interval, `null` where the parameter cannot be unset, another CBOR type.
#[test]
fn a_value_outside_its_type_is_refused() {
    fn ratio(n: u8, d: u8) -> Vec<u8> {
        vec![0xd8, 0x1e, 0x82, n, d]
    }
    let read = |key: u8, value: &[u8]| {
        let mut bytes = vec![0xa1, 0x18, key];
        bytes.extend_from_slice(value);
        ppu_from_cbor(&bytes, Era::Dijkstra)
    };
    let max16: &[u8] = &[0x19, 0xff, 0xff];
    let over16: &[u8] = &[0x1a, 0, 1, 0, 0];
    let max32: &[u8] = &[0x1a, 0xff, 0xff, 0xff, 0xff];
    let over32: &[u8] = &[0x1b, 0, 0, 0, 1, 0, 0, 0, 0];
    for key in [34, 35, 36, 40, 41, 42, 45, 46, 48, 49, 53] {
        read(key, max32).unwrap_or_else(|e| panic!("key {key}: {e}"));
        read(key, over32).expect_err(&format!("key {key} above Word32"));
    }
    for key in [43, 51, 52] {
        read(key, max16).unwrap_or_else(|e| panic!("key {key}: {e}"));
        read(key, over16).expect_err(&format!("key {key} above Word16"));
    }
    read(36, &[0]).expect_err("refScriptCostStride is a NonZero");
    for key in [37, 50] {
        read(key, &ratio(1, 23)).unwrap_or_else(|e| panic!("key {key}: {e}"));
        read(key, &ratio(0, 1)).expect_err(&format!("key {key} is a PositiveInterval"));
    }
    for key in [39, 44, 54] {
        read(key, &ratio(0, 1)).unwrap_or_else(|e| panic!("key {key}: {e}"));
        read(key, &ratio(1, 1)).unwrap_or_else(|e| panic!("key {key}: {e}"));
        read(key, &ratio(2, 1)).expect_err(&format!("key {key} is a UnitInterval"));
    }
    read(38, &ratio(0, 1)).expect("the wire holds any NonNegativeInterval");
    read(38, &ratio(1, 0)).expect_err("a zero denominator");
    for key in 34..=56 {
        if ![38, 53].contains(&key) {
            read(key, &[0xf6]).expect_err(&format!("key {key} cannot be null"));
        }
        read(key, &[0x20]).expect_err(&format!("key {key}: a negative number"));
        read(key, &[0x60]).expect_err(&format!("key {key}: a text"));
        read(key, &[]).expect_err(&format!("key {key}: the end of the input"));
    }
}

#[test]
fn the_pparams_of_the_first_dijkstra_block_are_read_and_written_byte_for_byte() {
    let (params, consumed) = decode_pparams(CUR_1525).unwrap();
    assert_eq!(consumed, CUR_1525.len());
    let dijkstra = params.dijkstra.expect("a Dijkstra PParams has them");
    assert_eq!(dijkstra, DijkstraGenesis::shipped_for_tests().pparams);
    assert!(CUR_1525.ends_with(&encode_dijkstra_pparams_tail(&dijkstra)));

    // `perasBootstrapRound` set: a list of one in the array, where an update has the bare number.
    let mut with_round = dijkstra.clone();
    with_round.peras_bootstrap_round = Some(7);
    let tail = encode_dijkstra_pparams_tail(&with_round);
    let unset = encode_dijkstra_pparams_tail(&dijkstra);
    // Behind the empty list stand `d81e820114` (1 % 20) and two zeros.
    let at = unset.len() - 8;
    assert_eq!(unset[at], 0x80);
    let mut expected = unset.clone();
    expected.splice(at..=at, [0x81, 0x07]);
    assert_eq!(tail, expected);
    let mut state = CUR_1525[..CUR_1525.len() - unset.len()].to_vec();
    state.extend(&tail);
    assert_eq!(decode_pparams(&state).unwrap().0.dijkstra, Some(with_round));
}

#[test]
fn a_conway_pparams_has_no_dijkstra_parameters_and_other_lengths_are_refused() {
    let (params, consumed) = decode_pparams(CUR_1524).unwrap();
    assert_eq!(consumed, CUR_1524.len());
    assert_eq!(params.dijkstra, None);

    // The era is the length of the array: 53 or 55 fields are no era's.
    for len in [53, 55] {
        let mut bytes = CUR_1525.to_vec();
        bytes[1] = len;
        let err = decode_pparams(&bytes).unwrap_err().to_string();
        assert!(err.contains(&format!("got array({len})")), "{err}");
    }
    for cut in 0..CUR_1525.len() {
        decode_pparams(&CUR_1525[..cut]).expect_err("a cut array");
    }
}
