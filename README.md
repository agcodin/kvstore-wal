# kvstore-wal

[![ci](https://github.com/agcodin/kvstore-wal/actions/workflows/ci.yml/badge.svg)](https://github.com/agcodin/kvstore-wal/actions/workflows/ci.yml)

A small durable key-value store in Rust, with an ordered in-memory index over a write-ahead log. Its only runtime dependency is `crc32fast`.

With the default settings it makes three promises, and most of the work here went into checking them.

1. A write that returned `Ok` is never lost, whether the process is killed or the power goes out. The [limits](#limits) name the one case I know of where this fails.
2. A write that returned an error has no effect, unless its rollback failed too. The store then refuses writes until it is reopened, and after that the write is either fully there or not there at all.
3. A log that is damaged in the middle is reported when it is opened. The store does not skip the damage and carry on with stale values.

A soak test checks the first two on a simulated disk that loses power at any call, keeps unsynced writes out of order, forgets renames whose directory was not synced, and fails an fsync and then reports success on the next one. It has exposed five bugs in this store, and one of them lost acknowledged writes after a single failed directory sync, with no crash at all. The causes, the fixes and the holes that are left are in [docs/writeup.md](docs/writeup.md). The current code passes 200,000 seeds.

```sh
cargo test                                            # unit, property, crash, kill -9, lock, memory and soak tests
cargo run --release --bin soak -- --iterations 20000  # the soak, about 11 s on an Apple M5 Pro
cargo run --release --bin kvd -- --dir data           # server on 127.0.0.1:7878
cargo bench --bench kv                                # criterion
```

It needs Rust 1.89 or newer for `File::try_lock`, and was built and tested with 1.99.1.

## What is in it

- `put`, `get`, `delete`, `scan_prefix`, `sync` and `compact`
- `SyncPolicy::Always` runs an fsync on every write. `Manual` leaves that to the caller, and after a power loss it returns to a state no older than the last successful `sync`.
- An exclusive lock on the log, so a second process is refused. The kernel releases it when the holder dies.
- Recovery and compaction that stream through a 256 KiB buffer
- Compaction through a temp file, an fsync, a rename and a directory fsync. It runs by itself when the log is at least 4 MiB and over twice the live size.
- `kvd`, a line-based TCP server (`PUT k v`, `GET k`, `DEL k`, `SCAN prefix`, `COMPACT`)

| File | What it holds |
|---|---|
| `src/store.rs` | the store, and the order of writes, syncs and renames |
| `src/record.rs` | record format, with a length, a CRC-32 and a payload |
| `src/reader.rs` | streaming log reader and the search for records behind damage |
| `src/storage.rs` | the disk trait and its real-file implementation, including the lock |
| `src/sim.rs`, `src/soak.rs` | the simulated disk and the workloads that run on it |

The write, recovery and compaction paths are drawn in [docs/architecture.md](docs/architecture.md), along with the reason a bad record is never skipped.

## How it is tested

| Test | What it checks |
|---|---|
| `src/soak.rs` | random workloads with crashes, power losses and I/O errors, also during recovery, compared with a model |
| `tests/regression.rs` | one test for each bug, which fails on the code before its fix |
| `tests/crash.rs` | a real log cut at every byte and damaged at every byte with three masks |
| `tests/process.rs` | the lock between two servers, and acknowledged writes after `kill -9` |
| `tests/memory.rs` | that open and compaction stay within a fixed buffer |
| `tests/props.rs` | random operations compared with a `BTreeMap` |

CI runs these with `clippy`, `rustfmt` and a 20,000-seed soak on Ubuntu for every push.

The soak can also fail when it should. I broke the store in seven ways, one at a time, and 10,000 seeds caught every one of them, although the rarest failed only one seed. The raw output is in `docs/`, in `soak-wide-before-fix.txt`, `soak-wide-by-fix.txt`, `soak-mutations.txt` and `final-run.txt`.

## Measured

Apple M5 Pro, macOS 26.7.1, 25 December 2026, 8-byte keys and 100-byte values. Each time is the middle one of three criterion runs, and all six runs are in `docs/bench-before-after.txt`. "Before" is commit `b9e648e`, without the lock, the fixes or streaming, measured on the same day.

| Benchmark | Before | Now |
|---|---|---|
| put, no fsync | 1.48 µs | 1.37 µs |
| put, fsync per write | 3.05 ms | 3.09 ms |
| get, 100k keys | 99.6 ns | 106.5 ns |
| open, 1,000 records (121 KB) | 124 µs | 152 µs |
| open, 10,000 records (1.21 MB) | 1.28 ms | 1.42 ms |
| open, 100,000 records (12.1 MB) | 14.5 ms | 16.1 ms |
| open, 1,000,000 records (121 MB) | 165 ms | 180 ms |
| compact a 60.5 MB log, 100k live keys | 20.3 ms | 15.5 ms |

Opening is about 10% slower on the larger logs and compaction is about a quarter faster. The code behind `get` did not change, so its difference shows how much these runs vary.

Peak heap beyond what the store keeps, for a 121 MB log on the same machine (`docs/peak-memory.txt`):

| | Before | Now |
|---|---|---|
| open | 121 MB | 0.26 MB |
| compact, 1,000,000 live keys | 121 MB | 0.26 MB |
| compact, 100,000 live keys | 12.1 MB | 0.26 MB |

## Limits

- **The disk model is still a model.** It does not damage data that was already synced, misplace sectors or acknowledge a flush without doing it. I have not cut the power on a real machine.
- **A failed fsync, a failed rollback and a restart without a reboot are not safe together.** The new process then reads bytes from the page cache that the disk does not have, and it cannot tell. Reboot in that case.
- **Damage in the last record looks like a torn write.** It is cut off and shows up only as `discarded_bytes`. Records have no sequence numbers, so a whole record missing from the middle would not be noticed either.
- **The check for damage can refuse a healthy log.** This takes a crash in the middle of a write whose value contains the bytes of a log record. With `SyncPolicy::Manual` an ordinary power loss can do it too. `OnCorruption::DiscardTail`, or `kvd --discard-after-corruption`, opens such a log at the state before the damage and deletes the rest.
- **All keys and values live in memory.** Keeping only offsets in the index would let the data exceed RAM.
- **Compaction blocks writers.** `kvd` has one mutex around the store, so every client waits while it runs.
- **The lock is advisory.** It stops other copies of this store and nothing else, and it depends on the filesystem supporting `flock`, which some network filesystems do not.
- **The TCP protocol is minimal.** Keys cannot contain spaces, values cannot contain newlines, and there is no authentication.
- **A key and value together are limited to 16 MiB.**

If I continued, I would add sequence numbers to the records first, because they would close two of the gaps above and need a new log format.
