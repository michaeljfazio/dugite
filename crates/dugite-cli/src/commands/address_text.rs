//! Addresses on the command line, as cardano-api reads them.
//!
//! Shelley addresses are bech32 (not bech32m) with the prefix of their network, Byron addresses are
//! base58. Stake addresses alone are read by [`StakeAddress`].

use super::key_file::bech32_strict;
use super::stake_address_info::StakeAddress;
use anyhow::{anyhow, Result};
use dugite_primitives::address::{Address, ByronAddress};

/// The decoder of the Conway ledger: the exact length, and a pointer within its bounds.
const DECODER_VERSION: u8 = 9;

/// An address that an output can have. `option` is named in the error.
pub(super) fn payment_address(option: &str, text: &str) -> Result<Address> {
    shelley(text)
        .or_else(|| byron(text))
        .ok_or_else(|| anyhow!("{option}: invalid address: {text}"))
}

/// The same without Byron addresses.
pub(super) fn shelley_payment_address(option: &str, text: &str) -> Result<Address> {
    shelley(text).ok_or_else(|| anyhow!("{option}: invalid address: {text}"))
}

/// A payment address or a stake address.
pub(super) fn any_address(option: &str, text: &str) -> Result<Address> {
    if let Ok(stake) = StakeAddress::parse(text) {
        return Ok(Address::from_bytes(&stake.to_bytes())?);
    }
    payment_address(option, text)
}

fn shelley(text: &str) -> Option<Address> {
    let (prefix, bytes) = bech32_strict(text)?;
    let address = Address::from_bytes_at_decoder_version(&bytes, DECODER_VERSION).ok()?;
    if matches!(address, Address::Reward(_) | Address::Byron(_)) {
        return None;
    }
    (prefix == address.network_id()?.bech32_hrp_addr()).then_some(address)
}

fn byron(text: &str) -> Option<Address> {
    let bytes = bs58::decode(text).into_vec().ok()?;
    // `decodeAddr` sends only this head to the Byron decoder, which keeps the value and not the
    // bytes: other lengths of the heads inside are taken, and written in their shortest form.
    if bytes.first() != Some(&0x82) {
        return None;
    }
    let address = ByronAddress::from_byron_era_wire_bytes(&bytes).ok()?;
    Some(Address::Byron(address))
}
