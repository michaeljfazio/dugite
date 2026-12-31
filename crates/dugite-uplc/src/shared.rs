//! The parts of machine values that Haskell shares and never copies.
//!
//! A builtin such as `tailList`, `unConstrData` or `sliceByteString` costs a
//! constant, because in Haskell its result refers to its argument. The types
//! here give the same: cloning any of them is one reference count, and what
//! those builtins derive from them refers to the original.
//!
//! None of them recurses once per nesting level when it is freed: what the
//! last owner lets go of is put on a list of the thread and freed from there.

use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Deref;
use std::rc::Rc;

use num_bigint::BigInt;
use num_traits::ToPrimitive;

use crate::data::Data;
use crate::term::{Constant, DebugScope};

// ─── Integers, byte strings and texts ────────────────────────────────────────

/// A shared arbitrary-precision integer.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Integer(Rc<BigInt>);

impl Integer {
    /// The integer itself; copied if another value still refers to it.
    pub fn into_inner(self) -> BigInt {
        Rc::try_unwrap(self.0).unwrap_or_else(|shared| (*shared).clone())
    }

    pub(crate) fn as_rc(&self) -> &Rc<BigInt> {
        &self.0
    }
}

impl Deref for Integer {
    type Target = BigInt;
    fn deref(&self) -> &BigInt {
        &self.0
    }
}

/// The integers from -24 to 255, of which a datum has one per byte or two,
/// are one allocation each on a thread, made when first needed.
const SMALLEST: i64 = -24;
const SMALL_COUNT: usize = 280;

thread_local! {
    static SMALL_INTEGERS: [OnceCell<Rc<BigInt>>; SMALL_COUNT] =
        const { [const { OnceCell::new() }; SMALL_COUNT] };
    static EMPTY_BYTES: OnceCell<Rc<Vec<u8>>> = const { OnceCell::new() };
}

impl From<BigInt> for Integer {
    fn from(n: BigInt) -> Self {
        let small = n
            .to_i64()
            .and_then(|n| usize::try_from(n.checked_sub(SMALLEST)?).ok())
            .filter(|i| *i < SMALL_COUNT);
        let Some(i) = small else {
            return Integer(Rc::new(n));
        };
        let shared =
            SMALL_INTEGERS.try_with(|all| Rc::clone(all[i].get_or_init(|| Rc::new(n.clone()))));
        Integer(shared.unwrap_or_else(|_| Rc::new(n)))
    }
}

macro_rules! integer_from {
    ($($t:ty)*) => {$(
        impl From<$t> for Integer {
            fn from(n: $t) -> Self {
                BigInt::from(n).into()
            }
        }
    )*};
}
integer_from!(i32 i64 i128 u8 u32 u64 usize);

impl PartialEq<BigInt> for Integer {
    fn eq(&self, other: &BigInt) -> bool {
        **self == *other
    }
}

impl PartialOrd<BigInt> for Integer {
    fn partial_cmp(&self, other: &BigInt) -> Option<std::cmp::Ordering> {
        Some((**self).cmp(other))
    }
}

impl std::fmt::Debug for Integer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl std::fmt::Display for Integer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&**self, f)
    }
}

/// A range of a shared byte buffer. As in Haskell, a slice refers to the
/// buffer it was taken from.
#[derive(Clone)]
pub struct ByteString {
    buffer: Rc<Vec<u8>>,
    start: usize,
    end: usize,
}

impl ByteString {
    /// `take len (drop start self)`.
    pub fn slice(&self, start: usize, len: usize) -> ByteString {
        let start = self.start.saturating_add(start).min(self.end);
        ByteString {
            buffer: Rc::clone(&self.buffer),
            start,
            end: start.saturating_add(len).min(self.end),
        }
    }

    /// The bytes as an owned vector; copied unless this is the only reference
    /// to a whole buffer.
    pub fn into_vec(self) -> Vec<u8> {
        if self.start != 0 || self.end != self.buffer.len() {
            return self.to_vec();
        }
        Rc::try_unwrap(self.buffer).unwrap_or_else(|shared| (*shared).clone())
    }

