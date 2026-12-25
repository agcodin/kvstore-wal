# A failed write that quietly ate the next ones

I built a small key-value store in Rust. It keeps an ordered in-memory index and writes every change to an append-only log first. Each log record has a length, a CRC-32 and a payload, and on startup the store replays the log and stops at the first record that is torn or fails its checksum. Compaction rewrites the log as one put per live key, using a temp file and an atomic rename.

Most of the testing went into one question. If the process dies at any point, or a disk call returns an error, does the store still keep everything it told the caller was saved? The first half of this post covers the bug that my first soak harness found. The second half covers four more that turned up when I made its simulated disk less forgiving.

## How I tested it

The first layer was ordinary. There are unit tests for the record format, property tests that compare the store against a `BTreeMap` through random puts, deletes, scans, compactions and reopens, and two sweeps over a real log file. The sweeps take a 30-record, 678-byte log, cut it at every byte offset, and flip bytes at every offset with three different masks. Every case has to recover to exactly the state after the last intact record, and a write made after recovery has to survive another restart. All of these passed on the first run.

The second layer is a soak harness. The store only touches its file through a five-method trait (read, append, sync, truncate, replace), so I wrote a simulated disk behind that trait. Appended bytes sit in a pending buffer until a sync moves them to durable storage. A simulated power loss keeps the durable bytes plus a random prefix of the pending ones, and sometimes garbles the last few bytes of that prefix. The disk can also be told to fail one call while staying up, or to die in the middle of a call. A failed append writes a random prefix of the record before it returns the error.

Each soak run does 20 to 200 random operations against a store on that disk, mirrors acknowledged writes in a model, and injects faults and idle power losses along the way. The contract it checks is short. An acknowledged write is never lost. A write that returned an error has no effect. A write interrupted by a crash may or may not be there, but nothing else may differ from the model.

## What it found

My first version of the append path looked like this.

```rust
self.storage.append(&buf)?;
if self.opts.sync == SyncPolicy::Always {
    self.storage.sync()?;
}
self.log_len += buf.len() as u64;
```

I ran 10,000 seeded runs and 7,566 of them reported a violation. That number is high because the fault rate is high, and it lumps together at least two symptoms. The first seed already showed one. After a crash, a key held an older value than the last acknowledged put. Another failure was reported as acknowledged data lost after a power loss.

The common thread, once I looked at what the simulated disk had done, was a failed append. If the disk accepts part of a record and then returns an error, those bytes stay at the end of the log. The store reports the error and carries on, and the next put appends its record after the partial one and syncs successfully. The caller got an acknowledgement. But on the next startup, recovery reads the partial record, fails the length or checksum test, and stops there. Every record behind it is discarded, including the ones that were acknowledged.

I did not trace all 7,566 failures back to this cause by hand. I wrote a deterministic test instead. It makes the next append fail midway, then does a successful put, then power-cycles and reopens. It failed on the first seed I tried, with the later key missing.

Writing that test made me look at the neighbouring case. If the append completes but the sync returns an error, the record is complete and valid in the page cache. The store reports failure, but a later successful sync makes the record durable, so a write the caller was told had failed reappears after a restart. I added a second test for this one. On the old code it failed with the failed key present, where the test expected it to be absent. I found this second case by reasoning about the first, and the soak harness did not report it separately.

## The fix

Both cases come from the same mistake. The store treated an error as if nothing had changed on disk, when the log might have been extended by an unknown amount. The fix is to roll the file back to the last length the store had confirmed.

```rust
if let Err(e) = written {
    let rolled_back = self.storage.truncate(self.log_len)
        .and_then(|()| self.storage.sync());
    if rolled_back.is_err() {
        self.poisoned = true;
    }
    return Err(e.into());
}
```

If the rollback itself fails, the store cannot know what the file holds. It marks itself poisoned and refuses further writes until it is reopened, at which point recovery cuts the log back to the last valid record. The two tests stay in `tests/regression.rs`.

After the change, the same 10,000 seeds reported zero violations, and so did a run of 200,000 seeds that took about 21 seconds. The harness is also part of `cargo test` as a 2,000-seed smoke run, so CI runs it on every push.

