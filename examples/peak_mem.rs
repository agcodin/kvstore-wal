//! Peak heap while opening or compacting a log, from a counting allocator.
//!
//! ```sh
//! cargo run --release --example peak_mem -- fill /tmp/m.log 100000 10
//! cargo run --release --example peak_mem -- open /tmp/m.log
//! cargo run --release --example peak_mem -- compact /tmp/m.log
//! ```
//! `fill` writes KEYS live keys with 100-byte values, ROUNDS times over.
//! `compact` works on the given log in place, so give it a copy.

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

fn open(path: &str) -> Store {
    let o = Options {
        sync: SyncPolicy::Manual,
        auto_compact_min_bytes: None,
        ..Options::default()
    };
    Store::open_with(FileStorage::open(path).expect("open file"), o).expect("open store")
}

fn report(what: &str, log: u64) {
    let mb = |n: usize| n as f64 / 1e6;
    let (peak, live) = (PEAK.load(Relaxed), LIVE.load(Relaxed));
    println!(
        "{what}: log {:.1} MB, heap peak {:.1} MB, heap held by the store {:.1} MB, extra {:.2} MB",
        log as f64 / 1e6,
        mb(peak),
        mb(live),
        mb(peak - live)
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["fill", path, keys, rounds] => {
            let (keys, rounds): (u64, u64) = (keys.parse().unwrap(), rounds.parse().unwrap());
            let mut s = open(path);
            for r in 0..rounds {
                for k in 0..keys {
                    s.put(&k.to_be_bytes(), &[r as u8; 100]).unwrap();
                }
            }
            s.sync().unwrap();
            println!("{} bytes", s.log_len());
        }
        ["open", path] => {
            let s = open(path);
            report("open", s.log_len());
        }
        ["compact", path] => {
            let mut s = open(path);
            let log = s.log_len();
            PEAK.store(LIVE.load(Relaxed), Relaxed);
            s.compact().unwrap();
            report("compact", log);
        }
        _ => {
            eprintln!("usage: peak_mem fill PATH KEYS ROUNDS | open PATH | compact PATH");
            std::process::exit(2);
        }
    }
}