    pub(crate) fn as_rc(&self) -> &Rc<Vec<u8>> {
        &self.buffer
    }
}

impl Deref for ByteString {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buffer[self.start..self.end]
    }
}

impl std::borrow::Borrow<[u8]> for ByteString {
    fn borrow(&self) -> &[u8] {
        self
    }
}

impl AsRef<[u8]> for ByteString {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl From<Vec<u8>> for ByteString {
    fn from(bytes: Vec<u8>) -> Self {
        let empty = || {
            EMPTY_BYTES
                .try_with(|e| Rc::clone(e.get_or_init(Rc::default)))
                .ok()
        };
        let shared = bytes.is_empty().then(empty).flatten();
        ByteString {
            start: 0,
            end: bytes.len(),
            buffer: shared.unwrap_or_else(|| Rc::new(bytes)),
        }
    }
}

impl FromIterator<u8> for ByteString {
    fn from_iter<I: IntoIterator<Item = u8>>(iter: I) -> Self {
        iter.into_iter().collect::<Vec<u8>>().into()
    }
}

impl From<&[u8]> for ByteString {
    fn from(bytes: &[u8]) -> Self {
        bytes.to_vec().into()
    }
}

impl PartialEq for ByteString {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for ByteString {}

impl PartialEq<Vec<u8>> for ByteString {
    fn eq(&self, other: &Vec<u8>) -> bool {
        **self == **other
    }
}

impl PartialEq<[u8]> for ByteString {
    fn eq(&self, other: &[u8]) -> bool {
        **self == *other
    }
}

impl PartialOrd for ByteString {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ByteString {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (**self).cmp(&**other)
    }
}

impl std::hash::Hash for ByteString {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

impl std::fmt::Debug for ByteString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

/// A shared UTF-8 string.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Text(Rc<str>);

impl Text {
    pub(crate) fn as_rc(&self) -> &Rc<str> {
        &self.0
    }
}

impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Text(s.into())
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Text(s.into())
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        **self == *other
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        **self == **other
    }
}

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&**self, f)
    }
}

// ─── Lists ───────────────────────────────────────────────────────────────────

/// What the costing of `Data` asks of a tree, without sharing: a value that
/// occurs twice counts twice. Saturating, as the costs computed from it are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataTotals {
    /// `memoryUsage`: 4 a node, and the sizes of the integers and bytes.
    pub size: i64,
    /// The number of nodes.
    pub nodes: i64,
}

impl DataTotals {
    pub fn plus(self, other: DataTotals) -> DataTotals {
        DataTotals {
            size: self.size.saturating_add(other.size),
            nodes: self.nodes.saturating_add(other.nodes),
        }
    }
}

/// An element of a [`List`].
pub trait Element: Clone + 'static {
    /// The element's totals, in constant time.
    fn totals(&self) -> DataTotals;
    #[doc(hidden)]
    fn garbage(node: Rc<Node<Self>>) -> Garbage;
}

impl Element for Data {
    fn totals(&self) -> DataTotals {
        Data::totals(self)
    }
    fn garbage(node: Rc<Node<Self>>) -> Garbage {
        Garbage(Freed::Data(node))
    }
}

impl Element for (Data, Data) {
    fn totals(&self) -> DataTotals {
        self.0.totals().plus(self.1.totals())
    }
    fn garbage(node: Rc<Node<Self>>) -> Garbage {
        Garbage(Freed::Pairs(node))
    }
}

impl Element for Constant {
    /// Not used: a list of constants is costed by its length.
    fn totals(&self) -> DataTotals {
        DataTotals::default()
    }
    fn garbage(node: Rc<Node<Self>>) -> Garbage {
        Garbage(Freed::Constants(node))
    }
}

/// An immutable list whose tail, like that of a Haskell list, is part of it:
/// taking the tail, adding a head, the length and the totals are constant
/// time. Elements that were built together lie together.
pub struct List<T: Element> {
    /// `None` for the empty list. The list begins at `start`, which is an
    /// index into the node's items.
    node: Option<Rc<Node<T>>>,
    start: usize,
}

