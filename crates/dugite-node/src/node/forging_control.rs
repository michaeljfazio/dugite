//! Whether this node forges, and with which credentials: the one piece of state
//! the forger reads and a SIGHUP replaces.
//!
//! # What cardano-node does on SIGHUP (cardano-node 11.2.4)
//!
//! `installSigHUPHandler` (`Run.hs` L622-642) calls `updateBlockForging` FIRST,
//! before the topology. `updateBlockForging` (`Run.hs` L653-689) takes `nc`, the
//! configuration the node STARTED with, and:
//!
//! - rebuilds the protocol from it: `mkConsensusProtocol (ncProtocolConfig nc)
//!   (Just (ncProtocolFiles nc))`, which rereads the genesis files, then the
//!   forging credentials, then the checkpoints (`Protocol/Cardano.hs` L110-160);
//! - a credential file that no longer exists (`wasFileRemovedFromScope`, L691-707,
//!   `FileDoesNotExistError`): `BlockForgingUpdate DisabledBlockForging`,
//!   `setBlockForging nodeKernel []` (L662-665);
//! - ANY other failure: `BlockForgingUpdateError err` and nothing else, so the
//!   node goes on as it was ("Block forging is not reconfigured") (L666-667);
//! - success: `setBlockForging nodeKernel blockForging` with the credentials just
//!   read, enabled if there are any (L669-685).
//!
//! `ncStartAsNonProducingNode` is NOT consulted there. It decides the state at
//! startup only (`Run.hs` L416-421): a SIGHUP starts a standby producer whose
//! credentials are in place, and an operator demotes one by moving a credential
//! file away and sending SIGHUP (cardano-node-wiki
//! `docs/reference/dynamic-block-forging.md`; the message of
//! `BlockForgingUpdate EnabledBlockForging` says the same).
//!
//! # What `setBlockForging` does (ouroboros-consensus 5.5.0.0)
//!
//! `blockForgingController` (`NodeKernel.hs` L417-428) cancels every forging
//! thread, waiting for each to end, and only then forks the new ones. A new
//! thread's `knownSlotWatcher` runs for the current slot at once.
//!
//! [`ForgingControl`] is that hand-over. A forger holds a [`ForgingSession`]
//! from before its leadership check until its block is processed, and
//! [`ForgingControl::replace`] returns only when no session of the old
//! credentials is left; a session still short of signing sees
//! [`ForgingSession::superseded`] and gives up, as the cancelled thread does.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use dugite_primitives::hash::Hash28;
use tokio::sync::{watch, OwnedRwLockReadGuard, RwLock};
use tracing::{error, info, warn};

use crate::config::NodeConfig;
use crate::forge::{BlockProducerCredentials, CredentialFileMissing};

/// The forging state of the node. Shared as an `Arc`: the forger calls
/// [`Self::begin`], the SIGHUP handler (through [`ForgingReloader`]) is the only
/// writer.
pub(crate) struct ForgingControl {
    /// The credentials to forge with, `None` while forging is disabled. Read
    /// locked for the whole of a leadership check and forge.
    credentials: Arc<RwLock<Option<Arc<BlockProducerCredentials>>>>,
    /// Bumped when a replacement STARTS: a session of an older generation must
    /// not sign.
    requested: AtomicU64,
    /// Whether forging is enabled, sent when a replacement is COMPLETE.
    enabled: watch::Sender<bool>,
    /// `dugite_is_block_producer` is written here and nowhere else, so it says
    /// what the forger does.
    metrics: Arc<crate::metrics::NodeMetrics>,
}

/// The right to run one leadership check and forge one block.
pub(crate) struct ForgingSession<'a> {
    credentials:
        OwnedRwLockReadGuard<Option<Arc<BlockProducerCredentials>>, BlockProducerCredentials>,
    generation: u64,
    control: &'a ForgingControl,
}

