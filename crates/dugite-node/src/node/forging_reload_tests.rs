//! SIGHUP reconsiders block forging, as cardano-node 11.2.4 `updateBlockForging`
//! (`Run.hs` L653-689) does; the rules are quoted in `forging_control`.
//!
//! The credentials are real files. The reload is the node's own: the signal
//! itself against a running `Node::run`, or `ForgingReloader::reload`, the
//! first thing the signal handler calls. The forge is `Node::try_forge_block_at`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_crypto::keys::PaymentSigningKey;
use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::empty_topology_tests::{counted_clock, only_sighup_test, with_hang_guard};
use super::era_tag_tests::{pool_credentials, Harness};
use super::forging_control::{CredentialPaths, ForgingUpdate};
use super::opcert_startup_tests::{cbor_bytes, text_envelope};

const PV: u64 = 10;
const POLL: Duration = Duration::from_millis(5);
/// How long a reload that must be blocked is watched. A slow machine can only
/// make these checks weaker, never fail them.
const SETTLE: Duration = Duration::from_millis(400);

/// The harness pool's credential files, with a certificate numbered `seq` for
/// the KES key generated from `kes_seed`.
fn write_credentials(dir: &Path, seq: u8, kes_seed: u8) -> CredentialPaths {
    assert!(seq < 24, "a one-byte CBOR integer");
    let (creds, _) = pool_credentials();
    let vrf = text_envelope(
        dir,
        "vrf.skey",
        "VrfSigningKey_PraosVRF",
        &cbor_bytes(&creds.vrf_skey),
    );
    let (kes_sk, kes_pk) = dugite_crypto::kes::kes_keygen(&[kes_seed; 32]).expect("kes keygen");
    let kes = text_envelope(
        dir,
        "kes.skey",
        "KesSigningKey_ed25519_kes_2^6",
        &cbor_bytes(&kes_sk),
    );
    let cold = PaymentSigningKey::from_bytes(&[0x11; 32]).expect("the harness cold key");
    assert_eq!(cold.verification_key().to_bytes(), creds.cold_vkey[..]);
    let sigma = cold.sign(&dugite_crypto::ocert::ocert_signable_bytes(
        &kes_pk,
        u64::from(seq),
        0,
    ));
    let mut cbor = vec![0x82, 0x84];
    cbor.extend(cbor_bytes(&kes_pk[..32]));
    cbor.extend([seq, 0x00]);
    cbor.extend(cbor_bytes(&sigma));
    cbor.extend(cbor_bytes(&creds.cold_vkey));
    let opcert = text_envelope(dir, "opcert.cert", "NodeOperationalCertificate", &cbor);
    CredentialPaths {
        vrf,
        kes,
        opcert,
        bls: None,
    }
}

/// A node on a one-block chain, started with credential files: forging, or a
/// standby (`StartAsNonProducingNode`).
async fn node_with_files(standby: bool) -> (Harness, u64, CredentialPaths) {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    let paths = write_credentials(h.dir.path(), 0, 0x33);
    h.node.credential_paths = Some(paths.clone());
    h.node.config.start_as_non_producing_node = standby;
    if standby {
        assert!(!h.node.forging.is_enabled());
    } else {
        h.enable_forging().await;
    }
    (h, tip, paths)
}

fn leader_checks(h: &Harness) -> u64 {
    h.node.metrics.leader_checks_total.load(Ordering::Relaxed)
}

fn is_block_producer(h: &Harness) -> u64 {
    h.node.metrics.is_block_producer.load(Ordering::Relaxed)
}

/// Wait for `done`, whatever the machine's speed.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "never: {what}");
        tokio::time::sleep(POLL).await;
    }
}

/// The operational certificate number of the block at the ledger tip.
async fn tip_certificate(h: &Harness) -> u64 {
    let Point::Specific(_, hash) = h.ledger_tip_point().await else {
        panic!("a block tip");
    };
    let cert = stored(h, &hash).await.header.operational_cert;
    cert.sequence_number
}

fn hide(path: &Path) -> PathBuf {
    let hidden = path.with_extension("away");
    std::fs::rename(path, &hidden).expect("move the credential file away");
    hidden
}

/// The first slot from `from` on that the harness pool leads.
pub(super) async fn leader_slot(h: &Harness, from: u64) -> u64 {
    let (creds, _) = pool_credentials();
    let ls = h.node.ledger_state.read().await;
    (from..from + 100)
        .find(|slot| {
            let (pool, total) = ls.pool_distribution_for_slot(*slot, &creds.pool_id);
            crate::forge::check_slot_leadership(
                &creds,
                SlotNo(*slot),
                &ls.epoch_nonce_for_slot(*slot),
                pool,
                total,
                h.node.consensus.active_slot_coeff_rational,
            )
        })
        .expect("the pool leads a slot")
}

async fn stored(h: &Harness, hash: &Hash32) -> Block {
    let cbor = h
        .node
        .chain_db
        .read()
        .await
        .get_block(hash)
        .expect("ChainDB read")
        .expect("the block is stored");
    h.decode(&cbor).expect("the block decodes")
}

