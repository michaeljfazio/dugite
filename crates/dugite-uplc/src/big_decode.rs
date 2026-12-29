//! One large decode at a time, process-wide.
//!
//! Below protocol version 11 plutus bounds neither the size of a constant's type nor how deeply
//! its values nest, so a script of a few KiB can decode to gigabytes of constants:
//! `list (pair^d bool)` builds `n * d` value nodes from about `20 d + 2 n` bits, about 107
//! million nodes for 16 KiB. Such a program is too large for the decode cache
//! ([`crate::eval_redeemer`]), so every use decodes it again, and the transactions of a block
//! are evaluated in parallel: several threads would each hold one. cardano-node evaluates a
//! block's scripts one after another and holds one.
//!
//! The decoder counts the constant value nodes it builds ([`node`]). When one decode reaches
//! [`BIG_DECODE_NODES`], it takes the process-wide permit before it builds more, waiting while
//! another thread has it. The thread keeps the permit until its outermost [`Scope`] ends: the
//! scopes are placed so that the decoded program, and the machine that ran it, are gone by then.
//! A decode outside any scope takes nothing (nothing would give it back).
//!
//! No estimate is made ahead of the decode: the count is exact up to the threshold, and a thread
//! that waits holds no more than the nodes below it. Ordinary scripts stay far below it and
//! never touch the permit; their cost is one thread-local increment per constant node.
//!
//! Nothing here changes what a decode returns, what a script costs or what it is charged: the
//! permit orders large decodes in time and does nothing else.
//!
//! A caller that holds a lock others need must not wait here. It does its work through
//! [`without_waiting`]: a decode in it that finds the permit taken fails at once, and the caller
//! learns that the whole result is void ([`Busy`]). It gives its lock up, waits until the permit
//! is free ([`wait_until_free`]) and starts again. It need not know which of its steps decode.
//!
//! Waiting cannot deadlock. A thread that has the permit only decodes and runs the machine, or
//! does the work of [`without_waiting`]: it takes no lock whose holder decodes and starts no
//! parallel work there, so it never waits for a thread that waits for the permit. A thread that has the permit and decodes a second large
//! script does not wait for itself ([`take`] sees that it holds it).

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::{Condvar, Mutex, PoisonError};

use crate::UplcError;

/// The number of constant value nodes at which a decode takes the permit. A node is at least
/// one `Constant`, so a program below this holds about a MiB of constant nodes at most, the
/// order of what the decode cache keeps per entry
/// (`SCRIPT_DECODE_CACHE_ENTRY_MAX_CONSTANT_BYTES`); the real validators the fixtures hold have
/// a few thousand at most.
pub(crate) const BIG_DECODE_NODES: u64 = 16_384;

/// The permit.
struct Permit {
    /// Whether a thread has it.
    taken: bool,
    /// Decodes that wait for it at the threshold. While there is one, nobody who does not wait
    /// gets it ([`take_if_free`]), so a flow of those cannot keep a waiting decode out.
    waiting: u32,
}

static PERMIT: Mutex<Permit> = Mutex::new(Permit {
    taken: false,
    waiting: 0,
});
/// Signalled when the permit is given back. (A decode that takes it leaves `taken` set, so
/// nobody needs a signal for `waiting` going down.)
static GIVEN_BACK: Condvar = Condvar::new();