impl ForgingControl {
    pub(crate) fn new(
        credentials: Option<BlockProducerCredentials>,
        metrics: Arc<crate::metrics::NodeMetrics>,
    ) -> Self {
        let enabled = watch::Sender::new(credentials.is_some());
        if let Some(c) = &credentials {
            metrics.set_block_producer(&c.pool_id.to_hex());
        }
        Self {
            credentials: Arc::new(RwLock::new(credentials.map(Arc::new))),
            requested: AtomicU64::new(0),
            enabled,
            metrics,
        }
    }

    /// Whether forging is enabled.
    pub(crate) fn is_enabled(&self) -> bool {
        *self.enabled.borrow()
    }

    /// Wakes on every completed replacement, one that leaves forging on too:
    /// the new credentials are to be checked against the current slot at once.
    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.enabled.subscribe()
    }

    /// Whether this is the pool we forge for. Also while the credentials are being replaced.
    pub(crate) fn may_be_ours(&self, pool: &Hash28) -> bool {
        let Ok(credentials) = self.credentials.try_read() else {
            return true;
        };
        credentials.as_ref().is_some_and(|c| c.pool_id == *pool)
    }

    /// The pool this node forges for, `None` while forging is disabled.
    pub(crate) async fn pool_id(&self) -> Option<Hash28> {
        self.credentials.read().await.as_ref().map(|c| c.pool_id)
    }

    /// The credentials to forge and vote with, `None` while forging is disabled.
    pub(crate) async fn credentials(&self) -> Option<Arc<BlockProducerCredentials>> {
        self.credentials.read().await.clone()
    }

    /// How many replacements have started.
    #[cfg(test)]
    pub(crate) fn replacements_started(&self) -> u64 {
        self.requested.load(Ordering::SeqCst)
    }

    /// Start a leadership check: `None` while forging is disabled.
    pub(crate) async fn begin(&self) -> Option<ForgingSession<'_>> {
        let guard = self.credentials.clone().read_owned().await;
        // Read under the lock: a replacement requested from here on waits for
        // this session, and the session can see it.
        let generation = self.requested.load(Ordering::SeqCst);
        let credentials = OwnedRwLockReadGuard::try_map(guard, |c| c.as_deref()).ok()?;
        Some(ForgingSession {
            credentials,
            generation,
            control: self,
        })
    }

    /// Put `new` in force. When this returns, every session of the previous
    /// credentials has ended and none can start.
    pub(crate) async fn replace(&self, new: Option<BlockProducerCredentials>) {
        self.requested.fetch_add(1, Ordering::SeqCst);
        let mut credentials = self.credentials.write().await;
        match &new {
            Some(c) => self.metrics.set_block_producer(&c.pool_id.to_hex()),
            None => self.metrics.clear_block_producer(),
        }
        let enabled = new.is_some();
        *credentials = new.map(Arc::new);
        self.enabled.send_replace(enabled);
    }
}

impl ForgingSession<'_> {
    pub(crate) fn credentials(&self) -> &BlockProducerCredentials {
        &self.credentials
    }

    /// A replacement of the credentials is waiting for this session to end.
    pub(crate) fn superseded(&self) -> bool {
        self.control.requested.load(Ordering::SeqCst) != self.generation
    }
}

/// The credential files named on the command line.
#[derive(Clone, Debug)]
pub(crate) struct CredentialPaths {
    pub(crate) vrf: PathBuf,
    pub(crate) kes: PathBuf,
    pub(crate) opcert: PathBuf,
    /// Optional: a pool without it does not vote on endorser blocks.
    pub(crate) bls: Option<PathBuf>,
}

impl CredentialPaths {
    pub(crate) fn load(&self) -> Result<BlockProducerCredentials> {
        BlockProducerCredentials::load(&self.vrf, &self.kes, &self.opcert, self.bls.as_deref())
    }
}

/// The hashes of the public keys, by which an operator can tell which keys are in use.
pub(crate) fn log_voting_keys(credentials: &BlockProducerCredentials) {
    if !credentials.voting_keys.is_empty() {
        let keys = &credentials.voting_keys;
        info!(
            count = keys.len(),
            ?keys,
            "BLS keys to vote on endorser blocks with"
        );
    }
}

