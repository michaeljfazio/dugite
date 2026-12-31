//! What the script decode caches of all threads keep alive together.
//!
//! Every thread that validates has a cache of its own, up to 64 MiB. This
//! drives the phase-1 entry point on more threads than the process's budget has
//! room for, with real decodes, and reads the live heap of the process with a
//! counting allocator. The one test of this file: another would add to it.

#![allow(unsafe_code)] // a counting allocator: measuring heap use needs one

use std::alloc::{GlobalAlloc, Layout, System};
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering::Relaxed};
use std::sync::Barrier;

use dugite_uplc::eval_redeemer::validate_script_well_formed;
use dugite_uplc::redeemer_resolve::ScriptLanguage;
use dugite_uplc::term::Term;
use dugite_uplc::Program;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size() as isize, Relaxed);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const MIB: isize = 1024 * 1024;
const THREADS: usize = 8;

/// A balanced `app` tree with `leaves` `error` leaves, as a CBOR-wrapped
/// program 1.0.0: 15,700 leaves are 15.7 KB of script and about 3 MiB decoded.
fn term_only_script(leaves: usize) -> Vec<u8> {
    fn tree(n: usize) -> Term {
        if n == 1 {
            Term::Error
        } else {
            Term::App(Rc::new(tree(n / 2)), Rc::new(tree(n - n / 2)))
        }
    }
    Program {
        version: Program::version_triple(1, 0, 0),
        term: tree(leaves),
    }
    .to_cbor()
    .expect("encode")
}

/// Eight threads decode 90 MiB each, first at PV 10 and then at PV 11: 512 MiB
/// would stay if each filled its cache. What stays is the budget of 256 MiB and
/// at most 6 MiB for each thread; and nothing once the threads have ended.
#[test]
fn the_caches_of_many_threads_stay_within_the_budget_of_the_process() {
    let scripts: Vec<_> = (0..30).map(|i| term_only_script(15_700 + i)).collect();
    let refused = AtomicUsize::new(0);
    let before = LIVE.load(Relaxed);
    // What is live when all threads are done with a protocol version.
    let live = [const { AtomicIsize::new(0) }; 2];
    let barrier = Barrier::new(THREADS);
    std::thread::scope(|s| {
        // Nothing in here panics: the others would wait for ever.
        let work = || {
            for (pv, live) in [10, 11].into_iter().zip(&live) {
                for script in &scripts {
                    let verdict = validate_script_well_formed(script, ScriptLanguage::PlutusV2, pv);
                    refused.fetch_add(usize::from(verdict.is_err()), Relaxed);
                }
                if barrier.wait().is_leader() {
                    live.store(LIVE.load(Relaxed) - before, Relaxed);
                }
                barrier.wait();
            }
        };
        let threads: Vec<_> = (0..THREADS).map(|_| s.spawn(work)).collect();
        // The end of the scope does not wait for a thread's locals to be
        // dropped, a join does.
        for thread in threads {
            thread.join().expect("thread");
        }
    });
    assert_eq!(refused.load(Relaxed), 0);
    for (pv, live) in [10, 11].into_iter().zip(&live) {
        let live = live.load(Relaxed);
        eprintln!("PV{pv}: {} MiB live", live / MIB);
        assert!(live > 200 * MIB, "PV{pv}: the budget is used, {live} bytes");
        // The maps' unused slots and the threads' own state are in the 4 MiB.
        let bound = (256 + 6 * THREADS as isize + 4) * MIB;
        assert!(live <= bound, "PV{pv}: {live} bytes live");
    }
    let left = LIVE.load(Relaxed) - before;
    assert!(left < 4 * MIB, "{left} bytes after the threads have ended");
}
