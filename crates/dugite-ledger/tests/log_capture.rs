//! A log capture sees a callsite that another thread reached first.
//!
//! Alone in this file, and so in its own process: any further live `Dispatch`
//! would hide the race.

#[path = "../src/test_log.rs"]
mod test_log;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

struct Count(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> Layer<S> for Count {
    fn on_event(&self, _: &tracing::Event<'_>, _: Context<'_, S>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// One callsite, unreached until the test calls this.
fn warn_once() {
    tracing::warn!("reached");
}

#[test]
fn a_callsite_first_reached_on_another_thread_is_still_captured() {
    test_log::keep_callsites_live();
    let seen = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Count(seen.clone()));
    let _guard = tracing::subscriber::set_default(subscriber);

    std::thread::spawn(warn_once)
        .join()
        .expect("the other thread");
    warn_once();

    assert_eq!(seen.load(Ordering::SeqCst), 1);
}