/// The outcome of one reload, cardano-node's three traces.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ForgingUpdate {
    /// `BlockForgingUpdate EnabledBlockForging`.
    Enabled,
    /// `BlockForgingUpdate DisabledBlockForging`.
    Disabled,
    /// `BlockForgingUpdateError`: the forging state is what it was.
    Unchanged,
}

/// Everything `updateBlockForging` works from, fixed at startup.
#[derive(Clone)]
pub(crate) struct ForgingReloader {
    pub(crate) control: Arc<ForgingControl>,
    /// The files named at startup, `None` for a relay.
    pub(crate) paths: Option<CredentialPaths>,
    /// The STARTUP configuration (Haskell's `nc`), never the reloaded one.
    pub(crate) config: NodeConfig,
    pub(crate) config_dir: PathBuf,
    pub(crate) ledger_tip_slot: watch::Receiver<Option<dugite_primitives::time::SlotNo>>,
    pub(crate) slots_per_kes_period: u64,
    pub(crate) max_kes_evolutions: u64,
}

impl ForgingReloader {
    /// One SIGHUP. When it returns [`ForgingUpdate::Disabled`] no leadership
    /// check or forge runs any more, one in progress included.
    pub(crate) async fn reload(&self) -> ForgingUpdate {
        let reloader = self.clone();
        let loaded = tokio::task::spawn_blocking(move || reloader.read_protocol_files())
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("reading the credentials failed: {e}")));
        let credentials = match loaded {
            Ok(credentials) => credentials,
            Err(e) => match e.downcast_ref::<CredentialFileMissing>() {
                Some(missing) => {
                    info!(file = %missing.0.display(), "Forging credential file not found or not readable");
                    None
                }
                None => {
                    error!(
                        forging = self.control.is_enabled(),
                        "Block forging reconfiguration error: {e:#}. \
                         Block forging is not reconfigured"
                    );
                    return ForgingUpdate::Unchanged;
                }
            },
        };

        let Some(credentials) = credentials else {
            self.control.replace(None).await;
            info!(
                "Performing block forging reconfiguration: block forging is disabled. \
                 To enable it, put the credential files in place and send SIGHUP"
            );
            return ForgingUpdate::Disabled;
        };

        log_kes_validity(
            &credentials,
            *self.ledger_tip_slot.borrow(),
            self.slots_per_kes_period,
            self.max_kes_evolutions,
        );
        warn_if_initiator_only(self.config.diffusion_mode);
        log_voting_keys(&credentials);
        let (pool, opcert_seq, kes_period) = (
            credentials.pool_id,
            credentials.opcert_sequence,
            credentials.opcert_kes_period,
        );
        self.control.replace(Some(credentials)).await;
        info!(
            %pool,
            opcert_seq,
            kes_period,
            "Performing block forging reconfiguration: block forging is enabled. \
             To disable it, move, rename or remove a credential file and send SIGHUP"
        );
        ForgingUpdate::Enabled
    }

    /// `mkConsensusProtocol` on the startup configuration, in its order: the
    /// genesis files, the credentials, the checkpoints. The first failure wins,
    /// so an unreadable genesis leaves forging unchanged even when a credential
    /// file is gone, and a missing credential file is seen before a bad
    /// checkpoints file.
    fn read_protocol_files(&self) -> Result<Option<BlockProducerCredentials>> {
        reread_genesis_files(&self.config, &self.config_dir)?;
        let credentials = self.paths.as_ref().map(CredentialPaths::load).transpose()?;
        // Not used, as the genesis files are not: the node keeps those it
        // started with.
        crate::checkpoints::load_configured(
            &self.config_dir,
            self.config.checkpoints_file.as_deref(),
            self.config.checkpoints_file_hash.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!("CheckpointsFile: {e}"))?;
        Ok(credentials)
    }
}

