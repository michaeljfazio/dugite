pub mod byron;

use crate::credentials::{Credential, Pointer, StakeReference};
use crate::hash::Hash28;
use crate::network::NetworkId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum AddressError {
    #[error("Invalid address header byte: {0:#04x}")]
    InvalidHeader(u8),
    #[error("Address too short")]
    TooShort,
    #[error("Invalid bech32 encoding: {0}")]
    Bech32Error(String),
    #[error("Invalid Byron address: {0}")]
    InvalidByronAddress(String),
    #[error(
        "Pointer address component is out of range (too many bytes or more bits than its type)"
    )]
    PointerOutOfRange,
    #[error("Reward-account header {0:#04x} is not an output address")]
    RewardHeaderNotAnOutputAddress(u8),
    #[error("Left over bytes after the address: {0}")]
    LeftOverBytes(usize),
}

/// Cardano address (all types)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Address {
    /// Base address: payment + staking credential
    Base(BaseAddress),
    /// Enterprise address: payment credential only (no staking)
    Enterprise(EnterpriseAddress),
    /// Pointer address: payment + stake pointer
    Pointer(PointerAddress),
    /// Reward/stake address (for withdrawals)
    Reward(RewardAddress),
    /// Byron-era bootstrap address
    Byron(ByronAddress),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BaseAddress {
    pub network: NetworkId,
    pub payment: Credential,
    pub stake: Credential,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EnterpriseAddress {
    pub network: NetworkId,
    pub payment: Credential,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PointerAddress {
    pub network: NetworkId,
    pub payment: Credential,
    pub pointer: Pointer,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RewardAddress {
    pub network: NetworkId,
    pub stake: Credential,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByronAddress {
    pub payload: Vec<u8>,
}

impl ByronAddress {
    /// Decode and validate a Byron address from its wire bytes, exactly as
    /// cardano-ledger does (see [`byron::ByronAddressPayload::from_wire_bytes`]
    /// for the rule-by-rule source references). The bytes are kept verbatim.
    pub fn from_wire_bytes(bytes: &[u8]) -> Result<Self, AddressError> {
        byron::ByronAddressPayload::from_wire_bytes(bytes)
            .map_err(|e| AddressError::InvalidByronAddress(e.to_string()))?;
        Ok(ByronAddress {
            payload: bytes.to_vec(),
        })
    }

    /// Decode a Byron address as the BYRON ERA does, and return it in the form
    /// Byron's UTxO stores.
    ///
    /// Inside a Byron block the address decoder is `Cardano.Chain.Common.
    /// Address` `decCBOR` through `decodeCrcProtected` (`Chain/Common/CBOR.hs`
    /// L125-140), whose `enforceSize` is a plain `decodeListLen`: ANY width of
    /// the outer array head is accepted (`98 02 ..`), unlike the Shelley-onwards
    /// `decodeAddr`, which sends only header `0x82` to the Byron decoder
    /// ([`Address::from_bytes`]). The decoded value keeps no raw bytes; Byron's
    /// UTxO stores `serialize'` of it ([`byron::ByronAddressPayload::
    /// canonical_wire_bytes`]), so `payload` here is that canonical form, and a
    /// non-minimal head is gone from the moment the output exists.
    pub fn from_byron_era_wire_bytes(bytes: &[u8]) -> Result<Self, AddressError> {
        let decoded = byron::ByronAddressPayload::from_wire_bytes(bytes)
            .map_err(|e| AddressError::InvalidByronAddress(e.to_string()))?;
        let payload = decoded.canonical_wire_bytes().ok_or_else(|| {
            AddressError::InvalidByronAddress("attribute map cannot be re-encoded".into())
        })?;
        Ok(ByronAddress { payload })
    }

    /// Strictly decode the stored payload. `None` if it is not a well-formed
    /// Byron address (an address built through [`Address::from_bytes`] always
    /// decodes; only a hand-built or injected `payload` can fail here).
    pub fn decode(&self) -> Option<byron::ByronAddressPayload> {
        byron::ByronAddressPayload::from_wire_bytes(&self.payload).ok()
    }

    /// Haskell's `bootstrapAddressAttrsSize` (see
    /// [`byron::ByronAddressPayload::bootstrap_attrs_size`]): the HD payload's
    /// content length plus the bytes of unknown attributes, with no CBOR
    /// framing and no network magic. `None` if the payload cannot be decoded as
    /// a well-formed Byron address.
    ///
    /// Used by the Shelley `OutputBootAddrAttrsTooBig` predicate. Callers must
    /// treat `None` as a failure, not as "small enough".
    pub fn bootstrap_attrs_size(&self) -> Option<usize> {
        self.decode()?.bootstrap_attrs_size()
    }

    /// The network a Byron/bootstrap address is on, as cardano-ledger's `getNetwork`
    /// derives it (`Cardano/Ledger/Address.hs`):
    ///
    /// ```haskell
    /// getNetwork (AddrBootstrap (BootstrapAddress byronAddr)) =
    ///   case Byron.aaNetworkMagic . Byron.attrData . Byron.addrAttributes $ byronAddr of
    ///     Byron.NetworkMainOrStage -> Mainnet
    ///     Byron.NetworkTestnet _ -> Testnet
    /// ```
    ///
    /// `NetworkTestnet` is what an attribute map holding key 2 (the network magic)
    /// decodes to, whatever the magic's value; no key 2 is `NetworkMainOrStage`.
    /// `None` when the payload does not decode as a Byron address, which cardano-ledger
    /// would already have refused at transaction decode.
    pub fn bootstrap_network(&self) -> Option<NetworkId> {
        let payload = self.decode()?;
        // `decode` admitted only a definite map of `Word8` keys to byte strings.
        let mut d = minicbor::Decoder::new(&payload.attributes);
        let n = d.map().ok()??;
        let mut has_magic = false;
        for _ in 0..n {
            has_magic |= d.u8().ok()? == 2;
            d.bytes().ok()?;
        }
        Some(if has_magic {
            NetworkId::Testnet
        } else {
            NetworkId::Mainnet
        })
    }

    /// Whether this is a Byron Redeem (AVVM) address — `addr_type == 2` in the
    /// inner `[ root, attrs, addr_type ]` payload.
    ///
    /// AVVM voucher-redemption transactions spend ONLY redeem-address UTxOs and
    /// are EXEMPT from the Byron minimum-fee rule: Haskell
    /// `Cardano.Chain.UTxO.Validation.validateTxAux` sets `minFee = 0` when
    /// `isRedeemUTxO` holds (all consumed UTxOs are at redeem addresses), so a
    /// fee of 0 is valid for them. Returns `false` if the payload cannot be
    /// decoded (caller treats that as "not redeem", i.e. fee is enforced).
    pub fn is_redeem(&self) -> bool {
        self.decode()
            .is_some_and(|p| p.addr_type == byron::ByronAddrType::Redeem)
    }
}

impl Address {
    /// Decode an address from raw bytes (Shelley or Byron format), tolerating bytes after a
    /// Shelley-family address.
    ///
    /// This is cardano-ledger's pre-Babbage `fromCborBackwardsBothAddr`
    /// (`decodeAddrStateLenientT _ True`, `Cardano/Ledger/Address.hs` `95b369053fd3`
    /// L495-503): the bytes after the address are dropped. From Babbage on (decoder version
    /// 7) the ledger refuses them; use [`Address::from_bytes_rigorous`] there. A Byron
    /// address is always the WHOLE buffer, in either form.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AddressError> {
        Self::decode_prefix(bytes, false).map(|(addr, _)| addr)
    }

    /// Decode an address from raw bytes, refusing any byte after it.
    ///
    /// cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs` `fromCborRigorousBothAddr`
    /// (L479-488) is `decodeAddrStateLenientT isPtrLenient False`, whose `unless isLenient $
    /// ensureBufIsConsumed "Addr" buf` (L672-673, L678-692) fails with "Left over bytes".
    /// `fromCborBothAddr` (L455-470) picks it at decoder version >= 7.
    ///
    /// A pointer is read the lenient, normalised way (decoder versions 7 and 8); see
    /// [`Address::from_bytes_at_decoder_version`] for version 9 and above.
    pub fn from_bytes_rigorous(bytes: &[u8]) -> Result<Self, AddressError> {
        Self::from_bytes_at_decoder_version(bytes, 7)
    }

    /// Decode an `Addr` the way `fromCborBothAddr` does at Haskell decoder `version`
    /// (cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs` L455-470):
    ///
    /// * below 7: bytes after the address are dropped, the pointer is lenient;
    /// * 7 and 8: no byte may follow, the pointer is lenient (`fromCborRigorousBothAddr True`);
    /// * 9 and above: no byte may follow, the pointer is strict (`fromCborRigorousBothAddr
    ///   False`: `decodePtr`, a `Word32` slot in at most 5 varint bytes, `Word16` indices in at
    ///   most 3).
    ///
    /// A lenient pointer (`decodePtrLenient`) reads three unbounded 7-bit varints (the old
    /// `Word64` accumulator, bits shifted out are lost) and `mkPtrNormalized` replaces the whole
    /// pointer by `(0, 0, 0)` when the slot exceeds `Word32` or an index exceeds `Word16`.
    pub fn from_bytes_at_decoder_version(bytes: &[u8], version: u8) -> Result<Self, AddressError> {
        let (addr, consumed) = Self::decode_prefix(bytes, version >= 9)?;
        if version >= 7 && consumed != bytes.len() {
            return Err(AddressError::LeftOverBytes(bytes.len() - consumed));
        }
        Ok(addr)
    }

    /// The address at the start of `bytes` and how many bytes it occupies.
    fn decode_prefix(bytes: &[u8], strict_ptr: bool) -> Result<(Self, usize), AddressError> {
        if bytes.is_empty() {
            return Err(AddressError::TooShort);
        }

        let header = bytes[0];

        // cardano-ledger rev 95b369053fd3, `Cardano/Ledger/Address.hs`:
        // `isByronAddress = (== headerByron)` with `headerByron = 0b10000010`
        // (L549-556), and `decodeAddrStateLenientT` (L655-663) sends exactly
        // that header to `decodeBootstrapAddress`, which decodes the WHOLE
        // buffer as a CRC-protected Byron address (L700-703). Every other
        // header with bit 7 set fails `headerNonShelleyBits` (L555, L663), so
        // `0x83`, `0x80` and the `0b1000` nibble are NOT Byron addresses.
        if header == 0x82 {
            return Ok((
                Address::Byron(ByronAddress::from_wire_bytes(bytes)?),
                bytes.len(),
            ));
        }

        let addr_type = (header >> 4) & 0x0F;
        let network_id =
            NetworkId::from_u8(header & 0x0F).ok_or(AddressError::InvalidHeader(header))?;

        match addr_type {
            // Base addresses (types 0-3)
            0b0000..=0b0011 => {
                if bytes.len() < 57 {
                    return Err(AddressError::TooShort);
                }
                let payment = decode_credential(addr_type & 0b01, &bytes[1..29])?;
                let stake = decode_credential((addr_type >> 1) & 0b01, &bytes[29..57])?;
                Ok((
                    Address::Base(BaseAddress {
                        network: network_id,
                        payment,
                        stake,
                    }),
                    57,
                ))
            }
            // Pointer addresses (types 4-5)
            0b0100..=0b0101 => {
                if bytes.len() < 29 {
                    return Err(AddressError::TooShort);
                }
                let payment = decode_credential(addr_type & 0b01, &bytes[1..29])?;
                let (pointer, used) = decode_pointer(&bytes[29..], strict_ptr)?;
                Ok((
                    Address::Pointer(PointerAddress {
                        network: network_id,
                        payment,
                        pointer,
                    }),
                    29 + used,
                ))
            }
            // Enterprise addresses (types 6-7)
            0b0110..=0b0111 => {
                if bytes.len() < 29 {
                    return Err(AddressError::TooShort);
                }
                let payment = decode_credential(addr_type & 0b01, &bytes[1..29])?;
                Ok((
                    Address::Enterprise(EnterpriseAddress {
                        network: network_id,
                        payment,
                    }),
                    29,
                ))
            }
            // Reward addresses (types 14-15)
            0b1110 | 0b1111 => {
                if bytes.len() < 29 {
                    return Err(AddressError::TooShort);
                }
                let stake = decode_credential(addr_type & 0b01, &bytes[1..29])?;
                Ok((
                    Address::Reward(RewardAddress {
                        network: network_id,
                        stake,
                    }),
                    29,
                ))
            }
            _ => Err(AddressError::InvalidHeader(header)),
        }
    }

    /// Serialize address to bytes
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Address::Base(addr) => {
                let payment_bit = credential_type_bit(&addr.payment);
                let stake_bit = credential_type_bit(&addr.stake);
                let header = (stake_bit << 5) | (payment_bit << 4) | addr.network.to_u8();
                let mut bytes = vec![header];
                bytes.extend_from_slice(addr.payment.to_hash().as_bytes());
                bytes.extend_from_slice(addr.stake.to_hash().as_bytes());
                bytes
            }
            Address::Enterprise(addr) => {
                let payment_bit = credential_type_bit(&addr.payment);
                let header = (0b0110 | payment_bit) << 4 | addr.network.to_u8();
                let mut bytes = vec![header];
                bytes.extend_from_slice(addr.payment.to_hash().as_bytes());
                bytes
            }
            Address::Reward(addr) => {
                let stake_bit = credential_type_bit(&addr.stake);
                let header = (0b1110 | stake_bit) << 4 | addr.network.to_u8();
                let mut bytes = vec![header];
                bytes.extend_from_slice(addr.stake.to_hash().as_bytes());
                bytes
            }
            Address::Pointer(addr) => {
                let payment_bit = credential_type_bit(&addr.payment);
                let header = (0b0100 | payment_bit) << 4 | addr.network.to_u8();
                let mut bytes = vec![header];
                bytes.extend_from_slice(addr.payment.to_hash().as_bytes());
                bytes.extend(encode_variable_length(addr.pointer.slot));
                bytes.extend(encode_variable_length(addr.pointer.tx_index));
                bytes.extend(encode_variable_length(addr.pointer.cert_index));
                bytes
            }
            Address::Byron(addr) => addr.payload.clone(),
        }
    }

    pub fn network_id(&self) -> Option<NetworkId> {
        match self {
            Address::Base(a) => Some(a.network),
            Address::Enterprise(a) => Some(a.network),
            Address::Pointer(a) => Some(a.network),
            Address::Reward(a) => Some(a.network),
            Address::Byron(_) => None,
        }
    }

    /// cardano-ledger's `getNetwork`: the network every address kind is on,
    /// Byron/bootstrap addresses included (see [`ByronAddress::bootstrap_network`]).
    /// Unlike [`Self::network_id`] this is `Some` for a Byron address, and `None`
    /// only for one whose payload cannot be read.
    pub fn ledger_network(&self) -> Option<NetworkId> {
        match self {
            Address::Byron(b) => b.bootstrap_network(),
            other => other.network_id(),
        }
    }

    pub fn payment_credential(&self) -> Option<&Credential> {
        match self {
            Address::Base(a) => Some(&a.payment),
            Address::Enterprise(a) => Some(&a.payment),
            Address::Pointer(a) => Some(&a.payment),
            Address::Reward(_) => None,
            Address::Byron(_) => None,
        }
    }

    pub fn stake_reference(&self) -> StakeReference {
        match self {
            Address::Base(a) => StakeReference::StakeCredential(a.stake.clone()),
            Address::Pointer(a) => StakeReference::Pointer(a.pointer),
            _ => StakeReference::Null,
        }
    }
}

fn credential_type_bit(cred: &Credential) -> u8 {
    match cred {
        Credential::VerificationKey(_) => 0,
        Credential::Script(_) => 1,
    }
}

fn decode_credential(type_bit: u8, bytes: &[u8]) -> Result<Credential, AddressError> {
    if bytes.len() < 28 {
        return Err(AddressError::TooShort);
    }
    let mut hash = [0u8; 28];
    hash.copy_from_slice(&bytes[..28]);
    let h = Hash28::from_bytes(hash);
    match type_bit {
        0 => Ok(Credential::VerificationKey(h)),
        1 => Ok(Credential::Script(h)),
        _ => Err(AddressError::InvalidHeader(type_bit)),
    }
}

fn decode_pointer(bytes: &[u8], strict: bool) -> Result<(Pointer, usize), AddressError> {
    if strict {
        // `decodePtr` (`Address.hs` L773-777): `Ptr <$> decodeVariableLengthWord32 <*>
        // decodeVariableLengthWord16 <*> decodeVariableLengthWord16`.
        let (slot, n1) = decode_bounded_varint(bytes, 5, 0xF0)?;
        let (tx_index, n2) = decode_bounded_varint(&bytes[n1..], 3, 0xFC)?;
        let (cert_index, n3) = decode_bounded_varint(&bytes[n1 + n2..], 3, 0xFC)?;
        return Ok((
            Pointer {
                slot,
                tx_index,
                cert_index,
            },
            n1 + n2 + n3,
        ));
    }
    // `decodePtrLenient` (L783-789) then `mkPtrNormalized` (`Credential.hs` L279-286).
    let (slot, n1) = decode_variable_length(bytes).ok_or(AddressError::TooShort)?;
    let (tx_index, n2) = decode_variable_length(&bytes[n1..]).ok_or(AddressError::TooShort)?;
    let (cert_index, n3) =
        decode_variable_length(&bytes[n1 + n2..]).ok_or(AddressError::TooShort)?;
    let pointer = if slot > u64::from(u32::MAX)
        || tx_index > u64::from(u16::MAX)
        || cert_index > u64::from(u16::MAX)
    {
        Pointer {
            slot: 0,
            tx_index: 0,
            cert_index: 0,
        }
    } else {
        Pointer {
            slot,
            tx_index,
            cert_index,
        }
    };
    Ok((pointer, n1 + n2 + n3))
}

/// `decodeVariableLengthWord32` / `Word16` (`Address.hs` L832-870): 7-bit groups, most
/// significant first, the high bit marking a continuation. At most `max_bytes` bytes (a
/// continuation bit on the last one is "too many bytes"), and a `max_bytes`-byte encoding must
/// start with `0b1000_xxxx` (`mask` 0xF0, 5 bytes) / `0b1000_00xx` (`mask` 0xFC, 3 bytes), the
/// "More than 32/16bits was supplied" check, so no bit above the type's width is set. Shorter
/// encodings carry no such check, and leading `0x80` groups are legal.
fn decode_bounded_varint(
    bytes: &[u8],
    max_bytes: usize,
    mask: u8,
) -> Result<(u64, usize), AddressError> {
    let mut result: u64 = 0;
    for i in 0..max_bytes {
        let byte = *bytes.get(i).ok_or(AddressError::TooShort)?;
        result = (result << 7) | u64::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            if i + 1 == max_bytes && bytes[0] & mask != 0x80 {
                return Err(AddressError::PointerOutOfRange);
            }
            return Ok((result, i + 1));
        }
    }
    Err(AddressError::PointerOutOfRange)
}