#[doc(hidden)]
#[derive(Debug)]
pub struct Node<T: Element> {
    items: Items<T>,
    next: List<T>,
    /// Length and totals of the items and of `next`.
    len: usize,
    totals: DataTotals,
    /// The totals of the list from each item on, once asked for.
    suffixes: OnceCell<Box<[DataTotals]>>,
}

#[derive(Debug)]
enum Items<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: Element> Node<T> {
    fn items(&self) -> &[T] {
        match &self.items {
            Items::One(item) => std::slice::from_ref(item),
            Items::Many(items) => items,
        }
    }
}

impl<T: Element> List<T> {
    pub const fn new() -> Self {
        List {
            node: None,
            start: 0,
        }
    }

    fn with_items(items: Items<T>, next: List<T>) -> Self {
        let mut node = Node {
            items,
            len: 0,
            totals: next.totals(),
            next,
            suffixes: OnceCell::new(),
        };
        node.len = node.items().len() + node.next.len();
        node.totals = node
            .items()
            .iter()
            .fold(node.totals, |sum, item| sum.plus(item.totals()));
        List {
            node: Some(Rc::new(node)),
            start: 0,
        }
    }

    /// The list with `head` before it.
    pub fn cons(head: T, tail: List<T>) -> Self {
        Self::with_items(Items::One(head), tail)
    }

    pub fn is_empty(&self) -> bool {
        self.node.is_none()
    }

    pub fn len(&self) -> usize {
        self.node.as_ref().map_or(0, |n| n.len - self.start)
    }

    pub fn totals(&self) -> DataTotals {
        let Some(node) = &self.node else {
            return DataTotals::default();
        };
        if self.start == 0 {
            return node.totals;
        }
        let suffixes = node.suffixes.get_or_init(|| {
            let mut sum = node.next.totals();
            let mut all: Vec<DataTotals> = node
                .items()
                .iter()
                .rev()
                .map(|item| {
                    sum = sum.plus(item.totals());
                    sum
                })
                .collect();
            all.reverse();
            all.into()
        });
        suffixes.get(self.start).copied().unwrap_or_default()
    }

    /// The items up to the end of the first node.
    fn chunk(&self) -> &[T] {
        self.node.as_ref().map_or(&[], |n| &n.items()[self.start..])
    }

    pub fn first(&self) -> Option<&T> {
        self.chunk().first()
    }

    /// The list without its first element.
    pub fn tail(&self) -> Option<List<T>> {
        self.node.as_ref()?;
        Some(self.skip(1))
    }

    /// The list without its first `n` elements.
    pub fn skip(&self, mut n: usize) -> List<T> {
        let mut list = self;
        while let Some(node) = &list.node {
            let here = node.items().len() - list.start;
            if n < here {
                return List {
                    node: Some(Rc::clone(node)),
                    start: list.start + n,
                };
            }
            n -= here;
            list = &node.next;
        }
        List::new()
    }

    pub fn get(&self, mut index: usize) -> Option<&T> {
        let mut list = self;
        while let Some(node) = &list.node {
            let here = &node.items()[list.start..];
            if let Some(item) = here.get(index) {
                return Some(item);
            }
            index -= here.len();
            list = &node.next;
        }
        None
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            chunk: self.chunk().iter(),
            next: self.node.as_ref().map(|n| &n.next),
            left: self.len(),
        }
    }

    pub fn to_vec(&self) -> Vec<T> {
        self.iter().cloned().collect()
    }

    /// The same list with all its elements in one node, so that [`Self::get`]
    /// is constant time.
    pub fn contiguous(&self) -> List<T> {
        if self.chunk().len() == self.len() {
            self.clone()
        } else {
            self.to_vec().into()
        }
    }

    /// Whether both are the same list in memory.
    pub fn same(&self, other: &List<T>) -> bool {
        self.start == other.start
            && match (&self.node, &other.node) {
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }

    /// The nodes the list is made of: address, whether shared, and the heap
    /// of the node, for [`crate::retained`].
    pub(crate) fn nodes(&self) -> impl Iterator<Item = (usize, usize, usize, &[T])> {
        let mut list = self;
        std::iter::from_fn(move || {
            let node = list.node.as_ref()?;
            list = &node.next;
            let items = match &node.items {
                Items::One(_) => 0,
                Items::Many(items) => items.capacity() * size_of::<T>(),
            };
            let suffixes = node
                .suffixes
                .get()
                .map_or(0, |s| size_of_val::<[DataTotals]>(s));
            Some((
                Rc::as_ptr(node) as usize,
                Rc::strong_count(node),
                2 * size_of::<usize>() + size_of::<Node<T>>() + items + suffixes,
                node.items(),
            ))
        })
    }
}

