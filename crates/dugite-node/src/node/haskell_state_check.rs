//! `dugite-node check-haskell-states`: start from a ledger state of cardano-node, apply the
//! chain's own blocks with full validation, and compare the whole result with a later ledger
//! state of cardano-node.
//!
//! Both states go through the import of a Haskell ledger state and a save and load of dugite's
//! own snapshot. What is compared is everything that snapshot holds, leaf by leaf: the walk
//! follows its `serde` form, so a field added later is compared without a change here. The UTxO
//! set is compared output by output. What a state file holds and dugite does not keep is
//! compared with what follows from dugite's state ([`check_wire_only`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use dugite_ledger::state::{LedgerStateSnapshot, ProposalState};
use dugite_ledger::{BlockValidationMode, GenesisConfig, LedgerState};
use dugite_primitives::block::Point;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::GovActionId;
use dugite_serialization::haskell_snapshot::types::{HaskellCertifiable, HaskellLedgerState};
use dugite_storage::immutable_db::ImmutableDB;
use dugite_storage::LeiosDb;
use tracing::{info, warn};

use super::endorser_blocks::Stored;
use super::Node;
use crate::genesis::ShelleyGenesis;
use replies::Replies;
use tree::{tree_of, Tree};

mod replies;

/// What the check needs of the network's configuration.
pub(crate) struct Network {
    pub protocol_params: ProtocolParameters,
    pub genesis_config: GenesisConfig,
    pub shelley_genesis: Option<ShelleyGenesis>,
    pub byron_epoch_length: u64,
}

pub(crate) struct Check<'a> {
    /// Folders with cardano-node's `state`, `tables` and `meta`.
    pub start: &'a Path,
    pub target: &'a Path,
    /// A copy of a cardano-node database with the blocks between the two.
    pub chain: &'a Path,
    /// A copy of a dugite database whose `leios` folder has the endorser blocks that the blocks
    /// between the two certify.
    pub endorser_blocks: Option<&'a Path>,
    /// For the native snapshots of the states.
    pub work_dir: &'a Path,
    /// Go on past a block that full validation refuses, by applying it without.
    pub past_refused: bool,
    /// Folders with replies of cardano-node for blocks on the way, see [`replies`].
    pub replies: &'a [PathBuf],
    /// How many differences of one field are shown.
    pub show: usize,
}

/// Leaves that differ for a reason that is not one of the ledger's rules, with that reason.
/// Everything else that differs is a difference.
const NOT_IN_A_STATE_FILE: &[(&str, &str)] = &[
    (
        "governance.dreps.*.registered_epoch",
        "a state file has no registration epoch, the import writes 0; no rule reads it",
    ),
    (
        "governance.votes_by_action.*.*.1.anchor",
        "cardano-node drops the anchor of a vote",
    ),
    (
        "governance.proposal_count",
        "the number of proposals ever seen by dugite; the import counts from the active ones, \
         and only the order of the numbers matters",
    ),
    (
        "governance.drep_registration_count",
        "a counter for the metrics, from 0 at the import",
    ),
    (
        "governance.drep_pulsing_state.snapshot.vote_delegations.*",
        "a state file has no frozen delegations, the import takes the live ones; dugite's are \
         compared below with the frozen DReps",
    ),
    (
        "governance.last_ratified.*",
        "dugite's note of what the last boundary enacted, for the log and the debug dump; \
         cardano-node's state after the boundary has only the result",
    ),
    (
        "governance.last_ratify_delayed",
        "as `governance.last_ratified`",
    ),
];