/// A missing credential file disables forging, whichever of the three it is;
/// putting it back and reloading enables it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_without_a_credential_file_stops_forging_and_with_it_resumes() {
    let (mut h, tip, paths) = node_with_files(false).await;
    let reloader = h.node.forging_reloader();
    let mut slot = tip + 1;
    for file in [&paths.vrf, &paths.opcert, &paths.kes] {
        let hidden = hide(file);
        assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
        assert!(!h.node.forging.is_enabled());
        assert_eq!(is_block_producer(&h), 0);
        let checks = leader_checks(&h);
        let before = h.ledger_tip_point().await;
        for s in slot..slot + 20 {
            h.node.try_forge_block_at(SlotNo(s)).await;
        }
        assert_eq!(leader_checks(&h), checks, "no leadership check: {file:?}");
        assert_eq!(h.ledger_tip_point().await, before, "no block: {file:?}");

        std::fs::rename(&hidden, file).expect("put the file back");
        assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
        assert_eq!(is_block_producer(&h), 1);
        let (forged, _) = h
            .forge_first_block_in(slot, slot + 25)
            .await
            .expect("forging resumed");
        slot = forged + 1;
    }
}

/// The BLS keys are read again too, and are part of the credentials that a reload replaces. A
/// file that is there but cannot be read counts as a missing one, unlike the other files
/// (cardano-node 12.0.1 `Run.hs` L710-713, `CredentialsReadError`).
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_reads_the_bls_keys_again() {
    let (mut h, _, mut paths) = node_with_files(false).await;
    let write = |seeds: &[u8]| {
        let envelopes = seeds.iter().map(|seed| {
            let secret = dugite_crypto::leios::secret_of_seed(&[*seed; 32]);
            serde_json::json!({
                "type": dugite_crypto::leios::VotingKey::ENVELOPE_TYPE,
                "description": "",
                "cborHex": hex::encode(cbor_bytes(&secret)),
            })
        });
        serde_json::Value::Array(envelopes.collect()).to_string()
    };
    let bls = h.dir.path().join("bls.skey");
    paths.bls = Some(bls.clone());
    h.node.credential_paths = Some(paths);
    let reloader = h.node.forging_reloader();
    let keys = async || {
        h.node
            .forging
            .begin()
            .await
            .map(|s| s.credentials().voting_keys.len())
    };

    assert_eq!(keys().await, Some(0));
    std::fs::write(&bls, write(&[1])).unwrap();
    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
    assert_eq!(keys().await, Some(1));
    std::fs::write(&bls, write(&[1, 2])).unwrap();
    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
    assert_eq!(keys().await, Some(2));

    std::fs::write(&bls, "[").unwrap();
    assert_eq!(reloader.reload().await, ForgingUpdate::Unchanged);
    assert_eq!(keys().await, Some(2));

    let hidden = hide(&bls);
    assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
    assert_eq!(keys().await, None);
    std::fs::create_dir(&bls).unwrap();
    assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
    std::fs::remove_dir(&bls).unwrap();
    std::fs::rename(&hidden, &bls).unwrap();
    assert_eq!(
        reloader.reload().await,
        ForgingUpdate::Unchanged,
        "still malformed"
    );
    assert_eq!(keys().await, None);
}

/// `updateBlockForging` never reads `ncStartAsNonProducingNode`: a SIGHUP is
/// what starts a standby producer.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_starts_a_standby_producer() {
    let (mut h, tip, _paths) = node_with_files(true).await;
    h.node.try_forge_block_at(SlotNo(tip + 1)).await;
    assert_eq!(leader_checks(&h), 0, "a standby checks nothing");
    assert_eq!(
        h.node.forging_reloader().reload().await,
        ForgingUpdate::Enabled
    );
    h.forge_first_block_in(tip + 1, tip + 100)
        .await
        .expect("the standby forges after the reload");
}

/// A SIGHUP that brings the keys to a node in `InitiatorOnly` mode gives the warning of the
/// start, and enables forging all the same; one that finds no keys does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_warns_a_producer_that_no_relay_can_fetch_from() {
    let _alone = super::forge_clock_tests::one_log_test_at_a_time().await;
    let (mut h, _, paths) = node_with_files(true).await;
    h.node.config.diffusion_mode = crate::config::DiffusionMode::InitiatorOnly;
    let hidden = hide(&paths.vrf);
    let (log, _guard) = super::forge_clock_tests::capture_logs();
    let warnings = || {
        log.lines_with("relays cannot fetch the blocks it forges")
            .len()
    };

    let reloader = h.node.forging_reloader();
    assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
    assert_eq!(warnings(), 0);
    std::fs::rename(&hidden, &paths.vrf).expect("put the file back");
    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
    assert_eq!(warnings(), 1);

    h.node.config.diffusion_mode = crate::config::DiffusionMode::InitiatorAndResponder;
    let reloader = h.node.forging_reloader();
    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
    assert_eq!(warnings(), 1, "none in the default mode");
}

