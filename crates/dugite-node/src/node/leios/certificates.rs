//! The certificates of stored blocks that wait for the endorser block they certify.
//!
//! cardano-node verifies the certificate of a block when the block arrives, by the ledger view that
//! its header was judged by, and only a verified one makes it fetch the endorser block
//! (`checkLeiosCert`, ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`; `focusCertifiedEb`,
//! `LeiosFetch/Decision.hs`: "an unverified claim must not be able to make us track an endorser
//! block"). What a header says of a certificate proves nothing.

use dugite_primitives::hash::Hash32;
use dugite_storage::ParkedBlock;
use tracing::{debug, warn};

use super::fetching::blocking;
use super::LeiosNet;

impl LeiosNet {
    /// Verifies the certificates of the parked blocks that have not been judged. The endorser
    /// block of a valid one is certified. That stands whatever becomes of the block: a quorum has
    /// signed it.
    pub(super) async fn judge_certificates(&self, parked: Vec<ParkedBlock>) {
        let new: Vec<ParkedBlock> = {
            let mut judged = self.judged.lock();
            judged.retain(|hash| parked.iter().any(|block| block.hash == *hash));
            let new = parked.into_iter().filter(|b| !judged.contains(&b.hash));
            new.collect()
        };
        for block in new {
            if let Some(valid) = self.judge_certificate(&block).await {
                self.judged.lock().insert(block.hash);
                if valid {
                    self.certified(block.awaits);
                }
            }
        }
    }

    /// `None` if it cannot be judged yet: our chain has not reached the epoch.
    async fn judge_certificate(&self, block: &ParkedBlock) -> Option<bool> {
        let judge = self.shadow.certificate_judge(block.awaits.slot)?;
        let stored = self.chain_db.read().await.get_block(&block.hash);
        let (hash, announcing) = (block.hash, block.announced_by);
        let verdict = blocking(move || {
            let cbor = stored.map_err(|e| e.to_string())?;
            let cbor = cbor.ok_or("it is no longer stored")?;
            let block = dugite_serialization::decode_block(&cbor).map_err(|e| e.to_string())?;
            let certificate = block.dijkstra.and_then(|certs| certs.leios);
            let certificate = certificate.ok_or("it has none")?;
            judge(&announcing, &certificate).map_err(|e| e.to_string())
        });
        let verdict: Result<(), String> = verdict.await;
        match &verdict {
            Ok(()) => debug!(block = %hash, "The certificate of a stored block is valid"),
            Err(why) => warn!(
                block = %hash,
                "The certificate of a stored block does not make us fetch its endorser block: {why}"
            ),
        }
        Some(verdict.is_ok())
    }
}

/// Judges the certificate for the block with this header.
pub(crate) type Judge = Box<
    dyn FnOnce(
            &Hash32,
            &dugite_primitives::block::LeiosCert,
        ) -> Result<(), dugite_crypto::leios::CertificateError>
        + Send,
>;