/// The result: the number of differences.
pub(crate) fn run(check: &Check<'_>, network: &Network) -> Result<usize> {
    std::fs::create_dir_all(check.work_dir)?;
    let mut ledger = import(check.start, &check.work_dir.join("start.bin"), network)?;
    let store = check.endorser_blocks.map(|db| {
        // `10 * k` slots, as in the ImmutableDB.
        let store = LeiosDb::open_copy(db, network.byron_epoch_length);
        store.with_context(|| format!("opening the endorser blocks in {}", db.display()))
    });
    let store = store.transpose()?;
    let with_store = |ledger: &mut LedgerState| {
        if let Some(store) = &store {
            ledger.set_endorser_blocks(Arc::new(Stored(Arc::clone(store))));
        }
    };
    with_store(&mut ledger);
    let start = ledger.tip.point.clone();
    let wire = {
        let path = check.target.join("state");
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        dugite_serialization::haskell_snapshot::decode_state_file(&data)?
    };
    let blocks = Blocks::between(check.chain, &start, wire.tip_slot.0, wire.tip_hash)?.all()?;
    info!(from = %start, to_slot = wire.tip_slot.0, count = blocks.len(), "Applying the blocks");
    // Those that full validation refuses, by their place.
    let mut refused = BTreeSet::new();
    let replies = check.replies.iter().map(|dir| Replies::read(dir));
    let replies: Vec<Replies> = replies.collect::<Result<_>>()?;
    let mut answered = vec![None; replies.len()];
    let mut answer = |ledger: &LedgerState| {
        for (replies, different) in replies.iter().zip(&mut answered) {
            if replies.point == ledger.tip.point && different.is_none() {
                let out = check.work_dir.join("replies");
                *different = Some(replies.check(ledger, network, &out)?);
            }
        }
        Ok(())
    };
    while let Err((at, reason)) = apply_all(&mut ledger, &blocks, &refused, network, &mut answer) {
        if !check.past_refused || refused.contains(&at) {
            return Err(reason);
        }
        println!("REFUSED, and applied without validation: {reason:#}");
        refused.insert(at);
        // The ledger may have a part of the block.
        ledger = loaded(&check.work_dir.join("start.bin"), network)?;
        with_store(&mut ledger);
    }
    ensure!(
        ledger.tip.point == Point::Specific(wire.tip_slot, wire.tip_hash),
        "the last block applied is {}, the state is of another one",
        ledger.tip
    );
    println!(
        "{} blocks applied from {start} to {}, {} of them without validation",
        blocks.len(),
        ledger.tip,
        refused.len()
    );

    // The state as it is, and after a restart: a snapshot must not lose anything.
    let native = check.work_dir.join("replayed.bin");
    ledger.save_snapshot(&native)?;
    let reloaded = loaded(&native, network)?;
    let (mut applied, applied_utxo) = parts(&ledger);
    let (reloaded_state, reloaded_utxo) = parts(&reloaded);
    let mut differences = refused.len();
    for (replies, different) in replies.iter().zip(answered) {
        differences += different.with_context(|| {
            format!("the replies are for {}, no block on the way", replies.point)
        })?;
    }
    println!("\ndugite's state against the same after a save and a load:");
    differences += report(&tree_of(&applied), &tree_of(&reloaded_state), check.show);
    differences += report_utxo(&applied_utxo, &reloaded_utxo);
    drop((reloaded, reloaded_state, reloaded_utxo));

    let target = import(check.target, &check.work_dir.join("target.bin"), network)?;
    let (mut target_state, target_utxo) = parts(&target);
    as_in_a_state_file(&mut applied);
    as_in_a_state_file(&mut target_state);
    println!("\ndugite's state (left) against cardano-node's (right):");
    differences += report(&tree_of(&applied), &tree_of(&target_state), check.show);
    differences += report_utxo(&applied_utxo, &target_utxo);

    println!("\nWhat only cardano-node's state file holds, against dugite's state:");
    differences += check_wire_only(&wire, &ledger);
    println!("\n{differences} differences");
    Ok(differences)
}

/// Apply `blocks` with full validation, but for those in `trusted`. The error has the place of the
/// block that is refused.
fn apply_all(
    ledger: &mut LedgerState,
    blocks: &[Vec<u8>],
    trusted: &BTreeSet<usize>,
    network: &Network,
    applied: &mut dyn FnMut(&LedgerState) -> Result<()>,
) -> std::result::Result<(), (usize, anyhow::Error)> {
    for (at, cbor) in blocks.iter().enumerate() {
        let mode = if trusted.contains(&at) {
            BlockValidationMode::ApplyOnly
        } else {
            BlockValidationMode::ValidateAll
        };
        apply_one(ledger, cbor, mode, network)
            .and_then(|()| applied(ledger))
            .map_err(|e| (at, e))?;
    }
    Ok(())
}

fn apply_one(
    ledger: &mut LedgerState,
    cbor: &[u8],
    mode: BlockValidationMode,
    network: &Network,
) -> Result<()> {
    let block = dugite_serialization::decode_block_with_byron_epoch_length(
        cbor,
        network.byron_epoch_length,
    )?;
    let (epoch, from) = (ledger.epoch, std::time::Instant::now());
    ledger
        .apply_block(&block, mode)
        .with_context(|| format!("applying the block at slot {}", block.slot().0))?;
    // As the node does after every block.
    ledger.pending_era_transition = None;
    if ledger.epoch != epoch {
        info!(
            epoch = ledger.epoch.0,
            era = ?ledger.era,
            slot = block.slot().0,
            ms = from.elapsed().as_millis() as u64,
            "Crossed an epoch boundary"
        );
    }
    Ok(())
}

/// Import `dir` and load the result as the node does when it starts.
fn import(dir: &Path, native: &Path, network: &Network) -> Result<LedgerState> {
    Node::import_haskell_ledger_snapshot(
        dir,
        native,
        &network.protocol_params,
        &network.genesis_config,
        None,
        &|_| Ok(()),
    )
    .with_context(|| format!("importing {}", dir.display()))?;
    loaded(native, network)
}