/// What a node shares of its peers by default, and the role its topology notices are
/// written for, as the node reads them: both from `has_forging_credentials`.
fn shares_peers_and_role(h: &Harness) -> (bool, bool) {
    let role = h.node.has_forging_credentials;
    let config = super::peer_manager_config(&h.node.config, &h.node.topology, role);
    assert_eq!(
        config.peer_sharing_enabled,
        h.node.config.effective_peer_sharing(role)
    );
    (config.peer_sharing_enabled, role)
}

/// The role is the start's. A standby started with its credential files is a block
/// producer from the start for the peer-sharing default and the topology notices
/// (cardano-node's `hasProtocolFile`, `POM.hs` L949-955 and `TopologyP2P.hs` L143, over
/// the configuration of the start, `Run.hs` L628-629). A SIGHUP that starts it forging,
/// and one that stops it, change neither: it never shares its peers by default.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_that_turns_forging_on_or_off_leaves_the_role_of_the_start() {
    let (mut h, tip, paths) = node_with_files(true).await;
    // `Node::new` sets this for a node that names its credential files, forging or not
    // (`config_envelope_startup_tests`); the harness builds its node without them.
    h.node.has_forging_credentials = true;
    h.node.config.peer_sharing = None;
    let reloader = h.node.forging_reloader();
    assert_eq!(shares_peers_and_role(&h), (false, true), "a standby");

    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
    assert!(h.node.forging.is_enabled());
    assert_eq!(shares_peers_and_role(&h), (false, true), "forging");
    h.forge_first_block_in(tip + 1, tip + 100)
        .await
        .expect("the standby forges after the reload");

    let _hidden = hide(&paths.kes);
    assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
    assert!(!h.node.forging.is_enabled());
    assert_eq!(
        shares_peers_and_role(&h),
        (false, true),
        "a producer that no longer forges is no relay"
    );
}

/// The other direction: a node started without credential files is a relay, and no
/// SIGHUP makes it forge, also when the files are there. `updateBlockForging` reads the
/// files the start's configuration names (`Run.hs` L653-657, `ncProtocolFiles nc`), and
/// this one names none. So no node forges while it shares its peers as a relay does by
/// default.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_does_not_start_a_node_that_named_no_credential_files() {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    let _unnamed = write_credentials(h.dir.path(), 0, 0x33);
    h.node.config.peer_sharing = None;
    assert!(h.node.credential_paths.is_none());
    assert_eq!(shares_peers_and_role(&h), (true, false));

    assert_eq!(
        h.node.forging_reloader().reload().await,
        ForgingUpdate::Disabled
    );
    assert!(!h.node.forging.is_enabled());
    assert_eq!(is_block_producer(&h), 0);
    assert_eq!(shares_peers_and_role(&h), (true, false));
    for slot in tip + 1..tip + 20 {
        h.node.try_forge_block_at(SlotNo(slot)).await;
    }
    assert_eq!(leader_checks(&h), 0, "a relay checks nothing");
}

/// A VRF key file that other users can read refuses the start, but not a reload.
/// cardano-node 11.2.4 calls `checkVRFFilePermissions` once, in `runNode` (`Run.hs`
/// L208-209). A SIGHUP goes through `mkConsensusProtocol` only (`updateBlockForging`),
/// and `readLeaderCredentials` (`Protocol/Shelley.hs` L157-207) looks at no permission.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_accepts_a_vrf_key_that_others_can_read() {
    use std::os::unix::fs::PermissionsExt;
    for standby in [false, true] {
        let (h, _, paths) = node_with_files(standby).await;
        std::fs::set_permissions(&paths.vrf, PermissionsExt::from_mode(0o644)).unwrap();
        assert!(
            crate::forge::check_vrf_key_permissions(&paths.vrf).is_err(),
            "the start is refused"
        );
        let update = h.node.forging_reloader().reload().await;
        assert_eq!(update, ForgingUpdate::Enabled, "standby: {standby}");
        assert!(h.node.forging.is_enabled());
    }
}

