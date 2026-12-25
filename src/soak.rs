//! Randomized workloads with injected crashes and I/O errors.
//!
//! One run drives a store on a [`SimDisk`], mirrors every write in a model, and
//! checks after each failure and each restart that the store holds what the
//! model allows. There are two kinds of run, one for each [`SyncPolicy`].
//!
//! With `SyncPolicy::Always`:
//!  * a write that returned `Ok` is never lost, across any number of crashes;
//!  * a write that returned `Err` has no effect, in memory or after the next
//!    restart, unless the crash or a failed rollback left it in doubt;
//!  * no crash leaves a log that the store refuses to open as corrupt;
//!  * a write in doubt may be present or absent after the next open, and what
//!    that open shows stays true from then on.
//!
//! With `SyncPolicy::Manual`:
//!  * after a power loss the store holds some state it passed through, no older
//!    than the last successful `sync` or `compact`;
//!  * after a process crash alone, nothing that returned `Ok` is lost.

use crate::sim::{Rng, SimDisk, Stats};
use crate::store::{Error, OnCorruption, Options, Store, SyncPolicy};
use std::collections::BTreeMap;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Clone, Debug)]
enum Step {
    Put(Vec<u8>, Vec<u8>),
    Del(Vec<u8>),
}

impl Step {
    fn random(rng: &mut Rng) -> Step {
        let key = format!("{}{}", ["a/", "b/", "c"][rng.below(3)], rng.below(12)).into_bytes();
        if rng.chance(25) {
            return Step::Del(key);
        }
        let len = rng.below(40);
        Step::Put(key, (0..len).map(|_| rng.next_u64() as u8).collect())
    }

    fn run(&self, store: &mut Store<SimDisk>) -> Result<(), Error> {
        match self {
            Step::Put(k, v) => store.put(k, v),
            Step::Del(k) => store.delete(k).map(|_| ()),
        }
    }

    fn after(&self, model: &Model) -> Model {
        let mut m = model.clone();
        match self {
            Step::Put(k, v) => m.insert(k.clone(), v.clone()),
            Step::Del(k) => m.remove(k),
        };
        m
    }
}

fn dump(s: &Store<SimDisk>) -> Model {
    s.scan_prefix(b"")
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect()
}

/// The options for one run. The buffer is often smaller than a record, so
/// recovery refills mid-record and compaction writes its file in several calls.
fn opts(seed: u64, sync: SyncPolicy) -> Options {
    Options {
        sync,
        // Small, so compaction runs often inside short workloads.
        auto_compact_min_bytes: Some(300),
        // Under `Always` no crash may look like corruption, so refusing to open
        // counts as a failure. Under `Manual` gaps between unsynced writes are
        // expected.
        on_corruption: match sync {
            SyncPolicy::Always => OnCorruption::Refuse,
            SyncPolicy::Manual => OnCorruption::DiscardTail,
        },
        io_buffer_bytes: [1, 50, 200, 1 << 16][(seed % 4) as usize],
    }
}

fn arm(rng: &mut Rng, disk: &SimDisk) {
    if rng.chance(50) {
        disk.crash_in(rng.below(10));
    } else {
        disk.fail_burst(rng.below(10), 1 + rng.below(3));
    }
}

/// Restart after a crash, a poisoned store or for no reason, sometimes with more
/// faults during recovery itself. Returns whether the power went out.
fn reopen(rng: &mut Rng, disk: &SimDisk, opts: &Options) -> Result<(Store<SimDisk>, bool), String> {
    let mut lost_power = false;
    loop {
        // A process that restarts after a failed fsync reads bytes the disk does
        // not have, and the store cannot tell. The README lists that as a limit.
        if disk.cache_is_stale() || rng.chance(60) {
            disk.power_cycle();
            lost_power = true;
        } else {
            disk.restart_process();
        }
        let faulty = rng.chance(20);
        if faulty {
            arm(rng, disk);
        }
        match Store::open_with(disk.clone(), opts.clone()) {
            Ok(s) => return Ok((s, lost_power)),
            Err(Error::Io(_)) if faulty => {}
            Err(e) => return Err(format!("open: {e}")),
        }
    }
}

/// Run one randomized scenario. `Err` describes the first invariant violation.
pub fn run_one(seed: u64) -> Result<Stats, String> {
    let mut stats = run(seed, SyncPolicy::Always).map_err(|e| format!("always: {e}"))?;
    stats += run(seed, SyncPolicy::Manual).map_err(|e| format!("manual: {e}"))?;
    Ok(stats)
}

pub fn run(seed: u64, sync: SyncPolicy) -> Result<Stats, String> {
    let mut rng = Rng::new(seed);
    let disk = SimDisk::new(seed ^ 0xABCD);
    let opts = opts(seed, sync);
    let mut store =
        Store::open_with(disk.clone(), opts.clone()).map_err(|e| format!("initial open: {e}"))?;
    // States a power loss may take the store back to. The last one is current.
    // Under `Always` there is only ever the current one.
    let mut states = vec![Model::new()];
    let steps = 20 + rng.below(180);

    for i in 0..steps {
        if rng.chance(8) {
            arm(&mut rng, &disk);
        }
        let now = states.last().unwrap().clone();
        let step = Step::random(&mut rng);
        let mut in_doubt = None;
        match step.run(&mut store) {
            Ok(()) => {
                if sync == SyncPolicy::Always {
                    states.clear();
                }
                states.push(step.after(&now));
            }
            Err(e) => {
                if dump(&store) != now {
                    return Err(format!("step {i}: failed {step:?} changed memory"));
                }
                // `Poisoned` means the write was refused before it started.
                if !matches!(e, Error::Poisoned) && (disk.is_dead() || store.is_poisoned()) {
                    in_doubt = Some(step.after(&now));
                }
            }
        }

        if rng.chance(5) && store.compact().is_ok() {
            states.drain(..states.len() - 1);
        }
        if sync == SyncPolicy::Manual && rng.chance(10) && store.sync().is_ok() {
            states.drain(..states.len() - 1);
        }

        if disk.is_dead() || store.is_poisoned() || rng.chance(6) {
            drop(store);
            let (s, lost_power) =
                reopen(&mut rng, &disk, &opts).map_err(|e| format!("step {i}: {e}"))?;
            store = s;
            if !lost_power {
                states.drain(..states.len() - 1);
            }
            states.extend(in_doubt);
            let got = dump(&store);
            if !states.contains(&got) {
                return Err(format!(
                    "step {i}: after {} during {step:?}, the store has {} keys and matches \
                     none of {} allowed states, the newest with {} keys",
                    if lost_power { "power loss" } else { "restart" },
                    got.len(),
                    states.len(),
                    states.last().unwrap().len()
                ));
            }
            states = vec![got];
        }
    }

    drop(store);
    disk.power_cycle();
    let store = Store::open_with(disk.clone(), opts).map_err(|e| format!("last open: {e}"))?;
    let got = dump(&store);
    if !states.contains(&got) {
        return Err(format!(
            "end: after power loss the store has {} keys and matches none of {} allowed \
             states, the newest with {} keys",
            got.len(),
            states.len(),
            states.last().unwrap().len()
        ));
    }
    Ok(disk.stats())
}