impl<T: Element> Clone for List<T> {
    fn clone(&self) -> Self {
        List {
            node: self.node.clone(),
            start: self.start,
        }
    }
}

impl<T: Element> Default for List<T> {
    fn default() -> Self {
        List::new()
    }
}

impl<T: Element> From<Vec<T>> for List<T> {
    fn from(mut items: Vec<T>) -> Self {
        match items.len() {
            0 => List::new(),
            1 => items
                .pop()
                .map_or_else(List::new, |item| List::cons(item, List::new())),
            _ => Self::with_items(Items::Many(items), List::new()),
        }
    }
}

impl<T: Element> FromIterator<T> for List<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        iter.into_iter().collect::<Vec<T>>().into()
    }
}

impl<T: Element> std::ops::Index<usize> for List<T> {
    type Output = T;
    #[allow(clippy::expect_used)] // as for a slice
    fn index(&self, index: usize) -> &T {
        self.get(index).expect("index out of bounds")
    }
}

impl<T: Element + PartialEq> PartialEq for List<T> {
    fn eq(&self, other: &Self) -> bool {
        self.same(other) || (self.len() == other.len() && self.iter().eq(other.iter()))
    }
}

impl<T: Element + Eq> Eq for List<T> {}

impl<T: Element + PartialEq> PartialEq<Vec<T>> for List<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: Element + std::fmt::Debug> std::fmt::Debug for List<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(_scope) = DebugScope::enter() else {
            return f.write_str("…");
        };
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T: Element> Drop for List<T> {
    fn drop(&mut self) {
        if let Some(node) = self.node.take() {
            if Rc::strong_count(&node) == 1 {
                T::garbage(node).free();
            }
        }
    }
}

#[derive(Clone)]
pub struct Iter<'a, T: Element> {
    chunk: std::slice::Iter<'a, T>,
    next: Option<&'a List<T>>,
    left: usize,
}

impl<T: Element> std::fmt::Debug for Iter<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Iter({} left)", self.left)
    }
}

impl<'a, T: Element> Iterator for Iter<'a, T> {
    type Item = &'a T;
    fn next(&mut self) -> Option<&'a T> {
        loop {
            if let Some(item) = self.chunk.next() {
                self.left -= 1;
                return Some(item);
            }
            let list = self.next.take()?;
            self.chunk = list.chunk().iter();
            self.next = list.node.as_ref().map(|n| &n.next);
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl<T: Element> ExactSizeIterator for Iter<'_, T> {}

impl<'a, T: Element> IntoIterator for &'a List<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;
    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

// ─── Freeing ─────────────────────────────────────────────────────────────────

/// Something whose last reference is gone.
#[doc(hidden)]
pub struct Garbage(#[allow(dead_code)] Freed);

#[allow(dead_code)] // held only to be dropped
enum Freed {
    Data(Rc<Node<Data>>),
    Pairs(Rc<Node<(Data, Data)>>),
    Constants(Rc<Node<Constant>>),
    Constant(Constant),
}

impl std::fmt::Debug for Garbage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Garbage")
    }
}

/// How many entries the emptied [`GARBAGE`] keeps room for.
const GARBAGE_ROOM_KEPT: usize = 1_024;

thread_local! {
    static GARBAGE: RefCell<Vec<Garbage>> = const { RefCell::new(Vec::new()) };
    static FREEING: Cell<bool> = const { Cell::new(false) };
}

impl Garbage {
    pub(crate) fn constant(c: Constant) -> Garbage {
        Garbage(Freed::Constant(c))
    }

