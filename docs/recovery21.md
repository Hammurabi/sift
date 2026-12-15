# Operating the 0.21a rolling snapshot experiment

Use a backup or a disposable copy for testing. The 0.21a reader opens 0.19a and 0.20a snapshots. A newly written frame can use a representation that those binaries cannot read. Preserve a matching binary and a consistent backup before upgrading. Keep the SQLite manifest and its referenced files together.

## Failure boundaries

Search can keep using a committed generation while publication is stopped. For independent process lifetimes, use the [Ubuntu service pair](../deploy/ubuntu/split21.md). The search process opens read-only database connections, and the collector starts separate snapshot compiler processes. SQLite may still need directory access for its WAL sidecars. Keep the WAL and SHM with the database. A read-only filesystem with missing sidecars can prevent startup.

| Event | Automatic behavior | Remaining limit |
|---|---|---|
| Filesystem margin or inode floor reached | Pause background work. Release the marked recovery file when the volume is measurably low. While running, increase the free-space floor by the released bytes. | Other writers can consume these bytes. An unsuccessful capacity probe pauses collection without releasing the reserve. |
| Rapid drain | Pause after two consecutive drains with less than 30 seconds estimated headroom. Resume after three safe samples with no estimated drain or over 90 seconds left. | Sudden external allocations can outrun sampling. Every publication still needs a successful allocation and commit. |
| WAL at its pause threshold | Stop starting automatic rewrites and try a passive checkpoint and a nonblocking truncation. | Long readers can keep frames pinned. An in-flight transaction or an independent importer can overshoot the threshold. |
| Automatic startup runs out of space | Combined mode checks SQLite, the Atlas feed and live snapshot before attempting a read-only listener. | Startup needs a readable, valid store and enough memory. A failed integrity check prevents fallback. Restore space and restart to resume writes. |
| Compiler or publisher dies | The SQLite transaction selects the committed manifest. A locked cleanup pass can reclaim marked abandoned generations before the next build. | A surviving worker keeps its own lock. Invalid or unmarked data is left for inspection. |
| Collector dies | The separate reader continues serving its last usable snapshot and checking withdrawal masks. systemd can restart collection independently. | A combined process shares its lifetime with its HTTP service. |
| New view exceeds reader allowance | Refuse that allocation. On reload keep the prior view. On initial read-only startup refuse to bind until the rolling view loads. | A stale generation delays additions. Check publication lag and memory headroom. |
| Wrong mount, token or replaced directory | A guarded startup refuses to initialize an absent database. Workers inherit the expected identity. Unix rechecks directory and database device and inode. | A hot path can race an external filesystem replacement. The guards assume a private store and a trusted operator. |

The combined Ubuntu slice allows 40 GiB, with 24 GiB for search and 16 GiB for collection and its workers. The kernel can kill a service at its cgroup limit. Reader admission tracks estimated decoded segment bytes across overlapping generations. SQLite, caches, intermediate decoding buffers and allocator overhead still contribute to RSS. The importer bounds the input window, and the search process still loads the rolling index into memory. Size the collection against observed reader memory.

## Storage accounting

The logical budget covers published snapshots, the database, sidecars, pending changes, reserved stages and configured reserve files. The dynamic writer estimates a simultaneous WAL and checkpoint, including a pinned log. It uses the smaller of collection and filesystem headroom. A replacement cannot spend space from its predecessor until retirement. A preallocated empty workspace can be moved into the next stage. A live or retired snapshot inode is never overwritten for reuse. Overlapping readers can keep an unlinked file physically allocated, which reduces filesystem headroom.

On Linux, SIFT attempts `posix_fallocate` before writing the immutable payload. On filesystems without it the payload must actually be written. Recovery and workspace files are built in a private marked directory, synced and renamed. A process killed during allocation leaves its temporary payload charged and eligible for cleanup. A WET append sets a durable marker before installing its first shard. Until commit or cleanup, admission takes the larger of the outstanding manifest charge and files physically present at the expected snapshot paths.