## Making the simulated disk less forgiving

Zero violations only means that the contract holds against my model of a disk, and that model was narrow. It could lose or garble the end of the log. It could not reorder writes, and it could not lose a rename.

The reason was the trait itself. Replacing the log during compaction was one call, `replace`, and the simulated disk treated it as atomic. The real version is a write, an fsync, a rename and an fsync of the directory, and no test could see inside it. I moved the trait down to those single steps, so the store decides their order and the simulated disk can break any of them. The disk also learned some worse habits.

- Unsynced writes are split into sectors, and a power loss keeps or drops each sector on its own. A later write can survive when an earlier one did not.
- A file creation or a rename lasts only once the directory is synced. Until then a power loss can undo it.
- A failed fsync keeps part of the data and forgets the rest, and the next fsync reports success. Linux behaves this way after a writeback error.
- A crash can kill only the process, which leaves unsynced data in the page cache for the next open to read.
- Faults can hit recovery too, and several calls in a row can fail.

I also added a second workload for `SyncPolicy::Manual`, where the caller syncs. After a power loss that store has to hold some state it really passed through, no older than the last successful sync.

I ran the same 10,000 seeds against the code that had passed 200,000. With `Always` 3,329 of them failed, and with `Manual` 5,352 did. Writing out the steps in order had already made me suspect most of the causes, and the soak confirmed them and showed how often each one mattered. The table shows the failures left after each fix, each one added on top of the last.

| | `Always` | `Manual` |
|---|---|---|
| before | 3,329 | 5,352 |
| sync the directory after creating the log | 410 | 4,143 |
| stop using the old log after a compaction's rename | 265 | 4,085 |
| sync the log on open | 0 | 476 |
| refuse writes after a failed `sync` | 0 | 0 |

### A log with no name

Opening a new store created `wal.log` and never synced the directory. An fsync on the file makes its contents durable, and POSIX does not promise that it does the same for the name. A power loss soon after the first writes could remove the file along with everything acknowledged so far. Common Linux filesystems are kinder than that in practice, so I doubt that anyone would hit this often.

### Writing to a deleted file

This one is the worst of the four, because it needs no crash to lose data. Compaction ended like this.

```rust
self.storage.rename_temp()?;
self.storage.sync_dir()?;
self.file = self.storage.open_log()?;
```

If the directory sync fails, the function returns early and `self.file` is still the old log. The rename has already happened, so that file has no name any more. The store keeps appending to it, every append and fsync succeeds, and the caller is told that each write is saved. The next open reads the new file and none of those writes are in it. Automatic compaction made it worse because it ignored the error on purpose, on the theory that a failed compaction only costs space.

The store now switches to the new file right after the rename. If the directory sync fails it also refuses further writes, because a power loss could still bring back the old log without them.

### Reading what the disk does not have

Suppose the process dies after writing a record and before syncing it, while the machine stays up. The next open reads the record from the page cache and serves it. A client has now seen the value, and nothing has made it durable, so a power loss can take it away again. Recovery now syncs the log before it reads it.

### An fsync that fails and then succeeds

`Store::sync` returned the error when an fsync failed, and it let the caller try again. After a writeback error Linux can mark the lost pages as clean, and then the second fsync has nothing to write and returns success. The store passed that success on as a promise. It now refuses writes after a failed sync until it is reopened. PostgreSQL had the same problem and settled on the same answer, which is to stop and recover from the log.

Each of the four has a test in `tests/regression.rs` that fails on the old code. After the fixes and the two changes described below, the same 10,000 seeds pass in both modes, and so do 200,000 seeds in a run that took 113 seconds.

## Checking that the harness can fail

A soak that reports zero could also be a soak that checks nothing. The harness counts what it did, and in the 200,000 seeds it cut the power 3.6 million times and killed only the process 2 million times. In 555,588 of the power losses some bytes survived behind an unsynced write that did not. It undid 129,415 directory changes and dropped data in 495,919 failed syncs.