    /// Free it. What it was the last to refer to comes back here, and is then
    /// only noted: the outermost call frees it in turn.
    pub(crate) fn free(self) {
        let mut this = Some(self);
        let noted = GARBAGE.try_with(|g| g.borrow_mut().extend(this.take()));
        if noted.is_err() {
            // The thread is ending and its locals are gone.
            crate::term::on_grown_stack(move || drop(this));
            return;
        }
        if FREEING.replace(true) {
            return;
        }
        while let Some(next) = GARBAGE.with(|g| g.borrow_mut().pop()) {
            drop(next);
        }
        // A wide list leaves room for all its elements: several MiB, for the
        // life of the thread, if it were kept.
        GARBAGE.with(|g| g.borrow_mut().shrink_to(GARBAGE_ROOM_KEPT));
        FREEING.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::cost::{size_of_bytestring, size_of_integer};
    use proptest::prelude::*;

    /// The totals by their definition.
    fn walk(d: &Data) -> DataTotals {
        let node = |size| DataTotals { size, nodes: 1 };
        match d {
            Data::Constr(_, fields) => fields.iter().map(walk).fold(node(4), DataTotals::plus),
            Data::List(items) => items.iter().map(walk).fold(node(4), DataTotals::plus),
            Data::Map(entries) => entries
                .iter()
                .flat_map(|(k, v)| [walk(k), walk(v)])
                .fold(node(4), DataTotals::plus),
            Data::I(n) => node(4 + size_of_integer(n)),
            Data::B(b) => node(4 + size_of_bytestring(b)),
        }
    }

    fn data() -> impl Strategy<Value = Data> {
        let leaf = prop_oneof![
            any::<i128>().prop_map(|n| Data::I(n.into())),
            prop::collection::vec(any::<u8>(), 0..40).prop_map(|b| Data::B(b.into())),
        ];
        leaf.prop_recursive(4, 40, 4, |inner| {
            let items = prop::collection::vec(inner.clone(), 0..4);
            let entries = prop::collection::vec((inner.clone(), inner), 0..4);
            prop_oneof![
                (0u8..9, items.clone()).prop_map(|(tag, f)| Data::constr(tag, f)),
                items.prop_map(|l| Data::List(l.into())),
                entries.prop_map(|l| Data::Map(l.into())),
            ]
        })
    }

    #[derive(Clone, Debug)]
    enum Op {
        Cons(Data),
        Skip(usize),
        Tail,
        Contiguous,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => data().prop_map(Op::Cons),
            1 => (0usize..4).prop_map(Op::Skip),
            2 => Just(Op::Tail),
            1 => Just(Op::Contiguous),
        ]
    }

