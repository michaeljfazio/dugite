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
    /// How many negative amounts a policy has, if any.
    negative_of: OrdMap<ByteString, usize>,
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

    /// Whether each amount in `other` is at most the one here; neither has
    /// negative amounts. As in Haskell (`valueContains`, `isSubmapOfBy`) the
    /// sizes are compared before any entry. `visit` is called for each token
    /// that is looked up.
    pub(crate) fn contains(&self, other: &ValueMap, mut visit: impl FnMut()) -> bool {
        self.total >= other.total
            && self.len() >= other.len()
            && other.iter().all(|(policy, tokens)| {
                self.get(policy).is_some_and(|ours| {
                    ours.len() >= tokens.len()
                        && tokens.iter().all(|(token, amount)| {
                            visit();
                            ours.get(token).is_some_and(|ours| ours >= amount)
                        })
                })
            })
    }

    /// The sum of two values; None if an amount leaves the range of `i128`.
    /// Either order gives the same, so the smaller value is walked: `visit` is
    /// called for each of its tokens.
    pub(crate) fn union(self, other: ValueMap, mut visit: impl FnMut()) -> Option<ValueMap> {
        let (mut sum, smaller) = if self.total < other.total {
            (other, self)
        } else {
            (self, other)
        };
        for (policy, tokens) in smaller.iter() {
            for (token, amount) in tokens {
                visit();
                let amount = sum.amount(policy, token).checked_add(*amount)?;
                sum.set(policy, token, amount);
            }
        }
        Some(sum)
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
        let (was, is) = (old.is_some_and(|amount| amount < 0), amount < 0);
        if was != is {
            let count = self.negative_of.get(&**policy).copied().unwrap_or(0);
            let count = if is { count + 1 } else { count - 1 };
            self.count_negative(policy, count);
        }
    }

    /// Set the number of negative amounts that a policy has.
    fn count_negative(&mut self, policy: &ByteString, count: usize) {
        let old = if count == 0 {
            self.negative_of.remove(&**policy)
        } else {
            self.negative_of.insert(policy.clone(), count)
        };
        self.negative = self.negative + count - old.unwrap_or(0);
    }

    /// The value with only these policies. The tokens of a policy are shared
    /// and not looked at.
    pub(crate) fn keep(&self, policies: impl Iterator<Item = ByteString>) -> ValueMap {
        let mut kept = ValueMap::new();
        for policy in policies {
            if kept.get(&policy).is_some() {
                continue;
            }
            if let Some((policy, tokens)) = self.policies.get_key_value(&*policy) {
                let negative = self.negative_of.get(&**policy).copied().unwrap_or(0);
                kept.adopt(policy.clone(), tokens.clone(), negative);
            }
        }
        kept
    }

    /// The value without these policies. The tokens of a policy are not looked
    /// at.
    pub(crate) fn without(mut self, policies: impl Iterator<Item = ByteString>) -> ValueMap {
        for policy in policies {
            if let Some(tokens) = self.policies.remove(&*policy) {
                self.count_size(tokens.len(), false);
                self.total -= tokens.len();
                self.count_negative(&policy, 0);
            }
        }
        self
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
        let negative = tokens.values().filter(|amount| **amount < 0).count();
        self.adopt(policy, tokens, negative);
    }

    /// Add a policy that is not there, `negative` of whose amounts are.
    fn adopt(&mut self, policy: ByteString, tokens: Tokens, negative: usize) {
        self.count_size(tokens.len(), true);
        self.total += tokens.len();
        self.count_negative(&policy, negative);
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

    /// A value that cannot hold the other by its sizes alone looks no token
    /// up.
    #[test]
    fn containment_compares_sizes_first() {
        let value = |policies: std::ops::Range<u16>, tokens: u16, amount: i128| {
            let mut value = ValueMap::new();
            for p in policies {
                for t in 0..tokens {
                    let key = |n: u16| ByteString::from(n.to_be_bytes().to_vec());
                    value.set(&key(p), &key(t), amount);
                }
            }
            value
        };
        let check = |a: &ValueMap, b: &ValueMap| {
            let mut visits = 0;
            let answer = a.contains(b, || visits += 1);
            (answer, visits)
        };
        let base = value(0..20, 10, 2);
        assert_eq!(check(&base, &base), (true, 200));
        assert_eq!(check(&base, &value(0..20, 10, 1)), (true, 200));
        assert_eq!(check(&base, &value(0..20, 10, 3)), (false, 1));
        assert_eq!(check(&base, &ValueMap::new()), (true, 0));
        assert_eq!(check(&ValueMap::new(), &base), (false, 0));
        // One token more in all; one policy more; one policy with more tokens.
        let mut more = base.clone();
        more.set(&vec![9].into(), &vec![].into(), 1);
        assert_eq!(check(&base, &more), (false, 0));
        assert_eq!(check(&value(0..1, 200, 1), &value(0..2, 1, 1)), (false, 0));
        let mut spread = value(0..1, 5, 9);
        spread.set(&vec![9].into(), &vec![].into(), 1);
        assert_eq!(check(&spread, &value(0..1, 6, 1)), (false, 0));
        let mut one_more = value(0..2, 5, 1);
        one_more.set(&vec![0, 1].into(), &vec![].into(), 1);
        assert_eq!(check(&value(0..2, 5, 1), &one_more), (false, 0));
        // A policy or token that is not there.
        assert!(!check(&base, &value(20..21, 1, 1)).0);
    }

    #[test]
    fn a_sum_walks_the_smaller_value() {
        let of = |entries: &[(u8, u8, i128)]| {
            let mut value = ValueMap::new();
            for (p, t, amount) in entries {
                value.set(&vec![*p].into(), &vec![*t].into(), *amount);
            }
            value
        };
        let large = of(&[(1, 1, 5), (1, 2, 6), (2, 1, 7), (3, 1, -8)]);
        let small = of(&[(1, 1, 1), (2, 1, -7)]);
        let expected = of(&[(1, 1, 6), (1, 2, 6), (3, 1, -8)]);
        let extreme = of(&[(1, 2, i128::MAX)]);
        for (a, b, sum, walked) in [
            (&large, &small, Some(&expected), 2),
            (&small, &large, Some(&expected), 2),
            (&large, &ValueMap::new(), Some(&large), 0),
            (&ValueMap::new(), &large, Some(&large), 0),
            (&large, &extreme, None, 1),
            (&extreme, &large, None, 1),
        ] {
            let mut visits = 0;
            let result = a.clone().union(b.clone(), || visits += 1);
            assert_eq!((result.as_ref(), visits), (sum, walked));
        }
    }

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

        /// Keeping some policies and dropping them divide the value, and each
        /// part is the value made of its entries, with all its counts.
        #[test]
        fn keeping_and_dropping_divide_a_value(
            sets in prop::collection::vec((0u8..6, 0u8..4, -2i128..3), 0..40),
            listed in prop::collection::vec(0u8..8, 0..8),
        ) {
            let mut value = ValueMap::new();
            let (mut kept, mut dropped) = (ValueMap::new(), ValueMap::new());
            for (policy, token, amount) in sets {
                let part = if listed.contains(&policy) { &mut kept } else { &mut dropped };
                for value in [&mut value, part] {
                    value.set(&vec![policy].into(), &vec![token].into(), amount);
                }
            }
            let ids = || listed.iter().map(|policy| vec![*policy].into());
            prop_assert_eq!(value.keep(ids()), kept);
            prop_assert_eq!(value.without(ids()), dropped);
        }
    }
}