/// Every failure but a missing credential file leaves forging as it was, on or
/// off (`BlockForgingUpdateError`). The files are read VRF key, certificate, KES
/// key, and genesis before all three, and the first failure decides.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_that_fails_otherwise_leaves_forging_as_it_was() {
    for standby in [false, true] {
        let (h, _, paths) = node_with_files(standby).await;
        let reloader = h.node.forging_reloader();
        let unchanged = |what: &str, update: ForgingUpdate| {
            assert_eq!(update, ForgingUpdate::Unchanged, "{what}");
            assert_eq!(h.node.forging.is_enabled(), !standby, "{what}");
        };

        std::fs::write(&paths.kes, "{ not json").unwrap();
        unchanged("an unparsable KES key", reloader.reload().await);

        write_credentials(h.dir.path(), 0, 0x33);
        let other = tempfile::tempdir().unwrap();
        let rotated = write_credentials(other.path(), 1, 0x44);
        std::fs::copy(&rotated.kes, &paths.kes).unwrap();
        unchanged("a KES key of another certificate", reloader.reload().await);

        // The VRF key is read first, so its error hides the missing certificate.
        write_credentials(h.dir.path(), 0, 0x33);
        std::fs::write(&paths.vrf, "{ not json").unwrap();
        std::fs::remove_file(&paths.opcert).unwrap();
        unchanged("a bad VRF key and no certificate", reloader.reload().await);

        // The genesis is read before the credentials.
        write_credentials(h.dir.path(), 0, 0x33);
        std::fs::remove_file(&paths.opcert).unwrap();
        let genesis = h.dir.path().join("shelley-genesis.json");
        let hidden = hide(&genesis);
        unchanged("no genesis and no certificate", reloader.reload().await);

        // The certificate is read before the KES key: its absence decides.
        std::fs::rename(hidden, &genesis).unwrap();
        std::fs::write(&paths.kes, "{ not json").unwrap();
        assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
    }
}

/// A reload reads the checkpoints with the function startup uses, after the
/// credentials: whatever that refuses leaves forging unchanged, and a missing
/// credential file is seen first.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_reads_the_checkpoints_as_startup_does() {
    let (mut h, _, paths) = node_with_files(true).await;
    std::fs::write(h.dir.path().join("bad.json"), "{ not json").unwrap();
    std::fs::write(h.dir.path().join("good.json"), r#"{"checkpoints":[]}"#).unwrap();
    for (file, hash) in [
        (Some("bad.json"), None),
        (Some("absent.json"), None),
        (Some("good.json"), Some("00".repeat(32))),
        (None, Some("not a hash".to_string())),
    ] {
        let what = format!("{file:?} {hash:?}");
        h.node.config.checkpoints_file = file.map(str::to_string);
        h.node.config.checkpoints_file_hash = hash;
        let update = h.node.forging_reloader().reload().await;
        assert_eq!(update, ForgingUpdate::Unchanged, "{what}");
        assert!(!h.node.forging.is_enabled(), "{what}");
    }
    let hidden = hide(&paths.opcert);
    let update = h.node.forging_reloader().reload().await;
    assert_eq!(update, ForgingUpdate::Disabled);
    std::fs::rename(hidden, &paths.opcert).unwrap();

    h.node.config.checkpoints_file = Some("good.json".to_string());
    h.node.config.checkpoints_file_hash = None;
    let update = h.node.forging_reloader().reload().await;
    assert_eq!(update, ForgingUpdate::Enabled);
}

/// Rotated credentials: after the reload the node forges with the new
/// certificate and KES key, and the block passes the node's own strict header
/// validation, which verifies the certificate, its counter and the KES
/// signature.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_reload_blocks_carry_the_new_certificate_and_kes_key() {
    let (mut h, tip, paths) = node_with_files(false).await;
    let (slot, first) = h
        .forge_first_block_in(tip + 1, tip + 100)
        .await
        .expect("forges with the first certificate");
    let cert = stored(&h, &first).await.header.operational_cert;
    assert_eq!(cert.sequence_number, 0);

    let hidden = hide(&paths.opcert);
    let reloader = h.node.forging_reloader();
    assert_eq!(reloader.reload().await, ForgingUpdate::Disabled);
    std::fs::remove_file(hidden).unwrap();
    write_credentials(h.dir.path(), 1, 0x44);
    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);

    let next = leader_slot(&h, slot + 1).await;
    let parent = h.ledger_tip_point().await;
    h.node.try_forge_block_at(SlotNo(next)).await;
    let Point::Specific(_, second) = h.ledger_tip_point().await else {
        panic!("a block tip");
    };
    assert_ne!(Some(&second), parent.hash(), "a new block was adopted");
    let block = stored(&h, &second).await;
    let cert = &block.header.operational_cert;
    let (_, kes_pk) = dugite_crypto::kes::kes_keygen(&[0x44; 32]).unwrap();
    assert_eq!(cert.sequence_number, 1, "the new certificate");
    assert_eq!(cert.hot_vkey[..], kes_pk[..32], "the new KES key");
    h.node.consensus.set_strict_verification(true);
    h.node.skip_block_no_check_for_test = true;
    h.node
        .validate_peer_header_full(&block)
        .await
        .expect("the header passes strict validation");
}

