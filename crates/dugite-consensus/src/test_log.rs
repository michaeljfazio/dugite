//! Test-only: keeps a log capture from missing events.

/// Call before installing a capturing subscriber.
///
/// While at most one `Dispatch` exists, tracing-core registers a callsite by
/// asking only the current thread's default subscriber. Under `cargo test`,
/// where tests share a process, another thread without a subscriber that is
/// first to reach a `warn!` caches it as never enabled, for the capturing
/// thread too: the capture misses it, and an assertion that nothing was logged
/// passes without measuring anything. A second `Dispatch` that lives as long as
/// the process makes every registration ask all of them.
pub fn keep_callsites_live() {
    static KEEP: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}
