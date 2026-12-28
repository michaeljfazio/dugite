//! De Bruijn environment for the CEK machine.
//!
//! Environments are cons-list "stacks" of values bound by enclosing
//! `Lam`s. Lookup is 1-based De Bruijn (the innermost binder is
//! index 1; index 0 is the sentinel for free variables and yields an
//! error per the Haskell reference's `checkScope` rule).
//!
//! ## Representation
//!
//! A chain of shared cells, one for each binder, as the environments of the
//! Haskell machine share their parts (`CekValEnv`, a skew binary random access
//! list). A binder adds one cell to the chain it extends and copies nothing.
//! Each cell also refers to one further out (`skip`), so that a lookup takes
//! steps in proportion to the logarithm of the depth, as in Haskell: every
//! lookup costs a script the same, however far out the binder is.
//!
//! The skips are those of Myers, "An applicative random-access stack" (1983).
//! They follow the skew binary numbers too: a cell whose two next skips are of
//! equal length spans both, and any other refers to its parent.

use crate::machine::value::{equal, release, Value};
use crate::UplcError;
use std::collections::HashSet;
use std::rc::Rc;

/// A single environment cell: a bound value and a shared pointer to the
/// enclosing environment.
struct Node {
    value: Value,
    /// The number of cells from here outwards, with this one.
    depth: usize,
    parent: Option<Rc<Node>>,
    /// The parent or a cell further out. Whoever holds this cell reaches the
    /// same one through the parents, so this is never the last reference.
    skip: Option<Rc<Node>>,
}

/// CEK environment: the values bound around a term, shared and persistent.
#[derive(Clone, Default)]
pub struct Env {
    /// Innermost binder (De Bruijn index 1). `None` is the empty env.
    head: Option<Rc<Node>>,
}

/// The number of cells from this one outwards.
fn depth(node: &Option<Rc<Node>>) -> usize {
    node.as_ref().map_or(0, |n| n.depth)
}

impl Env {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve a 1-based De Bruijn index. The innermost binder is index 1.
    ///
    /// Both failure arms below are adversary-reachable: a gossiped witness
    /// script's applied term can legitimately contain an out-of-scope
    /// variable (index 0, the free-variable sentinel) or an index deeper
    /// than the current environment — neither is a dugite-uplc bug, so
    /// both surface as [`UplcError::MachineError`], not `Internal` (#840).
    pub fn lookup(&self, index: u64) -> Result<&Value, UplcError> {
        if index == 0 {
            return Err(UplcError::MachineError(
                "CEK env: De Bruijn index 0 is the free-variable sentinel".into(),
            ));
        }
        self.path(index)
            .and_then(Iterator::last)
            .map(|node| &node.value)
            .ok_or_else(|| {
                UplcError::MachineError(format!(
                    "CEK env: De Bruijn index {index} out of range (env depth {})",
                    self.depth()
                ))
            })
    }

    /// The cells from the innermost to the one of a De Bruijn index, which is
    /// last. None if there is no such cell.
    fn path(&self, index: u64) -> Option<impl Iterator<Item = &Node>> {
        let outer = usize::try_from(index).ok()?.checked_sub(1)?;
        let target = self.depth().checked_sub(outer).filter(|t| *t > 0)?;
        Some(std::iter::successors(self.head.as_deref(), move |node| {
            if node.depth == target {
                None
            } else if depth(&node.skip) >= target {
                node.skip.as_deref()
            } else {
                node.parent.as_deref()
            }
        }))
    }

    /// Push a binder. O(1): the parent environment is shared, not copied.
    pub fn extend(&self, v: Value) -> Self {
        let parent = &self.head;
        let next = parent.as_ref().and_then(|p| p.skip.as_ref());
        let after = next.and_then(|n| n.skip.as_ref());
        let length = |from: usize, to: Option<&Rc<Node>>| from - to.map_or(0, |n| n.depth);
        let (first, second) = (
            length(self.depth(), next),
            length(next.map_or(0, |n| n.depth), after),
        );
        let skip = if next.is_some() && first == second {
            after.cloned()
        } else {
            parent.clone()
        };
        Env {
            head: Some(Rc::new(Node {
                value: v,
                depth: self.depth() + 1,
                parent: parent.clone(),
                skip,
            })),
        }
    }

    pub fn depth(&self) -> usize {
        depth(&self.head)
    }

    /// Take the cells only this environment holds and append their values to
    /// `pending` (see [`release`]). Values that hold nothing are freed here.
    pub(super) fn release_into(&mut self, pending: &mut Vec<Value>) {
        let mut link = self.head.take();
        while let Some(rc) = link {
            match Rc::try_unwrap(rc) {
                Ok(node) => {
                    link = node.parent;
                    if !matches!(node.value, Value::Const(_)) {
                        pending.push(node.value);
                    }
                }
                // Still shared: the rest is reachable elsewhere.
                Err(_) => break,
            }
        }
    }

    /// Append the pairs of values at the same depth of two environments to
    /// `values`, leaving out cells that are the same or in `seen`. False if the
    /// depths differ. See [`equal`].
    pub(super) fn pairs<'a>(
        &'a self,
        other: &'a Env,
        seen: &mut HashSet<(usize, usize)>,
        values: &mut Vec<(&'a Value, &'a Value)>,
    ) -> bool {
        let (mut a, mut b) = (&self.head, &other.head);
        while let (Some(x), Some(y)) = (a, b) {
            let cells = (Rc::as_ptr(x) as usize, Rc::as_ptr(y) as usize);
            if cells.0 == cells.1 || !seen.insert(cells) {
                break;
            }
            values.push((&x.value, &y.value));
            (a, b) = (&x.parent, &y.parent);
        }
        self.depth() == other.depth()
    }
}