/// Every configured genesis still exists, has its configured hash and decodes.
/// The values are not used: a running node keeps the genesis it started with.
fn reread_genesis_files(config: &NodeConfig, dir: &Path) -> Result<()> {
    use crate::genesis;
    config.validate(dir)?;
    let read = |file: &Option<String>, load: &dyn Fn(&Path) -> Result<()>| match file {
        Some(file) => load(&dir.join(file)).with_context(|| format!("genesis file {file}")),
        None => Ok(()),
    };
    read(&config.byron_genesis_file, &|p| {
        genesis::ByronGenesis::load_with_hash(p).map(drop)
    })?;
    read(&config.shelley_genesis_file, &|p| {
        genesis::ShelleyGenesis::load_with_hash(p).map(drop)
    })?;
    read(&config.alonzo_genesis_file, &|p| {
        genesis::AlonzoGenesis::load_with_hash(p).map(drop)
    })?;
    read(&config.conway_genesis_file, &|p| {
        genesis::ConwayGenesis::load_with_hash(p).map(drop)
    })?;
    super::load_configured_dijkstra_genesis(config, dir).map(drop)
}

/// Warn a block producer whose blocks no relay can fetch. Blocks are pulled, and with
/// `InitiatorOnly` the node does not listen, and tells its peers that it serves nothing on
/// the connections it opens. As a relay cardano-node 11.2.4 refuses to use such a connection
/// (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs` L1710-1712, L1735-1736). It
/// starts a producer in this mode without a word; so do we, but for this line.
pub(crate) fn warn_if_initiator_only(mode: crate::config::DiffusionMode) {
    if mode == crate::config::DiffusionMode::InitiatorOnly {
        warn!(
            "This node has forging keys, but DiffusionMode is InitiatorOnly: relays cannot \
             fetch the blocks it forges. Set DiffusionMode to InitiatorAndResponder and \
             restart the node; keep strangers out with a firewall that lets in only your relays"
        );
    }
}

/// Warn if the operational certificate is not usable at `tip_slot`, or soon will
/// not be. This catches the common misconfiguration of issuing one with
/// `--kes-period 0` instead of the current KES period. Diagnostic only: the
/// forge judges the period at every slot.
pub(crate) fn log_kes_validity(
    creds: &BlockProducerCredentials,
    tip_slot: Option<dugite_primitives::time::SlotNo>,
    slots_per_kes: u64,
    max_kes: u64,
) {
    if let Some(tip) = tip_slot {
        let current_kes_period = tip.0 / slots_per_kes;
        let opcert_kes_period = creds.opcert_kes_period;

        if current_kes_period < opcert_kes_period {
            warn!(
                current_kes_period,
                opcert_kes_period,
                "Operational certificate KES period is in the future — \
                 the certificate is not yet valid. Block forging will fail \
                 until slot {}.",
                opcert_kes_period * slots_per_kes,
            );
        } else {
            let kes_offset = current_kes_period - opcert_kes_period;
            if kes_offset >= max_kes {
                error!(
                    current_kes_period,
                    opcert_kes_period,
                    kes_offset,
                    max_kes_evolutions = max_kes,
                    "KES key is EXPIRED. Offset {} >= max evolutions {}. \
                     Block forging will fail. Generate new KES keys and \
                     reissue the operational certificate with \
                     --kes-period {current_kes_period}.",
                    kes_offset,
                    max_kes,
                );
            } else {
                let remaining = max_kes - kes_offset;
                let remaining_slots = remaining * slots_per_kes;
                info!(
                    current_kes_period,
                    opcert_kes_period,
                    kes_offset,
                    periods_remaining = remaining,
                    "KES key valid — {} of {} evolutions used, \
                     ~{} slots remaining",
                    kes_offset,
                    max_kes,
                    remaining_slots,
                );
                // Warn when fewer than 10 periods remain (~15 days on
                // preview/mainnet with slotsPerKESPeriod=129600).
                if remaining <= 10 {
                    warn!(
                        periods_remaining = remaining,
                        "KES key expiring soon — only {} periods remaining. \
                         Rotate KES keys and reissue the operational \
                         certificate before period {}.",
                        remaining,
                        opcert_kes_period + max_kes,
                    );
                }
            }
        }
    }
}