/// A demotion that arrives while a leadership check is in progress: the check
/// is dropped before the leader election, and the demotion is not acknowledged
/// until it has ended. The check is held at its first step by the ledger lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_demotion_drops_a_leadership_check_in_progress() {
    let (mut h, tip, paths) = node_with_files(false).await;
    let slot = leader_slot(&h, tip + 1).await;
    hide(&paths.kes);
    let reloader = h.node.forging_reloader();
    let before = h.ledger_tip_point().await;
    let ledger = h.node.ledger_state.clone().write_owned().await;
    let started = h.node.forging.replacements_started();

    let forging = h.node.forging.clone();

    let forge = h.node.try_forge_block_at(SlotNo(slot));
    let demote = async {
        // The forge is polled first and waits for the ledger.
        let mut reload = tokio::spawn(async move { reloader.reload().await });
        until("the replacement starts", || {
            forging.replacements_started() == started + 1
        })
        .await;
        assert!(
            tokio::time::timeout(SETTLE, &mut reload).await.is_err(),
            "acknowledged while a leadership check was in progress"
        );
        drop(ledger);
        reload.await.expect("reload")
    };
    let ((), update) = tokio::join!(biased; forge, demote);

    assert_eq!(update, ForgingUpdate::Disabled);
    assert_eq!(leader_checks(&h), 0, "no election ran");
    assert_eq!(h.ledger_tip_point().await, before, "nothing was forged");
    assert_eq!(h.node.leadership.last_slot, None, "the slot is not spent");
}

/// A demotion that arrives once the block is signed and on its way into the
/// ChainDB waits for it: after the acknowledgement nothing more appears. The
/// block is held there by a ChainDB read lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_demotion_waits_for_a_signed_block_to_be_processed() {
    let (mut h, tip, paths) = node_with_files(false).await;
    let slot = leader_slot(&h, tip + 1).await;
    let reloader = h.node.forging_reloader();
    let metrics = h.node.metrics.clone();
    let chain_db = h.node.chain_db.clone();
    let db = chain_db.read().await;

    let forge = h.node.try_forge_block_at(SlotNo(slot));
    let demote = async {
        until("the leader election", || {
            metrics.leader_checks_total.load(Ordering::Relaxed) == 1
        })
        .await;
        // The only writer is the submission of the signed block, and a reader
        // is refused as soon as a writer queues.
        until("the signed block is submitted", || {
            chain_db.try_read().is_err()
        })
        .await;
        hide(&paths.kes);
        let mut reload = tokio::spawn(async move { reloader.reload().await });
        assert!(
            tokio::time::timeout(SETTLE, &mut reload).await.is_err(),
            "acknowledged while a signed block was in flight"
        );
        drop(db);
        let update = reload.await.expect("reload");
        // Read at the moment of the acknowledgement, not after the join.
        (update, chain_db.read().await.get_tip().point.slot())
    };
    let ((), (update, tip_at_ack)) = tokio::join!(biased; forge, demote);

    assert_eq!(update, ForgingUpdate::Disabled);
    assert_eq!(
        tip_at_ack,
        Some(SlotNo(slot)),
        "the block was in the ChainDB when the demotion was acknowledged"
    );
    let checks = leader_checks(&h);
    for s in slot + 1..slot + 30 {
        h.node.try_forge_block_at(SlotNo(s)).await;
    }
    assert_eq!(leader_checks(&h), checks);
}

/// The normal KES rotation: new KES key and certificate written over the old
/// ones, then ONE reload. Forging stays on throughout and the next block carries
/// the new certificate.
#[tokio::test(flavor = "multi_thread")]
async fn one_reload_rotates_the_kes_key_without_stopping_forging() {
    let (mut h, tip, _paths) = node_with_files(false).await;
    let (slot, _) = h
        .forge_first_block_in(tip + 1, tip + 100)
        .await
        .expect("forges with the first certificate");
    assert_eq!(tip_certificate(&h).await, 0);
    let mut enabled = h.node.forging.subscribe();

    write_credentials(h.dir.path(), 1, 0x44);
    let reloader = h.node.forging_reloader();
    assert_eq!(reloader.reload().await, ForgingUpdate::Enabled);
    assert!(*enabled.borrow_and_update(), "one change, to enabled");
    assert_eq!(is_block_producer(&h), 1);

    h.forge_first_block_in(slot + 1, slot + 100)
        .await
        .expect("forges with the new certificate");
    assert_eq!(tip_certificate(&h).await, 1);
}

/// A forge that won its election and is superseded before signing gives its
/// slot back, and the new credentials forge in that same slot. The forge is held
/// between the election and the signature by the ledger lock.
#[tokio::test(flavor = "multi_thread")]
async fn new_credentials_check_the_slot_a_superseded_forge_gave_back() {
    let (mut h, tip, _paths) = node_with_files(false).await;
    let slot = leader_slot(&h, tip + 1).await;
    let before = h.ledger_tip_point().await;
    let reloader = h.node.forging_reloader();
    let forging = h.node.forging.clone();
    let started = forging.replacements_started();
    let metrics = h.node.metrics.clone();
    let ledger = h.node.ledger_state.clone();
    let chain_db = h.node.chain_db.clone();
    let db = chain_db.write().await;
    write_credentials(h.dir.path(), 1, 0x44);

    let forge = h.node.try_forge_block_at(SlotNo(slot));
    let rotate = async {
        // The forge has read the ledger and waits for the ChainDB, without the ledger's
        // lock. It asks for the ledger again after the election.
        let held = ledger.clone().try_write_owned();
        let held = held.expect("the check waits without the ledger");
        drop(db);
        until("the leader election", || {
            metrics.leader_checks_total.load(Ordering::Relaxed) == 1
        })
        .await;
        let reload = tokio::spawn(async move { reloader.reload().await });
        until("the replacement starts", || {
            forging.replacements_started() == started + 1
        })
        .await;
        drop(held);
        reload.await.expect("reload")
    };
    let ((), update) = tokio::join!(biased; forge, rotate);

    assert_eq!(update, ForgingUpdate::Enabled);
    assert_eq!(leader_checks(&h), 1, "the first election ran");
    assert_eq!(h.ledger_tip_point().await, before, "nothing was signed");
    assert_eq!(h.node.leadership.last_slot, None, "the slot is given back");

    h.node.try_forge_block_at(SlotNo(slot)).await;
    assert_eq!(h.ledger_tip_point().await.slot(), Some(SlotNo(slot)));
    assert_eq!(tip_certificate(&h).await, 1);
}

