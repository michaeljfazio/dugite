//! The text of a signing key file is wiped before its memory is given back. This is a test binary
//! of its own because it replaces the allocator, which looks into every block that is freed.

use dugite_crypto::keys::TextEnvelope;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Stands for the digits of a key.
const KEY: &str = "c0ffeec0ffeec0ffeec0ffeec0ffeec0";

static FREED_WITH_THE_KEY: AtomicUsize = AtomicUsize::new(0);

struct LooksAtFreedMemory;

// SAFETY: every block comes from `System` and goes back to it. A block is read, as bytes, while it
// is still ours.
unsafe impl GlobalAlloc for LooksAtFreedMemory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // All bytes can be read when it is freed.
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let bytes = std::slice::from_raw_parts(block, layout.size());
        if bytes.windows(KEY.len()).any(|w| w == KEY.as_bytes()) {
            FREED_WITH_THE_KEY.fetch_add(1, Ordering::SeqCst);
        }
        System.dealloc(block, layout);
    }
}

#[global_allocator]
static ALLOCATOR: LooksAtFreedMemory = LooksAtFreedMemory;

#[test]
fn no_envelope_of_a_key_file_leaves_its_text_behind() {
    let freed_by = |f: &dyn Fn()| {
        let before = FREED_WITH_THE_KEY.load(Ordering::SeqCst);
        f();
        FREED_WITH_THE_KEY.load(Ordering::SeqCst) - before
    };
    assert_eq!(freed_by(&|| drop(KEY.to_string())), 1, "control");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bls.skey");
    let write = |parts: &[&str]| {
        let text = zeroize::Zeroizing::new(parts.concat());
        std::fs::write(&path, text.as_bytes()).unwrap();
    };
    let start = r#"{"type":"T","description":"","cborHex":"5820"#;
    // Two envelopes of which nobody takes the key, as when the first is refused; then a file that
    // is refused at its second one; then one that is refused after the key.
    let cases: [(&[&str], bool); 3] = [
        (&["[", start, KEY, "\"},", start, KEY, "\"}]"], true),
        (&["[", start, KEY, "\"},{\"type\":1}]"], false),
        (&[start, KEY, "\",\"type\":\"twice\"}"], false),
    ];
    for (parts, reads) in cases {
        write(parts);
        let freed = freed_by(&|| {
            assert_eq!(TextEnvelope::several_from_file(&path).is_ok(), reads);
            assert!(TextEnvelope::from_file(&path).is_err());
        });
        assert_eq!(freed, 0, "{reads}");
    }

    write(&[start, KEY, "\"}"]);
    let freed = freed_by(&|| {
        let envelope = TextEnvelope::from_file(&path).unwrap();
        assert!(envelope.expect_type("U").is_err());
        drop(envelope);
        let envelope = TextEnvelope::from_file(&path).unwrap();
        assert_eq!(envelope.into_secret_bytes().unwrap().len(), KEY.len() / 2);
    });
    assert_eq!(freed, 0);
}