I also broke the store on purpose, one change at a time, and ran 10,000 seeds against each version.

| Change | `Always` failures | `Manual` failures |
|---|---|---|
| no fsync of the temp file before the compaction rename | 2,729 | 6,241 |
| no rollback of a failed append | 7,845 | 4,856 |
| a failed rollback does not stop later writes | 4,992 | 2,609 |
| a failed directory sync after the rename does not stop later writes | 37 | 20 |
| recovery does not sync after cutting the tail | 0 | 1 |
| recovery leaves the damaged tail in place | 8,090 | 8,736 |
| recovery skips a bad record and goes on | 0 | 4,919 |

The single failure in the fifth row says that this harness is weak there. With `Always` I would expect none, because the next write syncs the file anyway before it is acknowledged. The last row fails only with `Manual`, because that is the only mode in which this disk can damage a record that has others behind it.

## Damage in the middle of the log

Recovery used to stop at the first bad record and cut off everything behind it, wherever the bad record was. For a torn last write that is right. For a flipped bit in an old record it deleted every newer write, and the only trace was a byte count.

The two cases can be told apart most of the time. With `Always` each record is synced before the next one is written, so a crash can only damage the last record. If a valid record exists anywhere behind the bad one, acknowledged data was damaged. The store now looks for one, and if it finds it, `open` fails with the offset of the damage and leaves the file alone. The sweep that flips every byte of the 30-record log now expects that error for each of the first 29 records.

I considered skipping the bad record and carrying on, and decided against it. The damaged record may have been the newest value of a key, and then the store would return the older value as if it were current. It may have been a delete, and then the key would come back. The key inside a damaged record cannot be trusted, so the store could not even warn about the right one. The last row of the table above is that design, and almost half of the seeds ended up in a state the store had never been in. A caller who prefers to lose the tail can ask for that with `OnCorruption::DiscardTail`, which goes back to the state just before the damage.

This has three weak spots that I know of. Damage in the last record looks exactly like a torn write, so it is cut off and reported only as discarded bytes. A value that happens to contain the bytes of a log record can make a torn last write look like damage, and the store then refuses to open when it could have. With `Manual`, a power loss can leave a gap between unsynced records without any damage, so that mode is better off with `DiscardTail`.

## What this does not show

The simulated disk still only produces failures I thought to write down. It does not corrupt data that was already synced, return stale or misplaced sectors, or acknowledge a flush that it did not do. The records carry no sequence numbers, so a whole record that went missing between two others would not be noticed.

One hole I know about is not fixed. If an fsync fails, the rollback fails too, and the process is restarted without a reboot, then the new process reads bytes from the page cache that the disk does not have. No fsync will write them, and the store cannot tell. The soak avoids this case by cutting the power instead, and only a reboot is safe there.

I have not cut the power on a real machine. The nearest test on real files kills the server with `kill -9` while a client is writing, which checks the process and the file handling but leaves the page cache intact.

## Some numbers and a tradeoff

These come from criterion on an Apple M5 Pro with macOS 26.7.1 and 100-byte values, and each is the middle of three runs. A put without fsync took about 1.4 microseconds. A put with an fsync on every write took about 3.09 milliseconds, more than 2,000 times as long, so durability dominates the cost of a write. Reads from the in-memory index took about 107 nanoseconds. Opening a log of 1,000,000 records and 121 MB took 180 milliseconds, which is about 5.6 million records per second. Compacting a 60.5 MB log with 100,000 live keys, each written five times, took about 15.5 milliseconds.

Recovery and compaction used to hold the whole log or the whole new snapshot in memory. For the 121 MB log that was 121 MB on top of the index, and with streaming it is 0.26 MB. Opening got about 10% slower between the old version and this one, which adds the two syncs, the lock and the buffered reads. I did not measure how much each of them costs.

The tradeoff I chose is that the store prefers to stop. It refuses writes after a failure it cannot undo, and it refuses to open a log with damage in the middle. Both turn a possible wrong answer into an outage that someone has to look at, and for a store whose only job is to keep what it was given I think that is the better failure.
