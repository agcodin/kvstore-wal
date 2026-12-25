//! Opening and compacting must not hold the log or the snapshot in memory.
//! One test per process, since the counters cover every thread.

use kvstore_wal::{FileStorage, Options, Store, SyncPolicy};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(l.size(), Relaxed) + l.size();
        PEAK.fetch_max(now, Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Peak heap during `f`, above what is still allocated when it returns.
fn extra<T>(f: impl FnOnce() -> T) -> (T, usize) {
    PEAK.store(LIVE.load(Relaxed), Relaxed);
    let out = f();
    (out, PEAK.load(Relaxed) - LIVE.load(Relaxed))
}

#[test]
fn open_and_compact_use_a_bounded_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let opts = Options {
        sync: SyncPolicy::Manual,
        auto_compact_min_bytes: None,
        ..Options::default()
    };
    let open = || Store::open_with(FileStorage::open(&path).unwrap(), opts.clone()).unwrap();
    let mut s = open();
    for i in 0..20_000u32 {
        s.put(&i.to_be_bytes(), &[7; 1000]).unwrap();
    }
    assert!(s.log_len() > 20_000_000);
    drop(s);

    let limit = 2 * opts.io_buffer_bytes;
    let (mut s, on_open) = extra(open);
    assert!(on_open < limit, "open used {on_open} extra bytes");
    let (_, on_compact) = extra(|| s.compact().unwrap());
    assert!(on_compact < limit, "compact used {on_compact} extra bytes");
}
