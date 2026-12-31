//! The node's KES key moves with the wall clock: at every leadership check it is brought to
//! the current period, and it is erased when its certificate has expired (`HotKey.evolve`,
//! ouroboros-consensus 5.5.0.0 `Protocol/Ledger/HotKey.hs`).

use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;

const PERIOD: u64 = 30;
const EVOLUTIONS: u64 = 3;

async fn held_period(h: &Harness) -> Option<u32> {
    let session = h.node.forging.begin().await.expect("forging is enabled");
    session.credentials().kes_skey.period()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_follows_the_period_and_is_erased_at_its_end() {
    let mut h = Harness::new_with_genesis(10, 40, Default::default(), |genesis| {
        let edits = [
            ("slotsPerKESPeriod", 129_600, PERIOD),
            ("maxKESEvolutions", 62, EVOLUTIONS),
        ];
        edits.iter().fold(genesis, |genesis, (name, from, to)| {
            let (from, to) = (format!("\"{name}\": {from}"), format!("\"{name}\": {to}"));
            assert!(genesis.contains(&from));
            genesis.replace(&from, &to)
        })
    })
    .await;
    let (tip, _) = h.bootstrap(Era::Conway, 10).await;
    assert!(tip < PERIOD, "the first block is in period 0");
    h.enable_forging().await;

    let mut forged_in = [0; EVOLUTIONS as usize];
    for slot in tip + 1..EVOLUTIONS * PERIOD {
        let before = h.ledger_tip_point().await;
        h.node.try_forge_block_at(SlotNo(slot)).await;
        let period = (slot / PERIOD) as u32;
        // Looking ahead leaves the key where it is.
        let forging = h.node.forging.clone();
        let session = forging.begin().await.expect("forging is enabled");
        let forger = h.node.forger();
        forger.prepare(&session, SlotNo(slot + 1), &|| false).await;
        drop(session);
        // Elected or not.
        assert_eq!(held_period(&h).await, Some(period), "slot {slot}");
        let now = h.ledger_tip_point().await;
        if now == before {
            continue;
        }
        forged_in[period as usize] += 1;
        let db = h.node.chain_db.read().await;
        let cbor = db.get_block(now.hash().unwrap()).unwrap().expect("stored");
        drop(db);
        let header = h.decode(&cbor).unwrap().header;
        dugite_crypto::kes::kes_verify_bytes(
            header.operational_cert.hot_vkey[..].try_into().unwrap(),
            period,
            &header.kes_signature,
            &dugite_serialization::encode_header_body_for_kes(&header),
        )
        .expect("signed for the period of its slot");
    }
    assert!(forged_in.iter().all(|n| *n > 0), "{forged_in:?}");

    let tip = h.ledger_tip_point().await;
    for slot in EVOLUTIONS * PERIOD..EVOLUTIONS * PERIOD + 9 {
        h.node.try_forge_block_at(SlotNo(slot)).await;
        assert_eq!(held_period(&h).await, None, "slot {slot}");
    }
    assert_eq!(
        h.ledger_tip_point().await,
        tip,
        "nothing is forged after it"
    );
}
