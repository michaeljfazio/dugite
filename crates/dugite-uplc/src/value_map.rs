//! The `value` constant: a multi-asset value as `PlutusCore.Value` holds it.

use std::collections::BTreeMap;

use imbl::OrdMap;

use crate::shared::ByteString;

/// The tokens of one policy.
pub type Tokens = OrdMap<ByteString, i128>;

/// `Map PolicyId (Map TokenName Quantity)`, without empty inner maps or zero
/// amounts.
///
/// The maps are persistent, and as in Haskell the counts that costing and
/// `valueContains` ask for are kept beside them: an insertion, which costs the
/// logarithm of the size, touches no more than that much of the value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValueMap {
    policies: OrdMap<ByteString, Tokens>,
    /// How many policies have that many tokens.
    sizes: OrdMap<usize, usize>,
    total: usize,
    negative: usize,
}

impl ValueMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of policies.
    pub fn len(&self) -> usize {
        self.policies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }

    /// The number of (policy, token) pairs.
    pub fn total(&self) -> usize {
        self.total
    }

    /// The number of tokens of the policy that has the most.
    pub fn max_inner(&self) -> usize {
        self.sizes.get_max().map_or(0, |(size, _)| *size)
    }

    /// The number of negative amounts.
    pub fn negative(&self) -> usize {
        self.negative
    }

    /// The policies in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = (&ByteString, &Tokens)> {
        self.policies.iter()
    }

    pub fn get(&self, policy: &[u8]) -> Option<&Tokens> {
        self.policies.get(policy)
    }

    /// The amount of a token; zero if it is not in the value.
    pub fn amount(&self, policy: &[u8], token: &[u8]) -> i128 {
        self.get(policy)
            .and_then(|tokens| tokens.get(token))
            .copied()
            .unwrap_or(0)
    }

    /// Set the amount of a token; zero removes it.
    pub fn set(&mut self, policy: &ByteString, token: &ByteString, amount: i128) {
        let mut tokens = self.get(policy).cloned().unwrap_or_default();
        let old_size = tokens.len();
        let old = if amount == 0 {
            tokens.remove(&**token)
        } else {
            tokens.insert(token.clone(), amount)
        };
        if amount == 0 && old.is_none() {
            return;
        }
        let new_size = tokens.len();
        if new_size == 0 {
            self.policies.remove(&**policy);
        } else {
            self.policies.insert(policy.clone(), tokens);
        }
        if old_size != new_size {
            self.count_size(old_size, false);
            self.count_size(new_size, true);
        }
        self.total = self.total + new_size - old_size;
        self.negative = self.negative + usize::from(amount < 0)
            - usize::from(old.is_some_and(|amount| amount < 0));
    }

    fn count_size(&mut self, size: usize, more: bool) {
        if size == 0 {
            return;
        }
        let count = self.sizes.get(&size).copied().unwrap_or(0);
        match if more { count + 1 } else { count - 1 } {
            0 => self.sizes.remove(&size),
            count => self.sizes.insert(size, count),
        };
    }

    /// Add a policy with its tokens, all amounts of which are not zero. The
    /// value has no such policy yet.
    pub(crate) fn add_policy(&mut self, policy: ByteString, tokens: Tokens) {
        self.count_size(tokens.len(), true);
        self.total += tokens.len();
        self.negative += tokens.values().filter(|amount| **amount < 0).count();
        if !tokens.is_empty() {
            self.policies.insert(policy, tokens);
        }
    }
}

impl From<BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i128>>> for ValueMap {
    fn from(policies: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i128>>) -> Self {
        let mut value = ValueMap::new();
        for (policy, tokens) in policies {
            let tokens = tokens
                .into_iter()
                .filter(|(_, amount)| *amount != 0)
                .map(|(token, amount)| (ByteString::from(token), amount))
                .collect();
            value.add_policy(policy.into(), tokens);
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn a_value_made_of_a_map_has_no_zeros() {
        let tokens = |amounts: &[i128]| {
            (0u8..)
                .map(|t| vec![t])
                .zip(amounts.iter().copied())
                .collect()
        };
        let map = BTreeMap::from([(vec![1], tokens(&[0, 5])), (vec![2], tokens(&[0]))]);
        let value = ValueMap::from(map);
        assert_eq!((value.len(), value.total(), value.max_inner()), (1, 1, 1));
        assert_eq!(value.amount(&[1], &[1]), 5);
    }

    proptest! {
        /// Whatever is set in whatever order, the value is the map of what is
        /// not zero, and what is kept beside it is what a count finds.
        #[test]
        fn the_counts_are_those_of_the_entries(
            sets in prop::collection::vec((0u8..4, 0u8..4, -2i128..3), 0..40),
        ) {
            let mut value = ValueMap::new();
            let mut model: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i128>> = BTreeMap::new();
            for (policy, token, amount) in sets {
                value.set(&vec![policy].into(), &vec![token].into(), amount);
                let tokens = model.entry(vec![policy]).or_default();
                if amount == 0 {
                    tokens.remove(&vec![token]);
                } else {
                    tokens.insert(vec![token], amount);
                }
                if tokens.is_empty() {
                    model.remove(&vec![policy]);
                }
                let amounts = || model.values().flat_map(BTreeMap::values);
                prop_assert_eq!(value.amount(&[policy], &[token]), amount);
                prop_assert_eq!(value.len(), model.len());
                prop_assert_eq!(value.total(), amounts().count());
                prop_assert_eq!(value.negative(), amounts().filter(|a| **a < 0).count());
                let widest = model.values().map(BTreeMap::len).max().unwrap_or(0);
                prop_assert_eq!(value.max_inner(), widest);
                prop_assert_eq!(&value, &ValueMap::from(model.clone()));
            }
        }
    }
}
