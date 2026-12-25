# Write path and recovery path

## Write path (`put` and `delete`)

```mermaid
flowchart TD
    A[put key, value] --> B[encode record: len, crc32, payload]
    B --> C[storage.append]
    C --> D{SyncPolicy::Always?}
    D -- yes --> E[storage.sync / fsync]
    D -- no --> F
    E --> F{append or sync failed?}
    F -- no --> G[log_len += record size]
    G --> H[apply to in-memory index]
    H --> I{log over threshold and over 2x live size?}
    I -- yes --> J[compact]
    I -- no --> K[return Ok]
    J --> K
    F -- yes --> L[truncate log back to old log_len, then sync]
    L --> M{rollback worked?}
    M -- yes --> N[return Err, store still usable]
    M -- no --> O[mark store poisoned, return Err]
```

The index is updated only after the record is confirmed. The rollback on failure is the fix described in [writeup.md](writeup.md). Without it, a partial record could stay in the log and hide every later write from recovery.

## Recovery path (`Store::open`)

```mermaid
flowchart TD
    L[take the lock on wal.log.lock] --> S[open or create the log, sync directory, sync log]
    S --> B[pos = 0]
    B --> C{pos at end of log?}
    C -- yes --> J[ready]
    C -- no --> D[read and decode record at pos]
    D --> E{valid record?}
    E -- yes --> F[apply to index, pos += record size]
    F --> C
    E -- "incomplete, bad crc or bad length" --> G[search the rest of the log for a valid record]
    G --> H{found one?}
    H -- "no, a torn tail" --> I[truncate log to pos, then sync]
    H -- "yes, damage in the middle" --> K{OnCorruption}
    K -- Refuse --> X[return Err Corrupt, log unchanged]
    K -- DiscardTail --> I
    I --> J
```

The lock is an exclusive `flock` that the kernel releases when the process ends, however it ends. It sits on its own file because compaction renames a new file over the log, and a lock on the old one would then protect nothing.

The two syncs at the start make sure that whatever recovery reads is on the disk before anyone can see it. The previous process may have died between writing a record and syncing it, or between a compaction's rename and its directory sync.

Truncating before accepting new writes matters. If the damaged tail stayed in the file, the next acknowledged write would land behind it and be dropped on the following restart.

The log is read through a buffer of 256 KiB, or one record if that is larger. The search for later records uses the same buffer.

## Why a bad record is never skipped

With `SyncPolicy::Always` each record is synced before the next is written, so a crash can only damage the last one. A valid record behind a bad one means that the disk damaged acknowledged data, or that something else wrote to the file.

Skipping the bad record would bring back most of the data, and it could also return wrong answers. The lost record may have been the newest value of a key, and the store would then return the older value with no sign that anything is off. It may have been a delete, and the key would come back. The key inside a damaged record cannot be trusted either, so the store cannot even say which key is affected. For that reason `open` fails and reports the offset of the damage, the offset of the next valid record and how many follow it. The caller can choose to go back to the state before the damage, which is a state the store really was in.

## Compaction

`compact` writes one put per live key to a temp file through a 256 KiB buffer, fsyncs it, renames it over the log and fsyncs the directory. A crash leaves either the old log or the new one. A stale temp file from a crash before the rename is deleted on the next open.

```mermaid
flowchart TD
    A[write live keys to temp file] --> B[sync temp file]
    B --> C[rename temp file over log]
    C --> D[switch to the new file]
    D --> E[sync directory]
    A -- error --> F[return Err, old log still in use]
    B -- error --> F
    C -- error --> F
    E -- error --> G[mark store poisoned, return Err]
```

After the rename the old log has no name, so the store must not write to it again. If the directory sync then fails, a power loss could still bring the old name back, and writes made to the new file would be lost with it. The store refuses writes until it is reopened, and opening starts with a directory sync.

## Layers

`store.rs` decides the order of writes, syncs, renames and directory syncs. It reaches the disk through the `Storage` and `LogFile` traits in `storage.rs`, whose methods are close to single system calls. `FileStorage` implements them for real files and `SimDisk` in `sim.rs` implements them for tests, so the soak runs the same ordering logic as production.