thread_local! {
    /// The [`Scope`]s alive on this thread.
    static SCOPES: Cell<u32> = const { Cell::new(0) };
    /// Constant value nodes built by the decode in progress on this thread.
    static NODES: Cell<u64> = const { Cell::new(0) };
    /// Whether this thread has the permit.
    static HOLDS: Cell<bool> = const { Cell::new(false) };
    /// Set in [`without_waiting`]: whether a decode has gone without the permit there.
    static MISSED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The span in which this thread may hold the permit. Held by whatever owns a decoded program
/// for as long as it does; the permit goes back when the thread's last scope ends.
///
/// Not `Send`: the count is the thread's own.
#[derive(Debug)]
pub(crate) struct Scope(PhantomData<*const ()>);

impl Scope {
    pub(crate) fn enter() -> Self {
        SCOPES.with(|s| s.set(s.get() + 1));
        Scope(PhantomData)
    }
}

impl Clone for Scope {
    fn clone(&self) -> Self {
        Self::enter()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let left = SCOPES.with(|s| {
            let left = s.get().saturating_sub(1);
            s.set(left);
            left
        });
        if left == 0 && HOLDS.with(|h| h.replace(false)) {
            PERMIT.lock().unwrap_or_else(PoisonError::into_inner).taken = false;
            // All: one of them may be a [`wait_until_free`], which takes nothing.
            GIVEN_BACK.notify_all();
        }
    }
}

/// A decode begins on this thread: its nodes are counted from zero.
pub(crate) fn begin_decode() {
    NODES.with(|n| n.set(0));
}

/// The decoder has built one constant value node. It fails only in [`without_waiting`], when
/// the decode needs the permit and another thread has it.
#[inline]
pub(crate) fn node() -> Result<(), UplcError> {
    let built = NODES.with(|n| {
        let built = n.get() + 1;
        n.set(built);
        built
    });
    if built == BIG_DECODE_NODES {
        take()
    } else {
        Ok(())
    }
}

/// Take the permit for this thread, waiting while another thread has it, or in
/// [`without_waiting`] failing if one has.
#[cold]
fn take() -> Result<(), UplcError> {
    if SCOPES.with(Cell::get) == 0 || HOLDS.with(Cell::get) {
        return Ok(());
    }
    if MISSED.with(Cell::get).is_some() {
        if take_if_free() {
            return Ok(());
        }
        MISSED.with(|m| m.set(Some(true)));
        // Nobody sees it: the result it leads to is void.
        return Err(UplcError::Internal(
            "another thread decodes a large script".into(),
        ));
    }
    let mut permit = PERMIT.lock().unwrap_or_else(PoisonError::into_inner);
    permit.waiting += 1;
    while permit.taken {
        permit = GIVEN_BACK
            .wait(permit)
            .unwrap_or_else(PoisonError::into_inner);
    }
    permit.waiting -= 1;
    permit.taken = true;
    HOLDS.with(|h| h.set(true));
    Ok(())
}

/// Take the permit for this thread, which has it not, if no other thread has it and no decode
/// waits for it.
fn take_if_free() -> bool {
    let mut permit = PERMIT.lock().unwrap_or_else(PoisonError::into_inner);
    let free = !permit.taken && permit.waiting == 0;
    if free {
        permit.taken = true;
        HOLDS.with(|h| h.set(true));
    }
    free
}

/// Whether the [`without_waiting`] that this thread is in has gone without the permit already,
/// so that its result, whatever it is, will be dropped: nothing to tell anybody about.
pub fn result_is_void() -> bool {
    MISSED.with(Cell::get) == Some(true)
}

/// Another thread had the permit when a decode needed it, see [`without_waiting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

/// `work`, in which no decode on this thread waits for the permit. The first large one takes it
/// for the rest of `work`; if another thread has it, the decode fails and whatever `work` makes
/// of that is dropped: [`Busy`].
///
/// `work` must take no lock whose holder can wait for the permit, and hand no decode to another
/// thread, which would wait.
pub fn without_waiting<T>(work: impl FnOnce() -> T) -> Result<T, Busy> {
    /// Restores what was before, also when `work` panics.
    struct Before(Option<bool>);
    impl Drop for Before {
        fn drop(&mut self) {
            // What failed inside is void outside as well.
            let missed = MISSED.with(Cell::get) == Some(true);
            MISSED.with(|m| m.set(self.0.map(|before| before || missed)));
        }
    }
    let _permit = Scope::enter();
    let _before = Before(MISSED.with(|m| m.replace(Some(false))));
    let result = work();
    match MISSED.with(Cell::get) {
        Some(true) => Err(Busy),
        _ => Ok(result),
    }
}

/// The permit, reserved for this thread ahead of any decode, until this is dropped (or, inside
/// an outer scope of the thread, until that ends).
///
/// Not `Send`.
#[derive(Debug)]
pub struct Reserved(#[allow(dead_code)] Scope);

/// Reserve the permit for this thread if no other thread has it and no decode waits for it.
/// Never waits.
pub fn try_reserve() -> Option<Reserved> {
    let scope = Scope::enter();
    if !HOLDS.with(Cell::get) && !take_if_free() {
        return None;
    }
    Some(Reserved(scope))
}

/// Wait until no thread has the permit and no decode waits for it. Takes nothing: another
/// thread may take it again before the caller's next try. Not for a thread that
/// has the permit itself.
pub fn wait_until_free() {
    let mut permit = PERMIT.lock().unwrap_or_else(PoisonError::into_inner);
    while permit.taken || permit.waiting > 0 {
        permit = GIVEN_BACK
            .wait(permit)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// [`wait_until_free`] for `limit` at most. Whether the permit was free by then.
pub fn wait_until_free_for(limit: std::time::Duration) -> bool {
    let permit = PERMIT.lock().unwrap_or_else(PoisonError::into_inner);
    let (_permit, waited) = GIVEN_BACK
        .wait_timeout_while(permit, limit, |permit| permit.taken || permit.waiting > 0)
        .unwrap_or_else(PoisonError::into_inner);
    !waited.timed_out()
}

/// Whether this thread has the permit. A thread that has it must not wait for work it hands
/// to a thread pool: the pool's workers may all be waiting for the permit.
pub fn held_by_this_thread() -> bool {
    HOLDS.with(Cell::get)
}

/// Whether this thread has the permit.
#[cfg(test)]
pub(crate) fn holds() -> bool {
    HOLDS.with(Cell::get)
}