fn loaded(native: &Path, network: &Network) -> Result<LedgerState> {
    let mut ledger = LedgerState::load_snapshot(native)?;
    Node::apply_genesis_config_to_loaded_snapshot(
        &mut ledger,
        network.shelley_genesis.as_ref(),
        &network.genesis_config,
    );
    Ok(ledger)
}

type Outputs = HashMap<
    dugite_primitives::transaction::TransactionInput,
    dugite_primitives::transaction::TransactionOutput,
>;

/// The state without its UTxO set, and that set.
fn parts(ledger: &LedgerState) -> (LedgerStateSnapshot, Outputs) {
    let mut view = LedgerStateSnapshot::from(ledger);
    let utxo = std::mem::take(&mut view.utxo_set);
    let outputs = utxo.iter().into_iter().map(|(input, mut output)| {
        // Of the block, not of the ledger: the bytes, which no store of outputs keeps, and
        // whether they were an array or a map, which cardano-node's tables do not say.
        output.raw_cbor = None;
        output.is_legacy = false;
        (input, output)
    });
    let outputs = outputs.collect();
    (view, outputs)
}

/// Say in the terms of a state file what one has in other terms than dugite's state.
fn as_in_a_state_file(view: &mut LedgerStateSnapshot) {
    // A pool in a stake snapshot has the owners who delegate to it
    // (`spssSelfDelegatedOwners`), dugite's has them all. No reward depends on the others.
    let snapshots = &mut view.snapshots;
    for snapshot in [&mut snapshots.mark, &mut snapshots.set, &mut snapshots.go]
        .into_iter()
        .flatten()
    {
        let delegations = &snapshot.delegations;
        for (id, pool) in &mut snapshot.pool_params {
            pool.owners
                .retain(|owner| delegations.get(&owner.to_hash32_padded()) == Some(id));
            pool.owners.sort();
        }
    }
    // cardano-node keeps the blocks and the fees of the epoch that ended once, as `nesBprev`
    // and `ssFee`; so does dugite, which has them in the snapshot of that boundary as well. No
    // rule reads those of an older snapshot.
    let of_the_last = snapshots.mark.as_ref().is_some_and(|mark| {
        mark.epoch_fees == snapshots.ss_fee
            && mark.epoch_block_count == snapshots.bprev_block_count
            && mark.epoch_blocks_by_pool == snapshots.bprev_blocks_by_pool
    });
    let mark = snapshots.mark.as_mut().filter(|_| of_the_last);
    for snapshot in [mark, snapshots.set.as_mut(), snapshots.go.as_mut()]
        .into_iter()
        .flatten()
    {
        snapshot.epoch_fees = dugite_primitives::value::Lovelace(0);
        snapshot.epoch_block_count = 0;
        snapshot.epoch_blocks_by_pool.clear();
    }
    // The proposals are in the order in which they came, without a number.
    let numbered = |proposals: &mut imbl::OrdMap<GovActionId, ProposalState>| {
        let mut order: Vec<_> = proposals
            .iter()
            .map(|(id, p)| (p.submission_index, id.clone()))
            .collect();
        order.sort();
        for (rank, (_, id)) in (0..).zip(order) {
            if let Some(proposal) = proposals.get_mut(&id) {
                proposal.submission_index = rank;
            }
        }
    };
    numbered(&mut view.governance.proposals);
    if let Some(pulsing) = &mut view.governance.drep_pulsing_state {
        numbered(&mut pulsing.snapshot.proposals);
    }
}

fn report_utxo(left: &Outputs, right: &Outputs) -> usize {
    let mut different = 0;
    for (input, output) in left {
        match right.get(input) {
            Some(other) if other == output => {}
            other => {
                different += 1;
                if different <= 5 {
                    println!("  utxo_set {input:?}\n    left  {output:?}\n    right {other:?}");
                }
            }
        }
    }
    let missing = right.keys().filter(|k| !left.contains_key(k)).count();
    println!(
        "  utxo_set: {} outputs compared, {} different, {missing} only right",
        left.len(),
        different
    );
    different + missing
}

#[derive(Default)]
struct Count {
    compared: u64,
    different: u64,
    explained: BTreeMap<&'static str, u64>,
}

