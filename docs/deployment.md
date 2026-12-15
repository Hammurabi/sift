# Running SIFT on one machine or a LAN

SIFT runs as a standalone Windows or Linux executable. Docker is optional. Pick one way to run each collection and keep one collector per data directory.

| Deployment | What another computer can reach |
| --- | --- |
| Native defaults | Nothing. The listener stays on `127.0.0.1:8787`. |
| Native with `--lan --bind 192.168.1.20:8787` | Search UI and query API at the named private address |
| Default Compose | The published port is on the Docker host's loopback address. |
| Compose with `SIFT_BIND_IP=192.168.1.20` | Search UI and query API at the published private address |

## Native LAN access

Use the server's own IPv4 address. Check `ip -br -4 addr` on Linux or `ipconfig` on Windows. Choose an address on the LAN adapter that your client machines can route to. In the examples the server is `192.168.1.20` and stores its index in `./web`. Replace those values for your installation.

```sh
# Continuous collection and search
sift --dir ./web --lan --bind 192.168.1.20:8787 --seed-workers 8 --crawl-workers 64

# Alternative for an existing index, without seeding or crawling
sift --dir ./web serve --lan --bind 192.168.1.20:8787
```

Use one command at a time. On Windows a local build can be run as `.\sift.exe` with `--dir D:\SIFT`. A native listener on a specific LAN IP serves that address on the server itself too. It does not open a second loopback listener.

On another computer on the LAN, open `http://192.168.1.20:8787/` or run

```sh
curl -fsS http://192.168.1.20:8787/health
curl -fsS 'http://192.168.1.20:8787/api/search?q=solar&limit=5'
```

