//! The topology's `useLedgerAfterSlot`. In a file of its own without `crate::` references: the fuzz
//! target of the topology compiles it beside `topology.rs`.

/// The topology's `useLedgerAfterSlot`, decoded as cardano-node does
/// (ON `orphan-instances/Ouroboros/Network/OrphanInstances.hs` L250-257):
/// a positive slot is `After slot`, `0` is `Always`, a negative value is
/// `DontUseLedgerPeers`, and an absent key is `DontUseLedgerPeers` (L215).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseLedgerPeers {
    /// `DontUseLedgerPeers`.
    Dont,
    /// `UseLedgerPeers Always`.
    Always,
    /// `UseLedgerPeers (After slot)`.
    After(u64),
}

impl UseLedgerPeers {
    /// Decode the topology value.
    pub fn from_topology(use_ledger_after_slot: Option<i64>) -> Self {
        match use_ledger_after_slot {
            None => UseLedgerPeers::Dont,
            Some(s) if s < 0 => UseLedgerPeers::Dont,
            Some(0) => UseLedgerPeers::Always,
            Some(s) => UseLedgerPeers::After(s as u64),
        }
    }

    /// `isLedgerPeersEnabled`.
    pub fn is_enabled(self) -> bool {
        !matches!(self, UseLedgerPeers::Dont)
    }

    /// `getLedgerPeers`' gate (ON `LedgerPeers.hs` L97-113): `Always`
    /// regardless of the slot, `After slot` once the immutable tip is AT a
    /// slot `>= slot`. Origin never passes an `After` gate.
    pub fn ledger_peers_available(self, immutable_tip_slot: Option<u64>) -> bool {
        match (self, immutable_tip_slot) {
            (UseLedgerPeers::Always, _) => true,
            (UseLedgerPeers::After(after), Some(cur)) => cur >= after,
            _ => false,
        }
    }
}
