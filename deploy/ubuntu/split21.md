# Independent search and collection on Ubuntu

These optional systemd units share one **existing** SIFT 0.21a rolling snapshot store. The search service follows committed generations on localhost. The collector runs Skim, publication workers and maintenance without an HTTP listener. Restarting one service leaves the other running. Both require the correct mounted volume and store identity.

## Resource limits

Use cgroup v2 with memory accounting. The supplied `sift.slice` caps the two services together at 40 GiB with swap disabled.

| Unit | SIFT process plan | MemoryHigh | MemoryMax |
|---|---:|---:|---:|
| Search | 20 GiB | 22 GiB | 24 GiB |
| Collector and publisher | 10 GiB | 14 GiB | 16 GiB |

The process plan sizes managed buffers. The kernel applies each service limit to its processes and charged cache. Search separately limits estimated decoded segments to 8 GiB including replacements. Verify that the current generation and one replacement fit before deployment. An oversized generation can fail to load. SIFT opens the database read-only in search, with directory access for SQLite WAL sidecars.

The collector keeps the store's saved storage budget. Choose that budget for the actual volume and other occupants before enabling collection. The example requires 8 GiB free on the filesystem, charges a 256 MiB recovery file to the collection and pauses writes for a checkpoint at 1 GiB of WAL. Leave additional space for updates, filesystem overhead and temporary files. Adjust thresholds before first use, including matching an existing recovery file's size.

## Installation

Install the 0.21a binary at `/opt/sift/bin/sift`. Use a dedicated `sift` service account with access to the existing store and a writable private `tmp` directory beside it on the same volume. Back up the store. Stop and disable any previous `sift-live.service` and `sift-atlas.timer` that use it, and wait for any active refresh to finish. Use a single collector.

Run the following from this directory in Bash. Adapt the two paths first. Use simple absolute paths with no whitespace or shell metacharacters. Confirm the filesystem UUID shown by `findmnt` against your deployment record before assigning an identity.

```bash
mount=/data
root=/data/sift
findmnt --mountpoint "$mount" -o TARGET,SOURCE,UUID
```

The first run creates a UUID only if the existing store has no `sift.id`. Record the UUID independently. For a restart use the installed units with their original expected identity.

```bash
set -eu
mountpoint -q "$mount"
test -s "$root/live/sift.sqlite3"
test -d "$root/tmp"
test "$(stat -Lc %d "$root/live")" = "$(stat -Lc %d "$mount")"
if ! sudo -u sift test -e "$root/live/sift.id"; then
    sudo -u sift bash -ec 'set -C; umask 077; cat /proc/sys/kernel/random/uuid > "$1"' _ "$root/live/sift.id"
fi
id=$(sudo -u sift cat "$root/live/sift.id")
[[ $id =~ ^[A-Za-z0-9._-]{1,128}$ ]]
sudo -u sift /opt/sift/bin/sift --dir "$root/live" --required-mount "$mount" --store-id "$id" check
stage=$(mktemp -d)
cp sift.slice "$stage/"
for unit in sift-search21.service sift-collector21.service; do
    sed -e "s|@MOUNT@|$mount|g" -e "s|@ROOT@|$root|g" -e "s|@STORE_ID@|$id|g" "$unit" > "$stage/$unit"
done
systemd-analyze verify "$stage"/*
sudo install -m 0644 "$stage"/* /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now sift-search21.service
```

Verify readiness with `curl -fsS http://127.0.0.1:8787/api/stats` and a known query. Check the loaded Atlas document count and publication. The health endpoint alone only confirms that HTTP responds. Then run `sudo systemctl enable --now sift-collector21.service` to resume crawling and automatic publication. A one-hour interval still allows earlier batch publication.

For recovery stop only `sift-collector21.service`, inspect its journal and free space, and check the directory before restarting it. Leave SQLite sidecars and snapshot files intact. Watch both services with `systemctl status sift-search21.service sift-collector21.service`.