/// The Dijkstra genesis is read again like the others: one that does not parse, or is not
/// there, fails the reload, and nothing changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_dijkstra_genesis_that_does_not_load_stops_a_reload() {
    let (mut h, _, paths) = node_with_files(false).await;
    std::fs::write(h.dir.path().join("dijkstra-genesis.json"), "{ not json").unwrap();
    for file in ["dijkstra-genesis.json", "absent.json"] {
        h.node.config.dijkstra_genesis_file = Some(file.to_string());
        let hidden = hide(&paths.opcert);
        let reloader = h.node.forging_reloader();
        assert_eq!(reloader.reload().await, ForgingUpdate::Unchanged, "{file}");
        assert!(h.node.forging.is_enabled());
        std::fs::rename(hidden, &paths.opcert).unwrap();
    }
}

/// The control of a [`stepped_clock`].
struct Steps {
    /// The slots stepped past the first.
    slot: Arc<AtomicU64>,
    /// The highest step the node has read, plus one.
    read: Arc<AtomicU64>,
}

impl Steps {
    /// Move the clock one slot on and wait until the node has read it.
    async fn step(&self) {
        let n = self.slot.fetch_add(1, Ordering::SeqCst) + 1;
        until("the node reads the clock", || {
            self.read.load(Ordering::SeqCst) > n
        })
        .await;
    }
}

/// A wall clock that stands 100 ms before the end of slot `first` until it is
/// stepped into the next slot. The slot clock rereads it every 100 ms.
async fn stepped_clock(h: &Harness, first: u64) -> (super::forge_clock::WallClock, Steps) {
    // One reading only: 1 ms before the end of `first`.
    let (end_of_first, _) = counted_clock(h, first, 1).await;
    let origin = end_of_first() - chrono::Duration::milliseconds(99);
    let steps = Steps {
        slot: Arc::default(),
        read: Arc::default(),
    };
    let (slot, read) = (steps.slot.clone(), steps.read.clone());
    let clock = Box::new(move || {
        let n = slot.load(Ordering::SeqCst);
        read.fetch_max(n + 1, Ordering::SeqCst);
        origin + chrono::Duration::seconds(n as i64)
    });
    (clock, steps)
}

