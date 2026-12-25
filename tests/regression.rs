//! Regression tests for bugs found by the soak harness.

use kvstore_wal::sim::SimDisk;
use kvstore_wal::{Options, Store, SyncPolicy};

fn opts() -> Options {
    Options {
        sync: SyncPolicy::Always,
        auto_compact_min_bytes: None,
        ..Options::default()
    }
}

/// A write that fails partway leaves a partial record in the log. The store
/// must not let later acknowledged writes land behind it, where recovery
/// would stop and drop them.
#[test]
fn failed_append_does_not_hide_later_writes() {
    for seed in 0..64 {
        let disk = SimDisk::new(seed);
        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        s.put(b"before", b"1").unwrap();

        disk.fail_in(0); // the next storage call, the append, fails midway
        assert!(s.put(b"failed", b"x").is_err());
        s.put(b"after", b"2").unwrap();
        drop(s);

        disk.power_cycle();
        let s = Store::open_with(disk, opts()).unwrap();
        assert_eq!(s.get(b"before"), Some(&b"1"[..]), "seed {seed}");
        assert_eq!(s.get(b"after"), Some(&b"2"[..]), "seed {seed}");
        assert_eq!(s.get(b"failed"), None, "seed {seed}");
    }
}

/// An fsync error after a complete append must not leave the record to be
/// made durable by the next successful fsync.
#[test]
fn failed_sync_does_not_resurrect_write() {
    let disk = SimDisk::new(1);
    let mut s = Store::open_with(disk.clone(), opts()).unwrap();
    disk.fail_in(1); // append ok, sync fails
    assert!(s.put(b"failed", b"x").is_err());
    s.put(b"after", b"2").unwrap();
    drop(s);
    disk.power_cycle();
    let s = Store::open_with(disk, opts()).unwrap();
    assert_eq!(s.get(b"failed"), None);
    assert_eq!(s.get(b"after"), Some(&b"2"[..]));
}

// The tests below cover what the soak found once the simulated disk could lose
// directory changes, reorder unsynced writes and fail an fsync halfway.

/// A new log needs its directory synced, or a power loss can remove the file
/// along with writes that were acknowledged.
#[test]
fn first_writes_survive_losing_an_unsynced_directory() {
    for seed in 0..64 {
        let disk = SimDisk::new(seed);
        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        s.put(b"first", b"1").unwrap();
        drop(s);
        disk.power_cycle();
        let s = Store::open_with(disk, opts()).unwrap();
        assert_eq!(s.get(b"first"), Some(&b"1"[..]), "seed {seed}");
    }
}

/// If the directory sync after a compaction's rename fails, the old log has no
/// name any more. Writes must not go on landing in it.
#[test]
fn failed_directory_sync_in_compaction_does_not_lose_later_writes() {
    for seed in 0..64 {
        for lose_power in [false, true] {
            let disk = SimDisk::new(seed);
            let mut s = Store::open_with(disk.clone(), opts()).unwrap();
            s.put(b"before", b"1").unwrap();

            disk.fail_in(4); // create temp, append, sync, rename, then this one
            assert!(s.compact().is_err());
            let acknowledged = s.put(b"after", b"2").is_ok();
            drop(s);
            if lose_power {
                disk.power_cycle();
            } else {
                disk.restart_process();
            }

            let mut s = Store::open_with(disk, opts()).unwrap();
            assert_eq!(s.get(b"before"), Some(&b"1"[..]), "seed {seed}");
            if acknowledged {
                assert_eq!(s.get(b"after"), Some(&b"2"[..]), "seed {seed}");
            }
            s.put(b"reopened", b"3").unwrap();
        }
    }
}

/// A record that recovery found in the page cache and served to readers must
/// not disappear in a later power loss.
#[test]
fn recovered_write_is_durable_before_it_is_visible() {
    for seed in 0..64 {
        let disk = SimDisk::new(seed);
        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        disk.crash_in(1); // the append goes through, the process dies in the sync
        assert!(s.put(b"k", b"v").is_err());
        drop(s);
        disk.restart_process();

        let s = Store::open_with(disk.clone(), opts()).unwrap();
        assert_eq!(s.get(b"k"), Some(&b"v"[..]), "seed {seed}");
        drop(s);
        disk.power_cycle();
        let s = Store::open_with(disk, opts()).unwrap();
        assert_eq!(s.get(b"k"), Some(&b"v"[..]), "seed {seed}");
    }
}

/// After an fsync error the kernel may forget the data and let the next fsync
/// succeed. That success must not be passed on as a promise.
#[test]
fn sync_after_a_failed_sync_is_not_trusted() {
    let manual = Options {
        sync: SyncPolicy::Manual,
        ..opts()
    };
    for seed in 0..64 {
        let disk = SimDisk::new(seed);
        let mut s = Store::open_with(disk.clone(), manual.clone()).unwrap();
        s.put(b"k", b"v").unwrap();
        disk.fail_in(0);
        assert!(s.sync().is_err());
        let promised = s.sync().is_ok();
        drop(s);
        disk.power_cycle();
        let s = Store::open_with(disk, manual.clone()).unwrap();
        if promised {
            assert_eq!(s.get(b"k"), Some(&b"v"[..]), "seed {seed}");
        }
    }
}