fn decode_variable_length(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut result: u64 = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        result = (result << 7) | (byte & 0x7F) as u64;
        if byte & 0x80 == 0 {
            return Some((result, i + 1));
        }
    }
    None
}

fn encode_variable_length(mut value: u64) -> Vec<u8> {
    if value == 0 {
        return vec![0];
    }
    let mut bytes = Vec::new();
    while value > 0 {
        bytes.push((value & 0x7F) as u8);
        value >>= 7;
    }
    bytes.reverse();
    let last = bytes.len() - 1;
    for b in bytes.iter_mut().take(last) {
        *b |= 0x80;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_hash28(val: u8) -> Hash28 {
        Hash28::from_bytes([val; 28])
    }

    #[test]
    fn test_base_address_roundtrip() {
        let addr = Address::Base(BaseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0xaa)),
            stake: Credential::VerificationKey(make_hash28(0xbb)),
        });
        let bytes = addr.to_bytes();
        assert_eq!(bytes.len(), 57);
        // Header: type 0b0000, network 0x00
        assert_eq!(bytes[0] & 0xF0, 0x00);
        assert_eq!(bytes[0] & 0x0F, 0x00);

        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_base_address_script_credentials() {
        let addr = Address::Base(BaseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(make_hash28(0xcc)),
            stake: Credential::Script(make_hash28(0xdd)),
        });
        let bytes = addr.to_bytes();
        // type=0b0011 (both script), network=1
        assert_eq!(bytes[0], 0x31);
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_enterprise_address_roundtrip() {
        let addr = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0xee)),
        });
        let bytes = addr.to_bytes();
        assert_eq!(bytes.len(), 29);
        // type=0b0110, network=0
        assert_eq!(bytes[0], 0x60);
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_reward_address_roundtrip() {
        let addr = Address::Reward(RewardAddress {
            network: NetworkId::Mainnet,
            stake: Credential::VerificationKey(make_hash28(0xff)),
        });
        let bytes = addr.to_bytes();
        assert_eq!(bytes.len(), 29);
        // type=0b1110, network=1
        assert_eq!(bytes[0], 0xe1);
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_pointer_address_roundtrip() {
        let addr = Address::Pointer(PointerAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0x11)),
            pointer: Pointer {
                slot: 100,
                tx_index: 2,
                cert_index: 0,
            },
        });
        let bytes = addr.to_bytes();
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_pointer_address_large_values() {
        let addr = Address::Pointer(PointerAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(make_hash28(0x22)),
            pointer: Pointer {
                slot: 100_000_000,
                tx_index: 300,
                cert_index: 50,
            },
        });
        let bytes = addr.to_bytes();
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_byron_address() {
        // A real mainnet Byron address (Ae2... base58, no attributes).
        let byron_bytes = hex::decode(MAINNET_AE2_HEX).unwrap();
        let addr = Address::from_bytes(&byron_bytes).unwrap();
        match addr {
            Address::Byron(b) => assert_eq!(b.payload, byron_bytes),
            other => panic!("Expected Byron, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_address_error() {
        assert!(Address::from_bytes(&[]).is_err());
    }

    #[test]
    fn test_too_short_base_address() {
        // Base address needs 57 bytes, provide only 30
        let mut bytes = vec![0x00]; // type 0, testnet
        bytes.extend_from_slice(&[0xaa; 28]); // payment only, missing stake
        assert!(Address::from_bytes(&bytes).is_err());
    }

    #[test]
    fn test_too_short_enterprise_address() {
        let bytes = vec![0x60, 0xaa]; // type 6, testnet, only 1 byte of hash
        assert!(Address::from_bytes(&bytes).is_err());
    }

    #[test]
    fn test_network_id() {
        let base = Address::Base(BaseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(make_hash28(0)),
            stake: Credential::VerificationKey(make_hash28(0)),
        });
        assert_eq!(base.network_id(), Some(NetworkId::Mainnet));

        let byron = Address::Byron(ByronAddress {
            payload: vec![0x82],
        });
        assert_eq!(byron.network_id(), None);
    }

    #[test]
    fn test_payment_credential() {
        let hash = make_hash28(0xab);
        let addr = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(hash),
        });
        assert_eq!(
            addr.payment_credential(),
            Some(&Credential::VerificationKey(hash))
        );

        let reward = Address::Reward(RewardAddress {
            network: NetworkId::Testnet,
            stake: Credential::VerificationKey(hash),
        });
        assert_eq!(reward.payment_credential(), None);
    }

    #[test]
    fn test_stake_reference() {
        let hash = make_hash28(0xcd);
        let base = Address::Base(BaseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0)),
            stake: Credential::VerificationKey(hash),
        });
        match base.stake_reference() {
            StakeReference::StakeCredential(c) => {
                assert_eq!(c, Credential::VerificationKey(hash));
            }
            other => panic!("Expected StakeCredential, got {other:?}"),
        }

        let enterprise = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0)),
        });
        assert!(matches!(enterprise.stake_reference(), StakeReference::Null));
    }

    #[test]
    fn test_variable_length_encoding_zero() {
        let encoded = encode_variable_length(0);
        assert_eq!(encoded, vec![0]);
        let (decoded, len) = decode_variable_length(&encoded).unwrap();
        assert_eq!(decoded, 0);
        assert_eq!(len, 1);
    }

    #[test]
    fn test_variable_length_encoding_small() {
        let encoded = encode_variable_length(127);
        assert_eq!(encoded, vec![0x7F]);
        let (decoded, len) = decode_variable_length(&encoded).unwrap();
        assert_eq!(decoded, 127);
        assert_eq!(len, 1);
    }

    #[test]
    fn test_variable_length_encoding_two_bytes() {
        let encoded = encode_variable_length(128);
        assert_eq!(encoded, vec![0x81, 0x00]);
        let (decoded, _) = decode_variable_length(&encoded).unwrap();
        assert_eq!(decoded, 128);
    }

    #[test]
    fn test_variable_length_encoding_large() {
        let value = 100_000_000u64;
        let encoded = encode_variable_length(value);
        let (decoded, _) = decode_variable_length(&encoded).unwrap();
        assert_eq!(decoded, value);
    }

    // -----------------------------------------------------------------------
    // Additional address tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_enterprise_address_serialization_roundtrip_script() {
        // Enterprise address with script credential
        let addr = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(make_hash28(0xdd)),
        });
        let bytes = addr.to_bytes();
        assert_eq!(bytes.len(), 29);
        // type=0b0111, network=1 -> 0x71
        assert_eq!(bytes[0], 0x71);
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_base_address_roundtrip_mixed_credentials() {
        // Payment=VK, Stake=Script
        let addr = Address::Base(BaseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0x11)),
            stake: Credential::Script(make_hash28(0x22)),
        });
        let bytes = addr.to_bytes();
        assert_eq!(bytes.len(), 57);
        // type=0b0010 (payment=VK=0, stake=Script=1), network=0 -> 0x20
        assert_eq!(bytes[0], 0x20);
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_reward_address_roundtrip_script() {
        let addr = Address::Reward(RewardAddress {
            network: NetworkId::Testnet,
            stake: Credential::Script(make_hash28(0xcc)),
        });
        let bytes = addr.to_bytes();
        assert_eq!(bytes.len(), 29);
        // type=0b1111, network=0 -> 0xf0
        assert_eq!(bytes[0], 0xf0);
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_network_id_extraction_mainnet() {
        let addr = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(make_hash28(0xaa)),
        });
        assert_eq!(addr.network_id(), Some(NetworkId::Mainnet));

        let bytes = addr.to_bytes();
        // Network ID is in low nibble of header byte
        assert_eq!(bytes[0] & 0x0F, 1); // Mainnet = 1
    }

    #[test]
    fn test_network_id_extraction_testnet() {
        let addr = Address::Base(BaseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0xaa)),
            stake: Credential::VerificationKey(make_hash28(0xbb)),
        });
        assert_eq!(addr.network_id(), Some(NetworkId::Testnet));

        let bytes = addr.to_bytes();
        assert_eq!(bytes[0] & 0x0F, 0); // Testnet = 0
    }

    #[test]
    fn test_byron_address_identification() {
        let byron = Address::from_bytes(&hex::decode(MAINNET_AE2_HEX).unwrap()).unwrap();
        assert!(matches!(byron, Address::Byron(_)));
        assert_eq!(byron.network_id(), None);
        assert_eq!(byron.payment_credential(), None);
    }

    #[test]
    fn test_byron_address_roundtrip() {
        let raw = hex::decode(MAINNET_AE2_HEX).unwrap();
        let addr = Address::from_bytes(&raw).unwrap();
        assert_eq!(addr.to_bytes(), raw);
    }

    // ---------------------------------------------------------------------
    // Strict Byron decode. cardano-ledger rev 95b369053fd3 decodes a Byron
    // address through `decodeBootstrapAddress` (`Address.hs` L700-703) and
    // `decodeCrcProtected` (`Cardano/Chain/Common/CBOR.hs` L125-140).
    // ---------------------------------------------------------------------

    /// Real mainnet address `Ae2tdPwUPEZFRbyhz3cpfC2CumGzNkFBN2L42rcUc2yjQpEkxDbkPodpMAi`.
    const MAINNET_AE2_HEX: &str =
        "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";
    /// Real mainnet Daedalus-era address carrying an HD derivation-path
    /// attribute (`a1 01 581e 581c ..`), lifted from a mainnet Mary block
    /// (`dugite-serialization/tests/test_vectors/mary.hex`).
    const MAINNET_HD_HEX: &str = "82d818584283581c4bb5beb1813d875ef62a2d8fc47674812a361f1834994e9cd5cbf0eda101581e581c9b1771bd305e4a22633e79a9257cf2458a580a65a4647d834268213d001ae8f33c16";
    /// Preprod `nonAvvmBalances` entry from `config/preprod/byron-genesis.json`
    /// (network-magic attribute `{2: h'01'}`).
    const PREPROD_HEX: &str = "82d818582483581c056d8907b4530dabec0ab77456a2b5c7e695150d7534380a8093091ea1024101001ae0af87de";
    /// Preview `nonAvvmBalances` entry from `config/preview/byron-genesis.json`
    /// (network-magic attribute `{2: h'02'}`).
    const PREVIEW_HEX: &str = "82d818582483581c171850d32f1635626a08a10b975cc5fd91956e543a0010750f9f3c09a1024102001a1d725a43";

    #[test]
    fn test_real_byron_addresses_decode() {
        for (name, h) in [
            ("mainnet", MAINNET_AE2_HEX),
            ("mainnet hd payload", MAINNET_HD_HEX),
            ("preprod", PREPROD_HEX),
            ("preview", PREVIEW_HEX),
        ] {
            let raw = hex::decode(h).unwrap();
            let addr = Address::from_bytes(&raw)
                .unwrap_or_else(|e| panic!("real {name} Byron address must decode: {e}"));
            assert_eq!(addr.to_bytes(), raw, "{name}: bytes kept verbatim");
        }
    }

    /// Decode every `nonAvvmBalances` entry of the shipped preprod and preview
    /// Byron genesis files, so a stricter decoder cannot silently stop reading
    /// genesis UTxO.
    #[test]
    fn test_shipped_byron_genesis_addresses_decode() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let mut checked = 0;
        for net in ["preprod", "preview"] {
            let text = std::fs::read_to_string(root.join(net).join("byron-genesis.json")).unwrap();
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            for key in json["nonAvvmBalances"].as_object().unwrap().keys() {
                let raw = bs58::decode(key).into_vec().unwrap();
                Address::from_bytes(&raw)
                    .unwrap_or_else(|e| panic!("{net} genesis address {key} must decode: {e}"));
                // Real addresses are already in the form Byron's UTxO stores.
                let era = ByronAddress::from_byron_era_wire_bytes(&raw).unwrap();
                assert_eq!(era.payload, raw, "{net} genesis address {key} is canonical");
                checked += 1;
            }
        }
        assert_eq!(checked, 16, "8 preprod + 8 preview entries");
    }

    fn assert_rejected(bytes: &[u8], why: &str) {
        assert!(
            Address::from_bytes(bytes).is_err(),
            "{why}: must not decode as an address ({})",
            hex::encode(bytes)
        );
    }

    #[test]
    fn test_byron_decode_rejects_unstructured_bytes() {
        // The bytes from the issue's reproduction: header 0x82 and nothing else.
        assert_rejected(&[0x82, 0x00, 0x01], "82 00 01");
        assert_rejected(&[0x82, 0x01, 0x02, 0x03], "82 01 02 03");
        assert_rejected(&[0x82, 0xd8, 0x18, 0x58], "truncated tag-24");
        assert_rejected(&[0x82], "bare header");
    }

    #[test]
    fn test_byron_decode_rejects_header_0x83_and_nibble_8() {
        // `0x83` and the `0b1000` nibble fail `headerNonShelleyBits`.
        assert_rejected(&[0x83, 0x00, 0x01, 0x02], "0x83");
        let mut with_83 = hex::decode(MAINNET_AE2_HEX).unwrap();
        with_83[0] = 0x83;
        assert_rejected(&with_83, "valid body under a 0x83 header");
        for header in [0x80u8, 0x81, 0x84, 0x8f] {
            let mut bytes = vec![header];
            bytes.extend_from_slice(&[0u8; 56]);
            assert_rejected(&bytes, "type-8 nibble");
        }
    }

    #[test]
    fn test_byron_decode_rejects_flipped_crc() {
        for h in [MAINNET_AE2_HEX, MAINNET_HD_HEX, PREPROD_HEX, PREVIEW_HEX] {
            let good = hex::decode(h).unwrap();
            // Flip a bit in the last CRC byte, then one inside the root.
            for idx in [good.len() - 1, 8] {
                let mut bad = good.clone();
                bad[idx] ^= 0x01;
                assert_rejected(&bad, "flipped bit");
            }
        }
    }

    #[test]
    fn test_byron_decode_rejects_trailing_bytes() {
        for h in [MAINNET_AE2_HEX, PREPROD_HEX] {
            let mut bytes = hex::decode(h).unwrap();
            bytes.push(0x00);
            assert_rejected(&bytes, "one trailing byte");
        }
    }

    /// Wrap `inner` in the outer `[tag24(bytes), crc]` envelope with a CORRECT
    /// checksum, so only the inner structure is under test.
    fn wire(inner: &[u8]) -> Vec<u8> {
        let mut outer = Vec::new();
        let mut oe = minicbor::Encoder::new(&mut outer);
        oe.array(2).unwrap();
        oe.tag(minicbor::data::Tag::new(24)).unwrap();
        oe.bytes(inner).unwrap();
        oe.u32(crc32fast::hash(inner)).unwrap();
        outer
    }

    #[test]
    fn test_byron_decode_rejects_malformed_inner_with_valid_crc() {
        let root = [0xABu8; 28];
        let mk = |root: &[u8], attrs: &[u8], tail: &[u8]| {
            let mut inner = vec![0x83];
            let mut e = minicbor::Encoder::new(&mut inner);
            e.bytes(root).unwrap();
            inner.extend_from_slice(attrs);
            inner.extend_from_slice(tail);
            wire(&inner)
        };
        // Control: a well-formed address with a correct CRC decodes.
        assert!(Address::from_bytes(&mk(&root, &[0xa0], &[0x00])).is_ok());
        // Root of the wrong length.
        assert_rejected(&mk(&[0xAB; 27], &[0xa0], &[0x00]), "27-byte root");
        assert_rejected(&mk(&[0xAB; 29], &[0xa0], &[0x00]), "29-byte root");
        // Address type 1 (script) and anything else but 0 and 2.
        assert_rejected(&mk(&root, &[0xa0], &[0x01]), "addr type 1");
        assert_rejected(&mk(&root, &[0xa0], &[0x03]), "addr type 3");
        assert_rejected(
            &mk(&root, &[0xa0], &[0x18, 0x00]),
            "non-canonical addr type",
        );
        // Bytes after the address type inside the body.
        assert_rejected(&mk(&root, &[0xa0], &[0x00, 0x00]), "trailing byte in body");
        // Indefinite-length attribute map (decodeMapLen at byronProtVer).
        assert_rejected(&mk(&root, &[0xbf, 0xff], &[0x00]), "indefinite map");
        // Duplicate / unordered attribute keys.
        assert_rejected(
            &mk(&root, &[0xa2, 0x02, 0x41, 0x01, 0x02, 0x41, 0x01], &[0x00]),
            "duplicate key",
        );
        assert_rejected(
            &mk(&root, &[0xa2, 0x02, 0x41, 0x01, 0x01, 0x41, 0x01], &[0x00]),
            "descending keys",
        );
        // Network magic (key 2) that is not a canonical Word32.
        assert_rejected(
            &mk(&root, &[0xa1, 0x02, 0x42, 0x18, 0x01], &[0x00]),
            "wide magic",
        );
        assert_rejected(
            &mk(&root, &[0xa1, 0x02, 0x41, 0x40], &[0x00]),
            "magic not a uint",
        );
        // HD payload (key 1) that is not one canonical byte string.
        assert_rejected(
            &mk(&root, &[0xa1, 0x01, 0x41, 0x01], &[0x00]),
            "hd not bytes item",
        );
        // The inner array's head may be WIDER than minimal: the NDC corpus's
        // valid `byron-payload-array-with-a-wide-head` is `98 03 ..`. An
        // indefinite array, a 2- and a 4-element array are refused.
        let body = |head: &[u8], tail: &[u8]| {
            let mut v = head.to_vec();
            v.extend_from_slice(&[0x58, 0x1c]);
            v.extend_from_slice(&root);
            v.extend_from_slice(tail);
            wire(&v)
        };
        assert!(
            Address::from_bytes(&body(&[0x98, 0x03], &[0xa0, 0x00])).is_ok(),
            "wide head is valid"
        );
        assert_rejected(&body(&[0x9f], &[0xa0, 0x00, 0xff]), "indefinite array");
        assert_rejected(&body(&[0x82], &[0xa0]), "array(2) body");
        assert_rejected(&body(&[0x84], &[0xa0, 0x00, 0x00]), "array(4) body");
        // Outer array that is not exactly array(2).
        let mut three = hex::decode(MAINNET_AE2_HEX).unwrap();
        three[0] = 0x83;
        three.push(0x00);
        assert_rejected(&three, "array(3) envelope");
    }

    /// Wide (non-shortest) integer/length encodings, case by case, against the
    /// cardano-ledger rev 95b369053fd3 decoder each one reaches:
    ///
    /// * address type: `AddrSpendingData.hs` L110 `decodeWord8Canonical` (cborg
    ///   canonical: shortest form only) -> `18 00` and `18 02` are REFUSED.
    /// * network magic (key 2): `AddrAttributes.hs` L142
    ///   `decodeFullDecoder .. decodeWord32Canonical` -> wide form REFUSED.
    /// * HD payload (key 1): `AddrAttributes.hs` L138 `decodeFull` of L179
    ///   `decodeBytesCanonical` -> a wide byte-string length head REFUSED.
    /// * inner array head: `decodeCrcProtected` decodes the `(root, attrs,
    ///   type)` tuple with the plain list-length decoder (CBOR.hs L140) and
    ///   the NDC corpus's valid `byron-payload-array-with-a-wide-head` -> wide
    ///   head ACCEPTED.
    /// * outer array head: `enforceSize` (CBOR.hs L127, plain `decodeListLen`)
    ///   -> wide head ACCEPTED by the wrapper decoder (`from_wire_bytes`);
    ///   `Address::from_bytes` still requires header byte `0x82` (Address.hs
    ///   L655-663).
    #[test]
    fn test_byron_wide_encodings_match_the_haskell_decoder() {
        let root = [0xABu8; 28];
        let mk = |attrs: &[u8], tail: &[u8]| {
            let mut inner = vec![0x83, 0x58, 0x1c];
            inner.extend_from_slice(&root);
            inner.extend_from_slice(attrs);
            inner.extend_from_slice(tail);
            wire(&inner)
        };
        // Shortest forms: all accepted (controls).
        assert!(Address::from_bytes(&mk(&[0xa0], &[0x02])).is_ok());
        assert!(Address::from_bytes(&mk(&[0xa1, 0x02, 0x41, 0x01], &[0x00])).is_ok());
        assert!(Address::from_bytes(&mk(&[0xa1, 0x01, 0x42, 0x41, 0xaa], &[0x00])).is_ok());
        // Wide address type: refused (decodeWord8Canonical).
        assert_rejected(&mk(&[0xa0], &[0x18, 0x02]), "wide addr type 2");
        // Wide magic: refused (decodeWord32Canonical).
        assert_rejected(
            &mk(&[0xa1, 0x02, 0x43, 0x19, 0x00, 0x01], &[0x00]),
            "wide magic",
        );
        // Wide HD payload length head: refused (decodeBytesCanonical).
        assert_rejected(
            &mk(&[0xa1, 0x01, 0x43, 0x58, 0x01, 0xaa], &[0x00]),
            "wide hd head",
        );
        // Wide outer array head: the wrapper decoder accepts it.
        let ae2 = hex::decode(MAINNET_AE2_HEX).unwrap();
        let mut wide_outer = vec![0x98, 0x02];
        wide_outer.extend_from_slice(&ae2[1..]);
        assert!(byron::ByronAddressPayload::from_wire_bytes(&wide_outer).is_ok());
        assert_rejected(&wide_outer, "from_bytes needs header 0x82");
    }

    /// Byron-era decode (`from_byron_era_wire_bytes`): any outer head width,
    /// and the stored form is Haskell's `serialize'` of the decoded address
    /// (`toCompactAddress`): minimal heads everywhere, CRC recomputed.
    #[test]
    fn test_byron_era_decode_stores_the_canonical_reencoding() {
        let canonical = hex::decode(MAINNET_AE2_HEX).unwrap();
        // Already minimal: identity.
        let same = ByronAddress::from_byron_era_wire_bytes(&canonical).unwrap();
        assert_eq!(same.payload, canonical);

        // Wide outer head `98 02`: accepted in the Byron era, stored minimal.
        let mut wide_outer = vec![0x98, 0x02];
        wide_outer.extend_from_slice(&canonical[1..]);
        assert!(Address::from_bytes(&wide_outer).is_err());
        assert_eq!(
            ByronAddress::from_byron_era_wire_bytes(&wide_outer)
                .unwrap()
                .payload,
            canonical
        );

        // Wide INNER array head (`98 03`) and wide attribute map head (`b8 01`):
        // the body is re-encoded, so the CRC changes with it.
        let root = [0xABu8; 28];
        let mut inner = vec![0x98, 0x03, 0x58, 0x1c];
        inner.extend_from_slice(&root);
        inner.extend_from_slice(&[0xb8, 0x01, 0x02, 0x41, 0x01, 0x00]);
        let wide_inner = wire(&inner);
        let mut min_inner = vec![0x83, 0x58, 0x1c];
        min_inner.extend_from_slice(&root);
        min_inner.extend_from_slice(&[0xa1, 0x02, 0x41, 0x01, 0x00]);
        let got = ByronAddress::from_byron_era_wire_bytes(&wide_inner).unwrap();
        assert_eq!(got.payload, wire(&min_inner));
        assert_ne!(got.payload, wide_inner);

        // Still strict about everything Haskell refuses.
        assert!(ByronAddress::from_byron_era_wire_bytes(&[0x82, 0x00, 0x01]).is_err());
        let mut flipped = canonical.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(ByronAddress::from_byron_era_wire_bytes(&flipped).is_err());
    }

    #[test]
    fn test_byron_unknown_attribute_keys_are_kept() {
        // Unknown keys carry opaque byte strings and are NOT an error
        // (`Attributes.hs` keeps them in `attrRemain`).
        let mut inner = vec![0x83];
        let mut e = minicbor::Encoder::new(&mut inner);
        e.bytes(&[0xCD; 28]).unwrap();
        inner.extend_from_slice(&[0xa1, 0x07, 0x43, 0x01, 0x02, 0x03, 0x00]);
        let raw = wire(&inner);
        let addr = Address::from_bytes(&raw).unwrap();
        let Address::Byron(b) = addr else {
            panic!("expected Byron")
        };
        // Haskell `unknownAttributesLength`: the 3 content bytes, not the 6-byte map.
        assert_eq!(b.bootstrap_attrs_size(), Some(3));
    }

    #[test]
    fn test_invalid_address_type() {
        // Type nibble 0b1001 (9) is not a valid Shelley address type
        let mut bytes = vec![0x90]; // type 9, network 0
        bytes.extend_from_slice(&[0u8; 56]);
        let result = Address::from_bytes(&bytes);
        assert!(result.is_err());
    }

    #[test]
    fn test_pointer_address_zero_values() {
        let addr = Address::Pointer(PointerAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(make_hash28(0x33)),
            pointer: Pointer {
                slot: 0,
                tx_index: 0,
                cert_index: 0,
            },
        });
        let bytes = addr.to_bytes();
        let decoded = Address::from_bytes(&bytes).unwrap();
        assert_eq!(addr, decoded);
    }

    #[test]
    fn test_all_address_types_stake_reference() {
        let hash = make_hash28(0x55);

        // Reward address has Null stake reference
        let reward = Address::Reward(RewardAddress {
            network: NetworkId::Testnet,
            stake: Credential::VerificationKey(hash),
        });
        assert!(matches!(reward.stake_reference(), StakeReference::Null));

        // Byron address has Null stake reference
        let byron = Address::Byron(ByronAddress {
            payload: vec![0x82],
        });
        assert!(matches!(byron.stake_reference(), StakeReference::Null));

        // Pointer address has Pointer stake reference
        let pointer = Address::Pointer(PointerAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(hash),
            pointer: Pointer {
                slot: 42,
                tx_index: 1,
                cert_index: 0,
            },
        });
        match pointer.stake_reference() {
            StakeReference::Pointer(p) => {
                assert_eq!(p.slot, 42);
                assert_eq!(p.tx_index, 1);
                assert_eq!(p.cert_index, 0);
            }
            other => panic!("Expected Pointer, got {other:?}"),
        }
    }

    // ---------------------------------------------------------------------
    // `bootstrap_attrs_size` — used by `OutputBootAddrAttrsTooBig`.
    //
    // cardano-ledger rev 95b369053fd3 `bootstrapAddressAttrsSize`:
    //   maybe 0 payloadLen derivationPath + unknownAttributesLength attrs
    // i.e. the HD payload's CONTENT length plus the content lengths of the
    // unknown attributes; no CBOR framing, no network magic.
    // ---------------------------------------------------------------------

    /// A Byron address `[ root, { key => bytes(value) ... }, 0 ]` with the
    /// given `(key, value)` attribute entries (keys strictly increasing).
    fn addr_with_attrs(entries: &[(u8, Vec<u8>)]) -> ByronAddress {
        let mut inner = Vec::new();
        let mut e = minicbor::Encoder::new(&mut inner);
        e.array(3).unwrap();
        e.bytes(&[0u8; 28]).unwrap();
        e.map(entries.len() as u64).unwrap();
        for (k, v) in entries {
            e.u8(*k).unwrap();
            e.bytes(v).unwrap();
        }
        e.u8(0).unwrap(); // AddrType::PubKey
        ByronAddress::from_wire_bytes(&wire(&inner)).expect("well-formed Byron address")
    }

    /// Attribute key 1 holds `serialize (HDAddressPayload bs)`: a CBOR byte
    /// string, itself carried as the attribute's byte string.
    fn hd_entry(hd_len: usize) -> (u8, Vec<u8>) {
        let mut v = Vec::new();
        minicbor::Encoder::new(&mut v)
            .bytes(&vec![0xAAu8; hd_len])
            .unwrap();
        (1, v)
    }

    #[test]
    fn test_bootstrap_attrs_size_unknown_attribute_counts_content_bytes() {
        // map(1) | key 3 | bytes(10) serialises to 13 bytes, but Haskell counts
        // the 10 content bytes only.
        assert_eq!(
            addr_with_attrs(&[(3, vec![0xAA; 10])]).bootstrap_attrs_size(),
            Some(10)
        );
        // 100 content bytes (the serialized map is 104).
        assert_eq!(
            addr_with_attrs(&[(3, vec![0xAA; 100])]).bootstrap_attrs_size(),
            Some(100)
        );
    }

    #[test]
    fn test_bootstrap_attrs_size_hd_payload_counts_inner_content() {
        // A 60-byte HD payload: the attribute's value is 62 bytes (CBOR head
        // 0x58 0x3c + 60) and the map is 66 bytes. Haskell counts 60.
        let size = |n: usize| addr_with_attrs(&[hd_entry(n)]).bootstrap_attrs_size();
        assert_eq!(size(0), Some(0));
        assert_eq!(size(23), Some(23)); // one-byte head
        assert_eq!(size(24), Some(24)); // two-byte head
        assert_eq!(size(60), Some(60));
        assert_eq!(size(64), Some(64));
        assert_eq!(size(65), Some(65));
        assert_eq!(size(300), Some(300)); // three-byte head
    }

    #[test]
    fn test_bootstrap_attrs_size_sums_hd_and_unknown_and_ignores_magic() {
        let magic = (2u8, vec![0x02]); // key 2: network magic, never counted
        let a = addr_with_attrs(&[hd_entry(30), magic.clone(), (7, vec![0xBB; 5])]);
        assert_eq!(a.bootstrap_attrs_size(), Some(35));
        // Unknown keys on either side of the HD key all count.
        let b = addr_with_attrs(&[(0, vec![0xCC; 4]), hd_entry(30), (9, vec![0xDD; 2])]);
        assert_eq!(b.bootstrap_attrs_size(), Some(36));
        // Magic alone costs nothing.
        assert_eq!(addr_with_attrs(&[magic]).bootstrap_attrs_size(), Some(0));
    }

    #[test]
    fn test_bootstrap_attrs_size_empty_attributes() {
        let mut inner = Vec::new();
        let mut e = minicbor::Encoder::new(&mut inner);
        e.array(3).unwrap();
        e.bytes(&[0u8; 28]).unwrap();
        e.map(0).unwrap();
        e.u8(0).unwrap();

        let addr = ByronAddress {
            payload: wire(&inner),
        };
        assert_eq!(addr.bootstrap_attrs_size(), Some(0));
    }

    #[test]
    fn test_bootstrap_attrs_size_undecodable_is_none() {
        let addr = ByronAddress {
            payload: vec![0x82, 0x00, 0x01],
        };
        assert_eq!(addr.bootstrap_attrs_size(), None);
    }

    /// Build a Byron address `[ root(28B), attrs(empty), addr_type ]`, either
    /// wrapped in the outer CRC-protected envelope (`wrapped`) or as the bare
    /// inner body.
    fn byron_payload(addr_type: u32, wrapped: bool) -> Vec<u8> {
        let mut inner = Vec::new();
        let mut e = minicbor::Encoder::new(&mut inner);
        e.array(3).unwrap();
        e.bytes(&[0xABu8; 28]).unwrap();
        e.map(0).unwrap();
        e.u32(addr_type).unwrap();
        if wrapped {
            wire(&inner)
        } else {
            inner
        }
    }

    #[test]
    fn test_is_redeem_addr_type_2() {
        assert!(ByronAddress {
            payload: byron_payload(2, true)
        }
        .is_redeem());
    }

    #[test]
    fn test_is_redeem_false_for_pubkey_and_invalid_types() {
        // addr_type 0 (PubKey) is a valid non-redeem address; type 1 is not a
        // valid Byron address at all, so it is not redeem either.
        for t in [0u32, 1] {
            assert!(!ByronAddress {
                payload: byron_payload(t, true)
            }
            .is_redeem());
        }
        assert!(ByronAddress::from_wire_bytes(&byron_payload(0, true)).is_ok());
        assert!(ByronAddress::from_wire_bytes(&byron_payload(1, true)).is_err());
    }

    #[test]
    fn test_is_redeem_false_for_undecodable_payload() {
        // Garbage, or a bare inner body with no envelope, is not a Byron
        // address and so is not redeem (fee enforced).
        assert!(!ByronAddress {
            payload: vec![0u8; 32]
        }
        .is_redeem());
        assert!(!ByronAddress { payload: vec![] }.is_redeem());
        assert!(!ByronAddress {
            payload: byron_payload(2, false)
        }
        .is_redeem());
    }

    /// `getNetwork` of a bootstrap address (`Cardano/Ledger/Address.hs` L173-178):
    /// key 2 in the attribute map is `NetworkTestnet _` whatever it holds, no key 2
    /// is `NetworkMainOrStage`; a payload that is not `[root, attrs, type]` has none.
    #[test]
    fn bootstrap_network_follows_the_network_magic_attribute() {
        use byron::{ByronAddrType, ByronAddressPayload};
        let addr = |attributes: &[u8]| {
            let payload = ByronAddressPayload {
                addr_type: ByronAddrType::PubKey,
                root: [0x5A; 28],
                attributes: attributes.to_vec(),
            }
            .to_wire_bytes();
            // The address must be one the strict decoder admits.
            assert!(ByronAddress {
                payload: payload.clone()
            }
            .decode()
            .is_some());
            Address::Byron(ByronAddress { payload })
        };
        // {} ; {2: h'01'} ; {1: h'41aa', 2: h'02'} ; {1: h'41aa'} ; {2: h'1a2d964a09'}
        assert_eq!(addr(&[0xa0]).ledger_network(), Some(NetworkId::Mainnet));
        assert_eq!(
            addr(&[0xa1, 0x02, 0x41, 0x01]).ledger_network(),
            Some(NetworkId::Testnet)
        );
        assert_eq!(
            addr(&[0xa2, 0x01, 0x42, 0x41, 0xaa, 0x02, 0x41, 0x02]).ledger_network(),
            Some(NetworkId::Testnet)
        );
        assert_eq!(
            addr(&[0xa1, 0x01, 0x42, 0x41, 0xaa]).ledger_network(),
            Some(NetworkId::Mainnet)
        );
        // The value is not read: the mainnet magic under key 2 is still `NetworkTestnet _`.
        assert_eq!(
            addr(&[0xa1, 0x02, 0x45, 0x1a, 0x2d, 0x96, 0x4a, 0x09]).ledger_network(),
            Some(NetworkId::Testnet)
        );
        // A payload the strict decoder refuses has no network (skipped, not refused).
        assert_eq!(
            Address::Byron(ByronAddress {
                payload: vec![0xff]
            })
            .ledger_network(),
            None
        );
    }
}