/// The signal itself, against a running node: a standby producer starts forging
/// on SIGHUP, stops on a SIGHUP with a credential file moved away, and starts
/// again when it is back. `StartAsNonProducingNode` stays set throughout. Each
/// start checks the current slot at once, before the clock moves.
#[test]
fn sighup_starts_and_stops_a_running_producer() {
    let _one = only_sighup_test();
    with_hang_guard("sighup_forging", || async {
        // Registered first, so a SIGHUP sent before `Node::run`'s own handler
        // listens does not end the test process.
        let mut own = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("a SIGHUP listener");
        let (mut h, tip, paths) = node_with_files(true).await;
        let topology = h.dir.path().join("topology.json");
        std::fs::write(
            &topology,
            r#"{ "bootstrapPeers": null, "localRoots": [], "publicRoots": [], "useLedgerAfterSlot": -1 }"#,
        )
        .unwrap();
        h.node.topology = crate::topology::Topology::load(&topology).expect("a valid topology");
        // A clock that moves only when the test says so: no reload, however
        // slow, takes it past the forecast window of a node that forges nothing.
        let (now, slot_now) = stepped_clock(&h, tip + 1).await;
        h.node.slot_clock_now_for_test = Some(now);
        let metrics = h.node.metrics.clone();
        let forging = h.node.forging.clone();
        let checks = || metrics.leader_checks_total.load(Ordering::Relaxed);
        let drive = async {
            // The node reads the clock and checks nothing while it is a standby.
            for _ in 0..3 {
                slot_now.step().await;
            }
            assert_eq!(checks(), 0, "a standby checks nothing");
            for want in [true, false, true] {
                if want {
                    write_credentials(paths.vrf.parent().unwrap(), 0, 0x33);
                } else {
                    std::fs::remove_file(&paths.kes).unwrap();
                }
                let before = checks();
                while forging.is_enabled() != want {
                    // SAFETY: kill(2) on this process with a signal that the
                    // listener above handles.
                    unsafe {
                        libc::kill(libc::getpid(), libc::SIGHUP);
                    }
                    let _ = own.recv().await;
                    // The reload runs on the node's own task. Signal again only
                    // if this one was sent before the node listened.
                    for _ in 0..100 {
                        if forging.is_enabled() == want {
                            break;
                        }
                        tokio::time::sleep(POLL).await;
                    }
                }
                if want {
                    // The clock stands still: only the run loop's wake on the
                    // reload can start this check of the current slot.
                    until("the current slot is checked on the reload", || {
                        checks() > before
                    })
                    .await;
                    let at_wake = checks();
                    slot_now.step().await;
                    until("the next slot is checked", || checks() > at_wake).await;
                } else {
                    let at_ack = checks();
                    for _ in 0..3 {
                        slot_now.step().await;
                    }
                    assert_eq!(checks(), at_ack, "no leadership check once demoted");
                }
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = drive => {}
            () = tokio::time::sleep(Duration::from_secs(60)) => {
                panic!("SIGHUP did not reconfigure forging")
            }
        }
    });
}

/// A SIGHUP while the node is still starting does not end the process. The
/// topology it rereads is the one the node runs with; block forging is not
/// reconfigured (`NotEffective`, cardano-node 11.2.4 `Run.hs` L436-460), though
/// the credential files are in place, until a SIGHUP after startup.
#[test]
fn a_sighup_during_startup_rereads_the_topology_and_leaves_forging() {
    use super::startup_sighup::StartupSighup;
    let _one = only_sighup_test();
    with_hang_guard("sighup_during_startup", || async {
        // No listener of the test's own: the node's must be enough.
        let sighup = || {
            // SAFETY: kill(2) on this process with a signal the node handles.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGHUP);
            }
        };
        let (mut h, tip, _paths) = node_with_files(true).await;
        let topology = |root: &str| {
            format!(
                r#"{{ "bootstrapPeers": null, "publicRoots": [], "useLedgerAfterSlot": -1,
                     "localRoots": [ {{ "accessPoints": [ {{ "address": "{root}", "port": 3001 }} ],
                                        "valency": 1 }} ] }}"#
            )
        };
        let path = h.dir.path().join("topology.json");
        std::fs::write(&path, topology("198.18.7.1")).unwrap();
        h.node.topology = crate::topology::Topology::load(&path).expect("a valid topology");
        h.node.topology_path = path.clone();
        let startup = StartupSighup::install(path.clone()).expect("a SIGHUP listener");

        // An unreadable topology leaves the one in force.
        std::fs::write(&path, "{ not json").unwrap();
        sighup();
        until("the first signal is handled", || startup.signalled()).await;
        assert!(matches!(startup.take_reload(), Some(None)));
        std::fs::write(&path, topology("198.18.7.2")).unwrap();
        sighup();
        until("the topology is reread", || startup.has_topology()).await;
        // The end of startup must not read the file a second time for the signal.
        std::fs::write(&path, topology("198.18.7.3")).unwrap();
        h.node.startup_sighup = Some(startup);

        let (now, slot_now) = stepped_clock(&h, tip + 1).await;
        h.node.slot_clock_now_for_test = Some(now);
        let forging = h.node.forging.clone();
        let metrics = h.node.metrics.clone();
        let config_reloads = move || {
            metrics.config_reload_applied.load(Ordering::Relaxed)
                + metrics.config_reload_ignored.load(Ordering::Relaxed)
                + metrics.config_reload_rejected.load(Ordering::Relaxed)
        };
        let pm = h.node.peer_manager.clone();
        let peer = |ip: &str| std::net::SocketAddr::new(ip.parse().unwrap(), 3001);
        let drive = async {
            slot_now.step().await;
            // The configuration is reread last, once.
            until("the held signal is handled", || config_reloads() == 1).await;
            {
                let pm = pm.read().await;
                assert!(pm.inner.get_peer(&peer("198.18.7.2")).is_some());
                assert!(pm.inner.get_peer(&peer("198.18.7.1")).is_none());
                assert!(
                    pm.inner.get_peer(&peer("198.18.7.3")).is_none(),
                    "the topology is not reread for the held signal"
                );
            }
            for _ in 0..3 {
                slot_now.step().await;
            }
            assert!(!forging.is_enabled(), "not effective during startup");
            assert_eq!(forging.replacements_started(), 0);
            // The listener was handed over: one signal is enough.
            sighup();
            until("the standby forges", || forging.is_enabled()).await;
            until("the new signal is handled", || config_reloads() == 2).await;
            assert!(
                pm.read()
                    .await
                    .inner
                    .get_peer(&peer("198.18.7.3"))
                    .is_some(),
                "a new signal rereads it"
            );
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = drive => {}
        }
    });
}

