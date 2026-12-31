//! The certificates of stored blocks, by which the store keeps an endorser block and we fetch it.
//!
//! cardano-node verifies the certificate of a block when the block arrives, by the ledger view that
//! its header was judged by, and only a verified one makes it fetch the endorser block
//! (`checkLeiosCert`, ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`; `focusCertifiedEb`,
//! `LeiosFetch/Decision.hs`: "an unverified claim must not be able to make us track an endorser
//! block"). What a header says of a certificate proves nothing.

use std::time::Duration;

use dugite_primitives::hash::Hash32;
use dugite_storage::CertifyingBlock;
use tracing::{debug, warn};

use super::fetching::blocking;
use super::LeiosNet;

/// How often we look for certificates that nobody has verified.
const JUDGE_EVERY: Duration = Duration::from_secs(1);

impl LeiosNet {
    /// Every second, and beside the decisions on what to fetch, which do not wait for it.
    pub(super) async fn judge_as_they_come(&self) {
        loop {
            let blocks = self.chain_db.read().await.uncertain_certificates();
            self.judge_certificates(blocks).await;
            tokio::time::sleep(JUDGE_EVERY).await;
        }
    }

    /// Verifies the certificates of `blocks` that have not been judged. The endorser block of a
    /// valid one is certified. That stands whatever becomes of the block: a quorum has signed it.
    pub(in crate::node) async fn judge_certificates(&self, blocks: Vec<CertifyingBlock>) {
        let new: Vec<CertifyingBlock> = {
            let mut judged = self.judged.lock();
            judged.retain(|hash| blocks.iter().any(|block| block.hash == *hash));
            let new = blocks.into_iter().filter(|b| !judged.contains(&b.hash));
            new.collect()
        };
        for block in new {
            if let Some(valid) = self.judge_certificate(&block).await {
                self.judged.lock().insert(block.hash);
                if valid {
                    self.certified(block.certifies);
                }
            }
        }
    }

    /// `None` if it cannot be judged yet: our chain has not reached the epoch, or the block cannot
    /// be read.
    async fn judge_certificate(&self, block: &CertifyingBlock) -> Option<bool> {
        let judge = self.shadow.certificate_judge(block.certifies.slot)?;
        let (hash, announcing) = (block.hash, block.announced_by);
        let cbor = match self.chain_db.read().await.get_block(&hash) {
            Ok(cbor) => cbor?,
            Err(e) => {
                warn!(block = %hash, "The certificate of a stored block cannot be read yet: {e}");
                return None;
            }
        };
        let verdict = blocking(move || {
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