/// Compare every leaf and print a line per field. The result: how many leaves differ.
fn report(left: &Tree, right: &Tree, show: usize) -> usize {
    let mut fields: BTreeMap<String, Count> = BTreeMap::new();
    let mut shown: BTreeMap<String, usize> = BTreeMap::new();
    tree::compare(left, right, &mut |path, difference| {
        // The first two names: `governance` and `snapshots` hold most of the state.
        let field = path.iter().take(2).cloned().collect::<Vec<_>>().join(".");
        let field = match path.first().map(String::as_str) {
            Some("governance" | "snapshots" | "protocol_params" | "prev_protocol_params") => field,
            _ => path.first().cloned().unwrap_or_default(),
        };
        let count = fields.entry(field.clone()).or_default();
        count.compared += 1;
        let Some((l, r)) = difference else { return };
        if let Some((_, reason)) = NOT_IN_A_STATE_FILE
            .iter()
            .find(|(pattern, _)| matches(pattern, path))
        {
            *count.explained.entry(reason).or_default() += 1;
            return;
        }
        count.different += 1;
        let shown = shown.entry(field).or_default();
        *shown += 1;
        if *shown <= show {
            println!(
                "  DIFFERENT {}\n    left  {l}\n    right {r}",
                path.join(".")
            );
        }
    });
    let mut total = Count::default();
    for (field, count) in &fields {
        println!(
            "  {field}: {} compared, {} different",
            count.compared, count.different
        );
        for (reason, n) in &count.explained {
            println!("    {n} not counted: {reason}");
        }
        total.compared += count.compared;
        total.different += count.different;
    }
    println!(
        "  {} leaves of {} fields compared, {} different",
        total.compared,
        fields.len(),
        total.different
    );
    total.different as usize
}

/// `*` stands for one name.
fn matches(pattern: &str, path: &[String]) -> bool {
    let mut names = path.iter();
    pattern
        .split('.')
        .all(|p| names.next().is_some_and(|n| p == "*" || p == n))
        && names.next().is_none()
}

/// What a state file holds and dugite's import leaves out, checks or derives.
fn check_wire_only(wire: &HaskellLedgerState, ledger: &LedgerState) -> usize {
    let mut different = 0;
    let mut check = |what: &str, compared: usize, found: Option<String>| {
        println!(
            "  {what}: {compared} compared, {}",
            found.as_deref().unwrap_or("no difference")
        );
        different += usize::from(found.is_some());
    };
    let differ = |equal: bool, l: &dyn std::fmt::Debug, r: &dyn std::fmt::Debug| {
        (!equal).then(|| format!("dugite {l:?}, cardano-node {r:?}"))
    };
    let tip = ledger.tip.point.slot();
    check(
        "nesLastTickSlotNo is the slot of the tip",
        1,
        differ(
            wire.last_tick_slot.is_none() || wire.last_tick_slot == tip,
            &tip,
            &wire.last_tick_slot,
        ),
    );
    check(
        "praosStateLastSlot is the slot of the tip",
        1,
        differ(
            wire.praos_state.last_slot == tip,
            &tip,
            &wire.praos_state.last_slot,
        ),
    );
    if let Some(announced) = &wire.praos_state.leios_announcement {
        // The last header's announcement; the ledger keeps the one of the last block.
        let ledgers = ledger.last_eb_announcement.as_ref().map(|a| a.announcement);
        let equal = match announced {
            HaskellCertifiable::Announced(_, announcement) => ledgers == Some(*announcement),
            _ => ledgers.is_none(),
        };
        check(
            "praosStateLeiosAnnouncement is that of the last block",
            1,
            differ(equal, &ledgers, announced),
        );
    }

    let nes = &wire.new_epoch_state;
    let mut delegators: HashMap<Hash28, usize> = HashMap::new();
    for pool in ledger.certs.delegations.values() {
        *delegators.entry(*pool).or_default() += 1;
    }
    let mut wrong = Vec::new();
    let mut compared = 0;
    for (id, pool) in &nes.cert_state.pstate.stake_pools {
        for credential in pool.delegators.iter().flatten() {
            compared += 1;
            let key = credential_key(credential);
            if ledger.certs.delegations.get(&key) != Some(id) {
                wrong.push(key);
            }
        }
        if let Some(set) = &pool.delegators {
            if set.len() != delegators.remove(id).unwrap_or(0) {
                wrong.push(id.to_hash32_padded());
            }
        }
    }
    wrong.extend(delegators.keys().map(|id| id.to_hash32_padded()));
    check(
        "spsDelegators are the accounts that delegate to the pool",
        compared,
        (!wrong.is_empty()).then(|| format!("{} differ, as {:?}", wrong.len(), wrong.first())),
    );

    let mut wrong = 0;
    let mut compared = 0;
    for (id, drep) in &nes.cert_state.vstate.dreps {
        let mut wires: Vec<Hash32> = drep.delegators.iter().map(credential_key).collect();
        wires.sort();
        let ours = ledger.gov.governance.dreps.get(&credential_key(id));
        let mut ours: Vec<Hash32> = ours
            .into_iter()
            .flat_map(|d| d.delegs.iter().copied())
            .collect();
        ours.sort();
        compared += wires.len();
        wrong += usize::from(wires != ours);
    }
    check(
        "drepDelegs as cardano-node has them",
        compared,
        (wrong > 0).then(|| format!("{wrong} DReps differ")),
    );

    // `psDRepState` has the delegators as of the last boundary: the one trace of the frozen
    // delegations, which the import takes from the live accounts instead.
    let mut frozen: BTreeMap<Hash32, BTreeSet<Hash32>> = BTreeMap::new();
    let ours = ledger.gov.governance.pulsing_snapshot();
    for (account, drep) in ours.iter().flat_map(|snapshot| &snapshot.vote_delegations) {
        if let Some(id) = drep.credential_hash32() {
            frozen.entry(id).or_default().insert(*account);
        }
    }
    let mut wrong = 0;
    let mut compared = 0;
    let pulser = nes.gov_state.drep_pulsing.as_ref();
    for (id, drep) in pulser.iter().flat_map(|pulser| &pulser.ps_drep_state) {
        let wires: BTreeSet<Hash32> = drep.delegators.iter().map(credential_key).collect();
        compared += wires.len();
        wrong += usize::from(wires != frozen.remove(&credential_key(id)).unwrap_or_default());
    }
    check(
        "psDRepState's delegators are dugite's frozen delegations",
        compared,
        (wrong > 0).then(|| format!("{wrong} DReps differ")),
    );

    // `spssStake`, `spssStakeRatio` and `spssNumDelegators`, and `spssBlsKey` through the import.
    let snapshots = &ledger.epochs.snapshots;
    for (name, wire, ours) in [
        ("mark", &nes.snapshots.mark, &snapshots.mark),
        ("set", &nes.snapshots.set, &snapshots.set),
        ("go", &nes.snapshots.go, &snapshots.go),
    ] {
        let Some(ours) = ours else { continue };
        let total: u128 = ours.pool_stake.values().map(|s| u128::from(s.0)).sum();
        let mut wrong = Vec::new();
        for (id, pool) in &wire.pool_params {
            let Some((stake, (n, d))) = pool.stake else {
                continue;
            };
            let our = ours.pool_stake.get(id).map_or(0, |s| s.0);
            // n / d = stake / total
            let ratio = if total == 0 {
                n == 0
            } else {
                u128::from(n) * total == u128::from(our) * u128::from(d)
            };
            if our != stake || !ratio {
                wrong.push(*id);
            }
        }
        check(
            &format!("spssStake and spssStakeRatio, {name}"),
            2 * wire.pool_params.len(),
            (!wrong.is_empty()).then(|| format!("{} pools differ, as {:?}", wrong.len(), wrong[0])),
        );
    }

    // Compared seat by seat when the state was imported, with what its own snapshot gives.
    let committee = snapshots.set.as_ref().map(|set| set.leios_committee());
    let seats = committee.map_or(0, |seats| seats.len());
    let theirs = nes.snapshots.set_leios_committee.len();
    check(
        "ssLeiosCommittee, seats",
        seats.max(theirs),
        differ(seats == theirs, &seats, &theirs),
    );

    let deposits = ledger.certs.total_stake_key_deposits
        + ledger.certs.pool_deposits.values().sum::<u64>()
        + ledger
            .gov
            .governance
            .dreps
            .values()
            .map(|d| d.deposit.0)
            .sum::<u64>()
        + ledger
            .gov
            .governance
            .proposals
            .iter()
            .map(|(_, p)| p.procedure.deposit.0)
            .sum::<u64>();
    check(
        "utxosDeposited is the sum of the deposits",
        1,
        differ(deposits == nes.deposited, &deposits, &nes.deposited),
    );
    different
}