    proptest! {
        /// A list made by any sequence of operations is the vector the same
        /// operations make, and its totals are those of the vector's elements.
        #[test]
        fn a_list_is_the_sequence_it_was_built_as(
            start in prop::collection::vec(data(), 0..5),
            ops in prop::collection::vec(op(), 0..12),
        ) {
            let mut model = start.clone();
            let mut list: List<Data> = start.into();
            for op in ops {
                let before = list.clone();
                match op {
                    Op::Cons(d) => {
                        model.insert(0, d.clone());
                        list = List::cons(d, list);
                        prop_assert!(list.tail().unwrap().same(&before));
                    }
                    Op::Skip(n) => {
                        model.drain(..n.min(model.len()));
                        list = list.skip(n);
                    }
                    Op::Tail => {
                        prop_assert_eq!(list.tail().is_none(), model.is_empty());
                        if let Some(tail) = list.tail() {
                            model.remove(0);
                            list = tail;
                        }
                    }
                    Op::Contiguous => list = list.contiguous(),
                }
                prop_assert_eq!(list.len(), model.len());
                prop_assert_eq!(list.is_empty(), model.is_empty());
                prop_assert_eq!(list.first(), model.first());
                prop_assert_eq!(list.to_vec(), model.clone());
                prop_assert_eq!(list.iter().len(), model.len());
                for i in 0..model.len() + 2 {
                    prop_assert_eq!(list.get(i), model.get(i));
                }
                prop_assert_eq!(&list, &List::from(model.clone()));
                let other = List::cons(Data::I(7.into()), list.clone());
                prop_assert_ne!(&list, &other);
                let totals = model.iter().map(walk).fold(DataTotals::default(), DataTotals::plus);
                prop_assert_eq!(list.totals(), totals);
            }
        }

        #[test]
        fn the_totals_of_data_are_those_of_its_nodes(d in data()) {
            prop_assert_eq!(d.totals(), walk(&d));
        }

        #[test]
        fn a_slice_is_the_range_of_its_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..20),
            cuts in prop::collection::vec((0usize..24, 0usize..24), 1..4),
        ) {
            let mut model = bytes.clone();
            let mut slice = ByteString::from(bytes);
            for (start, len) in cuts {
                model = model.into_iter().skip(start).take(len).collect();
                slice = slice.slice(start, len);
                prop_assert_eq!(&slice, &model);
                prop_assert_eq!(slice.clone().into_vec(), model.clone());
            }
            prop_assert!(slice.slice(usize::MAX, usize::MAX).is_empty());
            prop_assert_eq!(slice.slice(0, usize::MAX), slice);
        }
    }

    #[test]
    fn lists_of_the_same_length_can_differ() {
        let list = |last: i32| List::from(vec![Data::I(1.into()), Data::I(last.into())]);
        assert_eq!(list(2), list(2));
        assert_ne!(list(2), list(3));
        assert_ne!(list(2), vec![Data::I(1.into()), Data::I(3.into())]);
    }

    #[test]
    fn small_integers_and_no_bytes_are_one_allocation_each() {
        for n in [-30i64, -25, -24, -1, 0, 1, 23, 255, 256, i64::MIN, i64::MAX] {
            let (a, b) = (Integer::from(n), Integer::from(BigInt::from(n)));
            assert_eq!(*a, BigInt::from(n));
            assert_eq!(Rc::ptr_eq(&a.0, &b.0), (-24..=255).contains(&n), "{n}");
        }
        let (a, b) = (ByteString::from(vec![]), ByteString::from(vec![]));
        assert!(Rc::ptr_eq(&a.buffer, &b.buffer));
        assert!(a.is_empty() && a.into_vec().is_empty());
        assert_eq!(*ByteString::from(vec![0]), [0]);
    }

    /// A million cells and a million levels, on the stack of a worker thread.
    #[test]
    fn a_long_list_and_deep_data_are_freed_without_recursion() {
        let job = || {
            let long = (0..1_000_000).fold(List::new(), |l, _| List::cons(Data::I(1.into()), l));
            let end = long.skip(999_999);
            drop(long);
            assert_eq!(end.len(), 1);
            for wrap in [
                |d: Data| Data::List(vec![d].into()),
                |d: Data| Data::constr(0, vec![d]),
                |d: Data| Data::Map(vec![(d, Data::I(1.into()))].into()),
                |d: Data| Data::Map(vec![(Data::I(1.into()), d)].into()),
            ] {
                let deep = (0..1_000_000).fold(Data::I(1.into()), |d, _| wrap(d));
                assert!(deep.totals().nodes > 1_000_000);
                drop(deep);
            }
            GARBAGE.with(|g| assert!(g.borrow().is_empty()));
        };
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        thread.spawn(job).unwrap().join().unwrap();
    }

    #[test]
    fn totals_saturate() {
        let mut d = Data::I(1.into());
        for _ in 0..70 {
            d = Data::List(vec![d.clone(), d].into());
        }
        assert_eq!(d.totals().size, i64::MAX);
        assert_eq!(d.totals().nodes, i64::MAX);
    }
}