/// The topology the node starts with is the newest read: loading it drops what
/// an earlier SIGHUP read, and a later SIGHUP's is kept. A signal after the
/// node has taken that one leaves everything but forging to be reread.
#[test]
fn a_topology_loaded_after_an_early_sighup_is_not_replaced_by_it() {
    use super::startup_sighup::{Held, StartupSighup};
    let _one = only_sighup_test();
    with_hang_guard("early_sighup_topology", || async {
        let sighup = || {
            // SAFETY: kill(2) on this process with a signal it handles.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGHUP);
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("topology.json");
        let write = |root: &str| {
            let text = format!(
                r#"{{ "publicRoots": [],
                     "localRoots": [ {{ "accessPoints": [ {{ "address": "{root}", "port": 3001 }} ],
                                        "valency": 1 }} ] }}"#
            );
            std::fs::write(&path, text).unwrap();
        };
        let names = |t: &crate::topology::Topology, root: &str| format!("{t:?}").contains(root);
        let startup = StartupSighup::install(path.clone()).expect("a SIGHUP listener");

        write("198.18.7.1");
        sighup();
        until("the early signal is handled", || startup.has_topology()).await;
        write("198.18.7.2");
        let loaded = startup.load_topology(&path).expect("a valid topology");
        assert!(names(&loaded, "198.18.7.2"));
        assert!(
            startup.take_reload().is_none(),
            "the early signal's topology is older than the one loaded"
        );

        write("198.18.7.3");
        sighup();
        until("the later signal is handled", || startup.has_topology()).await;
        let taken = startup.take_reload().expect("a signal").expect("readable");
        assert!(names(&taken, "198.18.7.3"));

        sighup();
        until("the last signal is handled", || startup.has_topology()).await;
        let (_, held) = startup.finish().await.expect("the listener");
        let Some(Held::All(Some(kept))) = held else {
            panic!("arrived after the node took it: {held:?}");
        };
        assert!(names(&kept, "198.18.7.3"));
    });
}

/// A SIGHUP between the node taking the topology of an earlier one and its own
/// handler: the node uses the topology read at that signal, though the file is
/// unreadable by the time the handler runs. Block forging is not reconfigured.
#[test]
fn a_topology_read_late_in_startup_is_used_though_the_file_breaks_after() {
    use super::startup_sighup::StartupSighup;
    let _one = only_sighup_test();
    with_hang_guard("late_startup_sighup", || async {
        let sighup = || {
            // SAFETY: kill(2) on this process with a signal the node handles.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGHUP);
            }
        };
        let (mut h, tip, _paths) = node_with_files(true).await;
        let path = h.dir.path().join("topology.json");
        let write = |root: &str| {
            let text = format!(
                r#"{{ "bootstrapPeers": null, "publicRoots": [], "useLedgerAfterSlot": -1,
                     "localRoots": [ {{ "accessPoints": [ {{ "address": "{root}", "port": 3001 }} ],
                                        "valency": 1 }} ] }}"#
            );
            std::fs::write(&path, text).unwrap();
        };
        write("198.18.7.1");
        h.node.topology = crate::topology::Topology::load(&path).expect("a valid topology");
        h.node.topology_path = path.clone();
        let startup = StartupSighup::install(path.clone()).expect("a SIGHUP listener");
        let waiting = startup.topology_watch();
        write("198.18.7.2");
        sighup();
        until("the first signal is handled", &waiting).await;
        h.node.startup_sighup = Some(startup);

        let (now, slot_now) = stepped_clock(&h, tip + 1).await;
        h.node.slot_clock_now_for_test = Some(now);
        let forging = h.node.forging.clone();
        let metrics = h.node.metrics.clone();
        let config_reloads = move || {
            metrics.config_reload_applied.load(Ordering::Relaxed)
                + metrics.config_reload_ignored.load(Ordering::Relaxed)
                + metrics.config_reload_rejected.load(Ordering::Relaxed)
        };
        let pm = h.node.peer_manager.clone();
        // The node writes its peer manager right after it takes the topology:
        // this holds it there.
        let hold = pm.clone().read_owned().await;
        let peer = |ip: &str| std::net::SocketAddr::new(ip.parse().unwrap(), 3001);
        let drive = async {
            until("the node takes the first topology", || !waiting()).await;
            write("198.18.7.3");
            sighup();
            until("the late signal is handled", &waiting).await;
            std::fs::write(&path, "{ half writ").unwrap();
            drop(hold);
            slot_now.step().await;
            until("the held signal is handled", || config_reloads() == 1).await;
            {
                let pm = pm.read().await;
                assert!(
                    pm.inner.get_peer(&peer("198.18.7.2")).is_some(),
                    "started with the first signal's topology"
                );
                assert!(
                    pm.inner.get_peer(&peer("198.18.7.3")).is_some(),
                    "the topology read at the late signal is used"
                );
            }
            assert!(!forging.is_enabled(), "not effective during startup");
            assert_eq!(forging.replacements_started(), 0);
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = drive => {}
        }
    });
}