fn credential_key((tag, hash): &(u8, Hash28)) -> Hash32 {
    use dugite_primitives::credentials::Credential;
    if *tag == 0 {
        Credential::VerificationKey(*hash)
    } else {
        Credential::Script(*hash)
    }
    .to_typed_hash32()
}

/// The blocks after one point up to another, from a cardano-node database.
struct Blocks {
    immutable: Option<(ImmutableDB, u64, Hash32)>,
    /// The last block of the immutable part to apply; `None` where it has none of them.
    last_immutable: Option<Hash32>,
    volatile: Vec<Vec<u8>>,
}

impl Blocks {
    fn between(chain: &Path, start: &Point, to_slot: u64, to: Hash32) -> Result<Self> {
        let Point::Specific(start_slot, start_hash) = start else {
            bail!("the first state is that of genesis");
        };
        let immutable_dir = chain.join("immutable");
        let immutable = if immutable_dir.is_dir() {
            Some(ImmutableDB::open_read_only(
                &immutable_dir,
                super::stored_body_bound_to_header,
            )?)
        } else {
            None
        };
        let mut volatile = volatile_blocks(&chain.join("volatile"))?;
        // Back from the last block. A block of the volatile part can be in the immutable part too.
        let mut chain_part = Vec::new();
        let mut at = to;
        while at != *start_hash {
            if immutable.as_ref().is_some_and(|db| db.has_block(&at)) {
                break;
            }
            let Some((prev, cbor)) = volatile.remove(&at) else {
                bail!(
                    "the chain in {} has no block {at}, needed on the way back from slot {to_slot}",
                    chain.display()
                );
            };
            chain_part.push(cbor);
            at = prev;
        }
        chain_part.reverse();
        let last_immutable = (at != *start_hash).then_some(at);
        Ok(Self {
            immutable: immutable.map(|db| (db, start_slot.0, *start_hash)),
            last_immutable,
            volatile: chain_part,
        })
    }