**Treat the whole collection as readable by allowed clients.** SIFT serves plain HTTP. [Optional bearer authentication](api.md#api-access) is off by default. Use an encrypted tunnel for credentials beyond loopback. Searches can contain private terms. Use a trusted network, restrict inbound TCP to the intended clients, and keep the port off the public Internet. The HTTP API has no administrative routes. Commands such as `stop`, `remove` and `import` still require local access.

Direct LAN binding accepts private IPv4 ranges `10.0.0.0/8`, `172.16.0.0/12` and `192.168.0.0/16`. SIFT checks the TCP peer and exact Host, requires a matching HTTP Origin if supplied, and rejects cross-site browser fetches. These checks do not authenticate clients. A NAT, tunnel or reverse proxy can hide the original address. Use the numeric IP and port in the browser. Public addresses, DNS aliases and an unrestricted wildcard listener are intentionally excluded.

## Optional Linux container

From a checkout containing [compose.yaml](../compose.yaml), use Docker Engine with the Compose plugin. Use a current release. Docker documents an [older loopback publication issue](https://docs.docker.com/engine/network/port-publishing/) affecting releases before 28.0.0.

```sh
# First launch from source, on the Docker host only
docker compose up -d --build
docker compose ps
curl -fsS http://127.0.0.1:8787/health
```

The multi-stage build compiles the locked Rust dependencies. The runtime uses Alpine Linux, numeric UID and GID 10001, a read-only root filesystem in Compose, a temporary `/tmp` and persistent storage at `/data`. The container supplies `--dir /data` to SIFT for you. By default a fresh installation starts with the [bundled websites](../seeds/starter.txt), one CCI pass and ongoing live fetching. To keep the first launch offline after the build, set `SIFT_SERVE_ONLY=true` before starting it.

### Use a tested image

Download the `sift-docker-linux-amd64` artifact from a successful [container workflow](https://github.com/Hammurabi/sift/actions/workflows/docker.yml). Unzip the artifact. Load its image and use the matching Compose file from the repository.

```sh
docker load -i sift-linux-amd64.tar.gz
docker compose up -d --no-build --pull never
```

This loads the local tag `sift:local`. No registry push is required. The separate [native artifacts](https://github.com/Hammurabi/sift/actions/workflows/test.yml) run without any container tools.

If you only downloaded the image, you can use Docker directly instead of Compose. For a new collection on the host alone, run

```sh
docker run -d --name sift --init --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp:rw,noexec,nosuid,nodev,size=64m \
  -v sift-data:/data -p 127.0.0.1:8787:8787 sift:local
```

To publish on a LAN, replace the port mapping with `-p 192.168.1.20:8787:8787 -e SIFT_BIND_IP=192.168.1.20` using your server's address. If you change the host port, also set `-e SIFT_PORT=18787` to match it. A standalone volume named `sift-data` is distinct from Compose's project-prefixed volume.

### Configure the service

The example [environment file](../.env.example) lists the available settings. Save the values you want in `.env` next to `compose.yaml` so they apply on future recreations. A minimal LAN example follows.

```dotenv
SIFT_BIND_IP=192.168.1.20
SIFT_PORT=8787
SIFT_SEED_WORKERS=8
SIFT_CRAWL_WORKERS=64
SIFT_MAX_STORAGE=2TB
```

Run `docker compose up -d` again after editing the file. Compose publishes the one selected IP and port. The server listens inside the container on `0.0.0.0:8787` with `--lan --allow-host` set to the exact published address. The health check uses container loopback. Keep the container network private and avoid sharing it with unrelated workloads.

| Environment setting | Behavior |
| --- | --- |
| `SIFT_SERVE_ONLY=true` | Serve search. Disable archive ingestion, live crawling and periodic work. |
| `SIFT_NO_SEED=true` | Pause Common Crawl. Live crawling can continue from saved schedules, `SIFT_START_URL` or explicitly registered sites. |
| `SIFT_NO_CRAWL=true` | Pause live requests. Automatic seeding can still run. |
| `SIFT_SEED_LIST` | UTF-8 file inside the container. Newly added sites register on startup. See [website lists](#website-lists). |
| `SIFT_STARTER_SITES=true` | Explicitly include the bundled sites, even with a custom list or Common Crawl disabled. |
| `SIFT_NO_STARTER_SITES=true` | Suppress automatic registration of the bundled sites. Existing schedules stay in place. |
| `SIFT_SEED_SOURCE=both` and `SIFT_SEED_FILES=10` | On a new selection, sample CCI and stream ten WET files. Without a positive WET limit, `both` and `wet` select the entire multi-terabyte archive. |
| `SIFT_TOKEN_COMPRESSION=true` | Try the bundled lossless tokenizer on new writes. No model download. |
| `SIFT_DISCOVERY=true` | Enable sparse discovery and token compression. Some words will be absent from searches. |
| `SIFT_TARGET_PAGE_BYTES`, `SIFT_PREMIUM_PERCENT` | Discovery targets, default 640 bytes per document and 3% of managed bytes for eligible premium pages. |
| `SIFT_API_KEY`, `SIFT_API_RPM` | Optional bearer key and shared authorized API requests per minute. Both limits are off by default. Keep secrets out of logs, images and source control. |
| `SIFT_NEWS_REFRESH_MINUTES` | Optional feed and recent-news cadence, 5 to 1,440 minutes. Zero disables the override. |
| `SIFT_INTEGRITY_INTERVAL_SECS`, `SIFT_EMERGENCY_FREE_BYTES` | Automatic integrity sampling every 86,400 seconds by default. Pause automatic work at the configured SIFT budget reserve. A zero value disables the corresponding control. |
| `SIFT_EMERGENCY_READ_ONLY=true` | Start a search-only recovery listener with no automatic writer. The database must exist. |
| `SIFT_DIRECT_PACK=true` | Build compressed batches directly during automatic WET ingestion. Off by default. CCI discovers URLs and has no body text to pack. |
| `SIFT_USER_AGENT` | Supply a descriptive crawler identity with your public contact URL. |
| `SIFT_RAM_MB` | Managed RAM target in MiB. Default 1024. The [memory plan](operations.md#memory-budget) is shared across workers. Allow extra room under a container memory limit. |
| `SIFT_WAL_MIB_PER_HOUR` | Optional [write pacing](operations.md#write-pacing) for automatic collection. Default 0 monitors traffic without pausing. |
| `SIFT_SSD_WRITE_BUDGET_GB_DAY` | Optional daily write target in decimal GB. See [SSD settings](#ssd-settings) for the endurance calculation and monitoring. |
| `SIFT_DISPLAY_BUDGET_BYTES` | Optional compressed title and body target for new automatic-tier writes, 64 to 2,097,152 bytes per document. SIFT adjusts the target for quality and novelty and keeps at least a compact record. Explicit tiers keep their requested behavior. |
| `SIFT_QUERY_CACHE_MIB` | Total HTTP result cache in MiB, shared as separate worker budgets. Default 8, limited to 5% of the memory plan. Zero disables caching for automatic and search-only deployments. |
| `SIFT_MAX_STORAGE` | Set an operating budget, from 16 MiB through 2 TB. Leave unset to use the stored setting or the 1 TB default. |

See [automatic collection](operations.md#automatic-collection) for worker ranges, one-time selection rules and maintenance. Use a volume quota for a hard physical storage boundary. The archive and live queue survive restarts. SIFT never keeps remote WET input files.

### Website lists

With both starter switches set to `false`, SIFT chooses the bundled list only on a fresh, empty collection with live crawling and CCI enabled and no custom list or start URL. Set at most one starter switch to `true`. Pausing Common Crawl leaves site discovery and saved revisits active. To begin with just your own websites, use the following settings on a fresh collection.

```dotenv
SIFT_NO_SEED=true
SIFT_SEED_LIST=/input/websites.txt
```

Create a UTF-8 file named `websites.txt` beside `compose.yaml`. Use one public website or URL per line. Blank lines and lines starting with `#` are ignored. A bare domain uses HTTPS. Keep the file within 8 MiB and 100,000 sites per registration. Make it readable by the container user. A seed is a starting point and the crawler can follow links to other hosts.

```text
# Reference sites
www.rfc-editor.org
https://www.w3.org/TR/
```

`SIFT_SEED_LIST` is a path **inside the container**. Mount the file read-only with a local `compose.override.yaml` alongside `compose.yaml`. If you already mount a host data directory at `/data`, you can instead place the file in that directory and use `SIFT_SEED_LIST=/data/websites.txt` without an override.

```yaml
services:
  sift:
    volumes:
      - type: bind
        source: ./websites.txt
        target: /input/websites.txt
        read_only: true
        bind:
          create_host_path: false
```

```sh
docker compose config --quiet
docker compose up -d --build
docker compose exec -T sift sift --dir /data seeds
```

The last command reports registered sites and sites waiting for queue space. The collection records each canonical seed once. Restarting preserves due dates and resumes waiting work. To pick up edited lists, recreate the service with `docker compose up -d --force-recreate`. Keep the configured file available on every startup. Removing a line does not cancel an existing crawl. To stop reading the file, unset `SIFT_SEED_LIST` and remove the optional mount before recreating the service.

### SSD settings

Leave SSD settings unset to keep the default monitoring behavior. Set `SIFT_SSD_WRITE_BUDGET_GB_DAY` for a daily target, or provide both `SIFT_SSD_TBW` and `SIFT_SSD_TARGET_YEARS` to derive one from the remaining rated writes. Supply `SIFT_SSD_WRITTEN_TB` for host writes already consumed, in decimal TB. It defaults to zero. Update this value when revising the deployment budget.

```dotenv
SIFT_SSD_TBW=1200
SIFT_SSD_WRITTEN_TB=200
SIFT_SSD_TARGET_YEARS=10
SIFT_SSD_WRITE_BUDGET_GB_DAY=100
```

Here 1,000 TB spread over ten years gives about 274 GB per day. The smaller explicit target of 100 GB per day wins. SIFT reserves roughly half for checkpoints and other costs when converting the daily target to WAL pacing. An explicit positive `SIFT_WAL_MIB_PER_HOUR` can tighten this allowance.

On Linux, `SIFT_SSD_DEVICE=nvme0n1` optionally samples the kernel counter at `/sys/class/block/nvme0n1/stat`. Use the actual device name without `/dev/` and verify that the counter is visible inside the container. If the name is wrong or the counter is inaccessible, startup fails. Leave the setting unset on hosts that hide these counters. No additional capabilities, device mounts or privileged mode are required.

Device counters include writes from other processes. Collection can pause when device traffic or WAL activity runs ahead of the configured budget. Existing transfers can finish, and session counters reset on restart. These controls help manage host traffic. They cannot enforce an absolute device limit or predict SSD lifetime. Explicit CLI subcommands run with their own arguments and bypass automatic collection settings.

### Choose a disk

The default named volume belongs to the Compose project. Keep the project name and directory stable or explicitly mount a dedicated host path. To choose a local disk, prepare a new empty directory on the mounted filesystem and ensure the service user can write to it.

```sh
# On a standard rootful Docker host, for a new directory only
sudo install -d -m 0750 -o 10001 -g 10001 /srv/sift
```

Add `SIFT_DATA_DIR=/srv/sift` to `.env` before the first launch. For rootless Docker or user namespace remapping, use the host identity corresponding to container UID 10001. Use a local filesystem that supports SQLite WAL locking. Keep backups on a separate disk.

Changing the mount selects a different data directory. It does not migrate a collection. To move a native store, stop all readers and writers first, back up the entire directory including any SQLite sidecars, and provide the container with a writable copy. Use `SIFT_SERVE_ONLY=true` to verify existing search results before enabling collection.

### Operate and verify

```sh
docker compose logs --tail 50 sift
docker compose exec -T sift sift --dir /data stats
docker compose exec -T sift sift --dir /data search solar
docker compose stop
docker compose start
```

The automatic service handles Docker stop by requesting a local SIFT shutdown. Compose uses `restart: unless-stopped`. The Docker daemon must start on boot for that policy to apply after a reboot. Use `docker compose stop` to leave it stopped. Running the native `stop` subcommand inside an active container can trigger the restart policy.

`docker compose down` removes the service and retains its named volume. **Do not use `down -v` on a collection you want to keep.** To update from source, back up the store and run `docker compose up -d --build`.

| Symptom | Check |
| --- | --- |
| Address unavailable | Confirm the selected address belongs to the server and the port is free. |
| Host works, another PC times out | Check the published interface, client route, network isolation and firewall. Use the LAN address from the client. |
| HTTP 403 | Check the exact IP and port in the URL and any Origin header. Avoid a hostname alias. |
| Empty index after restart | Confirm the Compose project, mount and directory before starting new collection. |
| Permission denied under `/data` | Check the mounted path and effective UID/GID mapping. |

## Optional JavaScript worker

Use the [rendering guide](rendering.md) for the separate, network-isolated browser and startup checks. The ordinary Compose file runs the two native stages without a browser. The additional `compose.render.yaml` file enables the third stage, reserves a dedicated socket volume and accepts `SIFT_RENDER_WORKERS=1` or `2`. Both configurations use the same SIFT data mount when run under the same Compose project.