impl PartialEq for Env {
    fn eq(&self, other: &Self) -> bool {
        let mut values = Vec::new();
        self.pairs(other, &mut HashSet::new(), &mut values) && equal(values)
    }
}

impl Eq for Env {}

impl std::fmt::Debug for Env {
    /// The depth only: an environment can hold any amount of shared values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Env(depth {})", self.depth())
    }
}

impl Drop for Env {
    /// Free the cells and the values in them iteratively: a script can build a
    /// chain, or closures within closures, many thousands deep.
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.release_into(&mut pending);
        release(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Constant;

    fn int_val(n: i64) -> Value {
        Value::Const(Constant::Integer(n.into()))
    }

    #[test]
    fn empty_env_lookup_errors() {
        let env = Env::new();
        assert!(env.lookup(1).is_err());
        assert_eq!(env.depth(), 0);
    }

    #[test]
    fn index_zero_is_sentinel_error() {
        let env = Env::new().extend(int_val(1));
        assert!(matches!(env.lookup(0), Err(UplcError::MachineError(_))));
    }

    #[test]
    fn innermost_binder_is_index_1() {
        let env = Env::new().extend(int_val(10)).extend(int_val(20));
        assert_eq!(env.lookup(1).unwrap(), &int_val(20));
        assert_eq!(env.lookup(2).unwrap(), &int_val(10));
    }

    #[test]
    fn index_past_bottom_errors() {
        let env = Env::new().extend(int_val(7));
        assert!(env.lookup(2).is_err());
    }

    #[test]
    fn extend_is_non_destructive_and_shares_parent() {
        let env1 = Env::new().extend(int_val(1));
        let env2 = env1.extend(int_val(2));
        assert_eq!(env1.depth(), 1);
        assert_eq!(env2.depth(), 2);
        assert_eq!(env2.lookup(1).unwrap(), &int_val(2));
        assert_eq!(env2.lookup(2).unwrap(), &int_val(1));
        // env1 still valid and unchanged after env2 extended from it.
        assert_eq!(env1.lookup(1).unwrap(), &int_val(1));
    }

    /// Every index finds its value, in environments that share a part and grow
    /// apart, and none is far: at most a few steps for each doubling of the
    /// depth.
    #[test]
    fn every_index_is_found_in_a_few_steps() {
        let grow = |from: &Env, first: i64, n: i64| {
            (first..first + n).fold(from.clone(), |env, i| env.extend(int_val(i)))
        };
        let trunk = grow(&Env::new(), 0, 1000);
        let left = grow(&trunk, 1000, 77);
        let right = grow(&trunk, 5000, 2100);
        let values = |tail: std::ops::Range<i64>| (0..1000).chain(tail).collect::<Vec<_>>();
        for (env, values) in [
            (&trunk, values(0..0)),
            (&left, values(1000..1077)),
            (&right, values(5000..7100)),
        ] {
            for (i, value) in values.iter().rev().enumerate() {
                let index = i as u64 + 1;
                assert_eq!(env.lookup(index).unwrap(), &int_val(*value), "{index}");
                let steps = env.path(index).unwrap().count();
                assert!(steps <= 3 * 13, "{steps} steps to {index}");
            }
            assert!(env.lookup(values.len() as u64 + 1).is_err());
        }
        let deep = grow(&Env::new(), 0, 1 << 20);
        for index in [1, 2, 3, 1 << 10, (1 << 19) + 1, (1 << 20) - 1, 1 << 20] {
            let steps = deep.path(index).unwrap().count();
            assert!(steps <= 3 * 21, "{steps} steps to {index}");
        }
    }

    /// Of two environments that share a part either can be freed first.
    #[test]
    fn freeing_one_environment_leaves_the_other() {
        for left_first in [true, false] {
            let grow = |from: &Env, n| (0..n).fold(from.clone(), |e, i| e.extend(int_val(i)));
            let trunk = grow(&Env::new(), 100_000);
            let (left, right) = (grow(&trunk, 50_001), grow(&trunk, 70_003));
            drop(trunk);
            let (first, second) = if left_first {
                (left, right)
            } else {
                (right, left)
            };
            drop(first);
            for back in [0, 1, 777, 99_999] {
                let index = second.depth() as u64 - back;
                assert_eq!(second.lookup(index).unwrap(), &int_val(back as i64));
            }
        }
    }

    /// A deep chain must extend in O(1) per step and drop without
    /// overflowing the stack (regression for the recursive-script heap
    /// blowup, issue #26).
    #[test]
    fn deep_chain_extends_and_drops() {
        let mut env = Env::new();
        for i in 0..200_000i64 {
            env = env.extend(int_val(i));
        }
        assert_eq!(env.depth(), 200_000);
        assert_eq!(env.lookup(1).unwrap(), &int_val(199_999));
        assert_eq!(env.lookup(200_000).unwrap(), &int_val(0));
        // Dropping `env` here exercises the iterative Drop.
    }
}