    /// The bytes of the blocks, in the order of the chain.
    fn all(self) -> Result<Vec<Vec<u8>>> {
        let mut blocks = Vec::new();
        if let (Some((db, mut slot, mut hash)), Some(last)) = (self.immutable, self.last_immutable)
        {
            while hash != last {
                let Some((next_slot, next, cbor)) = db.get_next_block_after_point(slot, &hash)?
                else {
                    bail!("the immutable part ends at slot {slot} without block {last}");
                };
                blocks.push(cbor.to_vec());
                (slot, hash) = (next_slot, next);
            }
        }
        blocks.extend(self.volatile);
        Ok(blocks)
    }
}

/// Every block in the volatile files, by hash, with the hash of the one before it. The files are
/// blocks one after another; the last one can be cut short in a copy of a running node's.
fn volatile_blocks(dir: &Path) -> Result<HashMap<Hash32, (Hash32, Vec<u8>)>> {
    let mut found = HashMap::new();
    if !dir.is_dir() {
        return Ok(found);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .map(|e| Ok(e?.path()))
        .collect::<Result<_>>()?;
    files.retain(|p| p.extension().is_some_and(|e| e == "dat"));
    files.sort();
    for file in files {
        let data = std::fs::read(&file)?;
        let mut decoder = minicbor::Decoder::new(&data);
        while decoder.position() < data.len() {
            let from = decoder.position();
            if decoder.skip().is_err() {
                warn!(file = %file.display(), at = from, "The file ends inside a block");
                break;
            }
            let cbor = &data[from..decoder.position()];
            let block = dugite_serialization::decode_block_minimal(cbor)
                .with_context(|| format!("{} at {from}", file.display()))?;
            found.insert(*block.hash(), (*block.prev_hash(), cbor.to_vec()));
        }
    }
    Ok(found)
}

/// A value as `serde` shows it, and the comparison of two.
mod tree {
    use serde::ser::{self, Serialize};
    use std::fmt::Display;

    #[derive(Debug, Clone, PartialEq)]
    pub(super) enum Tree {
        Leaf(String),
        /// The elements in order.
        List(Vec<Tree>),
        /// The entries of a struct or a map, by name or key.
        Named(Vec<(String, Tree)>),
    }

    pub(super) fn tree_of(value: &impl Serialize) -> Tree {
        value.serialize(Walk).expect("a snapshot can be written")
    }

    type Visit<'a> = dyn FnMut(&[String], Option<(&dyn Display, &dyn Display)>) + 'a;

    /// Show `visit` every leaf of either tree with its path, and both values where they differ.
    pub(super) fn compare(left: &Tree, right: &Tree, visit: &mut Visit<'_>) {
        go(&mut Vec::new(), left, right, visit);
    }

    impl Display for Tree {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let text = match self {
                Self::Leaf(value) => value.clone(),
                other => format!("{other:?}"),
            };
            match text.char_indices().nth(400) {
                Some((end, _)) => write!(f, "{}... ({} bytes)", &text[..end], text.len()),
                None => f.write_str(&text),
            }
        }
    }

    fn go(path: &mut Vec<String>, left: &Tree, right: &Tree, visit: &mut Visit<'_>) {
        let step = |path: &mut Vec<String>,
                    name: &str,
                    l: Option<&Tree>,
                    r: Option<&Tree>,
                    visit: &mut Visit<'_>| {
            path.push(name.to_string());
            match (l, r) {
                (Some(l), Some(r)) => go(path, l, r, visit),
                (l, r) => {
                    let show = |t: Option<&Tree>| t.map_or("nothing".to_string(), Tree::to_string);
                    visit(path, Some((&show(l), &show(r))));
                }
            }
            path.pop();
        };
        match (left, right) {
            (Tree::List(l), Tree::List(r)) if !(l.is_empty() && r.is_empty()) => {
                for i in 0..l.len().max(r.len()) {
                    step(path, &i.to_string(), l.get(i), r.get(i), visit);
                }
            }
            (Tree::Named(l), Tree::Named(r)) if !(l.is_empty() && r.is_empty()) => {
                let other: std::collections::HashMap<&str, &Tree> =
                    r.iter().map(|(name, t)| (name.as_str(), t)).collect();
                let names: std::collections::HashSet<&str> =
                    l.iter().map(|(name, _)| name.as_str()).collect();
                for (name, t) in l {
                    step(
                        path,
                        name,
                        Some(t),
                        other.get(name.as_str()).copied(),
                        visit,
                    );
                }
                for (name, t) in r.iter().filter(|(name, _)| !names.contains(name.as_str())) {
                    step(path, name, None, Some(t), visit);
                }
            }
            (l, r) if l == r => visit(path, None),
            (l, r) => visit(path, Some((l, r))),
        }
    }

    struct Walk;

    #[derive(Debug)]
    pub(super) struct Error(String);
    impl Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for Error {}
    impl ser::Error for Error {
        fn custom<T: Display>(msg: T) -> Self {
            Self(msg.to_string())
        }
    }

    fn leaf(value: impl Display) -> Result<Tree, Error> {
        Ok(Tree::Leaf(value.to_string()))
    }

    pub(super) struct List {
        variant: Option<&'static str>,
        items: Vec<Tree>,
        /// Set as long as every element was a byte: a hash is one leaf.
        bytes: Option<Vec<u8>>,
    }
    impl List {
        fn new(variant: Option<&'static str>) -> Self {
            Self {
                variant,
                items: Vec::new(),
                bytes: Some(Vec::new()),
            }
        }
        fn push<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
            let item = value.serialize(Walk)?;
            let byte = match &item {
                Tree::Leaf(text) => text.strip_prefix("u8 ").and_then(|b| b.parse().ok()),
                _ => None,
            };
            match (byte, &mut self.bytes) {
                (Some(b), Some(bytes)) => bytes.push(b),
                _ => self.bytes = None,
            }
            self.items.push(item);
            Ok(())
        }
        fn done(self) -> Result<Tree, Error> {
            let tree = match self.bytes {
                Some(bytes) if !bytes.is_empty() => Tree::Leaf(hex(&bytes)),
                _ => Tree::List(self.items),
            };
            Ok(in_variant(self.variant, tree))
        }
    }

    pub(super) struct Named {
        variant: Option<&'static str>,
        entries: Vec<(String, Tree)>,
        key: String,
    }
    impl Named {
        fn new(variant: Option<&'static str>) -> Self {
            Self {
                variant,
                entries: Vec::new(),
                key: String::new(),
            }
        }
        fn field<T: Serialize + ?Sized>(&mut self, name: &str, value: &T) -> Result<(), Error> {
            self.entries
                .push((name.to_string(), value.serialize(Walk)?));
            Ok(())
        }
        fn done(self) -> Result<Tree, Error> {
            Ok(in_variant(self.variant, Tree::Named(self.entries)))
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn in_variant(variant: Option<&'static str>, tree: Tree) -> Tree {
        match variant {
            Some(name) => Tree::Named(vec![(name.to_string(), tree)]),
            None => tree,
        }
    }

    macro_rules! list {
        ($($trait:ident $method:ident),*) => {$(
            impl ser::$trait for List {
                type Ok = Tree;
                type Error = Error;
                fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
                    self.push(value)
                }
                fn end(self) -> Result<Tree, Error> {
                    self.done()
                }
            }
        )*};
    }
    list!(
        SerializeSeq serialize_element,
        SerializeTuple serialize_element,
        SerializeTupleStruct serialize_field,
        SerializeTupleVariant serialize_field
    );
    macro_rules! named {
        ($($trait:ident),*) => {$(
            impl ser::$trait for Named {
                type Ok = Tree;
                type Error = Error;
                fn serialize_field<T: Serialize + ?Sized>(
                    &mut self,
                    name: &'static str,
                    value: &T,
                ) -> Result<(), Error> {
                    self.field(name, value)
                }
                fn end(self) -> Result<Tree, Error> {
                    self.done()
                }
            }
        )*};
    }
    named!(SerializeStruct, SerializeStructVariant);
    impl ser::SerializeMap for Named {
        type Ok = Tree;
        type Error = Error;
        fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Error> {
            self.key = match key.serialize(Walk)? {
                Tree::Leaf(text) => text,
                other => format!("{other:?}"),
            };
            Ok(())
        }
        fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
            let key = std::mem::take(&mut self.key);
            self.field(&key, value)
        }
        fn end(self) -> Result<Tree, Error> {
            self.done()
        }
    }

    impl ser::Serializer for Walk {
        type Ok = Tree;
        type Error = Error;
        type SerializeSeq = List;
        type SerializeTuple = List;
        type SerializeTupleStruct = List;
        type SerializeTupleVariant = List;
        type SerializeMap = Named;
        type SerializeStruct = Named;
        type SerializeStructVariant = Named;

        // As bincode, which writes the snapshot.
        fn is_human_readable(&self) -> bool {
            false
        }
        fn serialize_bool(self, v: bool) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_i8(self, v: i8) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_i16(self, v: i16) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_i32(self, v: i32) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_i64(self, v: i64) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_i128(self, v: i128) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_u8(self, v: u8) -> Result<Tree, Error> {
            // Told apart from the wider integers, see `List::bytes`.
            leaf(format_args!("u8 {v}"))
        }
        fn serialize_u16(self, v: u16) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_u32(self, v: u32) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_u64(self, v: u64) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_u128(self, v: u128) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_f32(self, v: f32) -> Result<Tree, Error> {
            leaf(format_args!("{v:?} ({:08x})", v.to_bits()))
        }
        fn serialize_f64(self, v: f64) -> Result<Tree, Error> {
            leaf(format_args!("{v:?} ({:016x})", v.to_bits()))
        }
        fn serialize_char(self, v: char) -> Result<Tree, Error> {
            leaf(v)
        }
        fn serialize_str(self, v: &str) -> Result<Tree, Error> {
            leaf(format_args!("{v:?}"))
        }
        fn serialize_bytes(self, v: &[u8]) -> Result<Tree, Error> {
            leaf(hex(v))
        }
        fn serialize_none(self) -> Result<Tree, Error> {
            leaf("None")
        }
        fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Tree, Error> {
            value.serialize(self)
        }
        fn serialize_unit(self) -> Result<Tree, Error> {
            leaf("()")
        }
        fn serialize_unit_struct(self, name: &'static str) -> Result<Tree, Error> {
            leaf(name)
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
        ) -> Result<Tree, Error> {
            leaf(variant)
        }
        fn serialize_newtype_struct<T: Serialize + ?Sized>(
            self,
            _: &'static str,
            value: &T,
        ) -> Result<Tree, Error> {
            value.serialize(self)
        }
        fn serialize_newtype_variant<T: Serialize + ?Sized>(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            value: &T,
        ) -> Result<Tree, Error> {
            Ok(in_variant(Some(variant), value.serialize(self)?))
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<List, Error> {
            Ok(List::new(None))
        }
        fn serialize_tuple(self, _: usize) -> Result<List, Error> {
            Ok(List::new(None))
        }
        fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<List, Error> {
            Ok(List::new(None))
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: usize,
        ) -> Result<List, Error> {
            Ok(List::new(Some(variant)))
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Named, Error> {
            Ok(Named::new(None))
        }
        fn serialize_struct(self, _: &'static str, _: usize) -> Result<Named, Error> {
            Ok(Named::new(None))
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: usize,
        ) -> Result<Named, Error> {
            Ok(Named::new(Some(variant)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize, Clone)]
    struct State {
        pots: (u64, u64),
        hash: [u8; 4],
        pools: BTreeMap<u32, Option<Kind>>,
    }
    #[derive(Serialize, Clone)]
    enum Kind {
        Plain,
        With { cost: u64 },
    }

    fn state() -> State {
        State {
            pots: (1, 2),
            hash: [1, 2, 3, 4],
            pools: [
                (7, Some(Kind::With { cost: 3 })),
                (8, None),
                (9, Some(Kind::Plain)),
            ]
            .into(),
        }
    }

    fn different(l: &State, r: &State) -> (usize, Vec<String>) {
        let (mut all, mut paths) = (0, Vec::new());
        tree::compare(&tree_of(l), &tree_of(r), &mut |path, difference| {
            all += 1;
            if difference.is_some() {
                paths.push(path.join("."));
            }
        });
        (all, paths)
    }

    #[test]
    fn every_leaf_is_compared_and_a_change_is_found_where_it_is() {
        // Two pots, the hash, three pools.
        assert_eq!(different(&state(), &state()), (6, vec![]));
        for (change, path) in [
            (
                Box::new(|s: &mut State| s.pots.1 = 5) as Box<dyn Fn(&mut State)>,
                "pots.1",
            ),
            (Box::new(|s| s.hash[2] = 0), "hash"),
            (
                Box::new(|s| {
                    s.pools
                        .insert(7, Some(Kind::With { cost: 4 }))
                        .map_or((), drop)
                }),
                "pools.7.With.cost",
            ),
            (
                Box::new(|s| s.pools.insert(8, Some(Kind::Plain)).map_or((), drop)),
                "pools.8",
            ),
            (Box::new(|s| s.pools.remove(&9).map_or((), drop)), "pools.9"),
        ] {
            let mut other = state();
            change(&mut other);
            assert_eq!(different(&state(), &other).1, vec![path.to_string()]);
            assert_eq!(different(&other, &state()).1, vec![path.to_string()]);
        }
    }

    #[test]
    fn a_pattern_stands_for_whole_paths_only() {
        let path = |p: &str| p.split('.').map(String::from).collect::<Vec<_>>();
        assert!(matches("a.*.c", &path("a.b.c")));
        assert!(!matches("a.*.c", &path("a.b.c.d")));
        assert!(!matches("a.*.c", &path("a.b")));
    }
}