The [benchmark](snapshot21.md) uses default zero-sized optional reserves. Add any configured recovery and workspace bytes to your deployment estimate. For example, a 256 MiB reserve plus a 64 MiB workspace costs 335,544,320 bytes when both are present. That adds 335.54 B/page at one million pages or 0.34 B/page at a billion pages. The physical free-space margin stays outside the collection and must remain available on the mount.

| Option | Default | Scope |
|---|---:|---|
| `--min-disk-free` | 8 MiB | Free space on the actual volume. Unix filesystems reporting fewer than 16 free inodes are treated as full. |
| `--emergency-free-bytes` | 0 | Additional margin within the stored collection limit. |
| `--recovery-reserve` | 0 | Provision at automatic writer startup. If enabled use 4 KiB to one quarter of the stored budget. |
| `--swap-workspace` | 0 | Refill a blank extent after successful dynamic publication if space allows. Same size range as the recovery file. |
| `--max-wal-bytes` | 0 | Automatic pause threshold. Zero disables it. |
| `--reader-limit` | 0 | Estimated resident rolling segment admission. Zero disables it. |
| `--required-mount` | unset | Require an existing directory on a separate Unix mount. |
| `--store-id` | unset | Require an initialized store and a matching existing `sift.id`. |
| `--collector-only` | off | Run background services without a listener. |
| `--emergency-read-only` | off | Explicit search-only service. For suspected damage first run the full `check` command. |

Pass runtime settings on every start. Collection limits persist. Changing an existing reserve size requires deliberate operator action. Monitor `/api/stats` fields `volume`, `runtime.integrity` and `atlas_reader`. In split mode the HTTP process reports its own thresholds and read-only state, and the collector writes its pause state to the shared heartbeat. Check heartbeat age, generations, a known search and actual free space. A healthy TCP listener alone cannot establish freshness.

## Appending a WET stream

Use the following command on a new experimental directory or a compatible dynamic snapshot store. The example uses a 4 GiB process plan and 20,000-page windows. Set the logical storage limit separately for the destination.

```bash
sift --dir /data/sift/trial --ram-mib 4096 --balanced --snapshot-swap --staged \
  import /data/incoming/collection.wet.gz --format wet --publish-pages 20000
```

The parser accepts windows of 1 through 32,768 pages. It also flushes at an estimated expanded input allowance of half the Atlas plan capped at 160 MiB. Tokenization, sorting, compression and SQLite add memory beyond that input. Each completed window is durable. A later parser failure leaves earlier windows visible. Replay the same archive after recovery. Duplicate URLs and bodies are checked, and blocked URLs stay blocked. Handle conflicting URLs as explicit recrawls through the normal update path. Publish pending edits before resuming the append path. Check `stop`, `indexed`, `duplicate`, `blocked` and `skipped_conflicting_urls` in the report.

## Recovery procedure

1. Stop the collector and any manual writers. Keep the separate reader running if queries are healthy.
2. Verify the intended mount, filesystem identity, capacity, free inodes and quota. Identify external storage users, long read transactions and memory pressure.
3. Free room outside the live store or increase capacity. Preserve database sidecars, the manifest, generations and marked reservations. Avoid manual deletion of snapshot directories.
4. With the expected mount and store token, run `sift --dir /data/sift/live --required-mount /data --store-id "$id" check`. If integrity fails, preserve the volume for diagnosis and restore a known consistent backup in a separate location.
5. Restart the writer. Confirm publication resumes, the reader follows it, known queries work and removed URLs stay absent. Replace the combined process if it entered automatic read-only mode.

Fault tests simulate specific system call failures and process deaths on small private stores. They do not prove protection against hardware loss, power failure, controller cache loss, filesystem corruption, every crash point or system-wide memory exhaustion.
