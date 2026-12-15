#!/usr/bin/env bash
# Run from a Linux checkout after "docker compose build". No live collection.
set -euo pipefail
cd "$(dirname "$0")/.."

project="sift-check-$(cat /proc/sys/kernel/random/uuid)"
compose=(docker compose -f compose.yaml -p "$project" --env-file /dev/null)
unset SIFT_DATA_DIR SIFT_START_URL SIFT_SERVE_ONLY SIFT_SEED_LIST SIFT_STARTER_SITES
unset SIFT_NO_STARTER_SITES SIFT_DIRECT_PACK SIFT_SSD_TBW SIFT_SSD_TARGET_YEARS
unset SIFT_SSD_WRITTEN_TB SIFT_SSD_WRITE_BUDGET_GB_DAY SIFT_SSD_DEVICE SIFT_DISPLAY_BUDGET_BYTES
export SIFT_NO_SEED=true SIFT_NO_CRAWL=true SIFT_BIND_IP=127.0.0.1
# Exercise a host port different from the container's fixed port.
SIFT_PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("", 0)); print(s.getsockname()[1])')
export SIFT_PORT

# Refuse to run the cleanup against any volume outside our temporary project.
"${compose[@]}" config --format json | jq -e --arg prefix "${project}_" '
  (.services.sift.volumes | any(.target == "/data" and .type == "volume")) and
  (.volumes | length > 0 and all(.[]; (.name | startswith($prefix)) and (.external != true)))
' >/dev/null
cleanup() {
    if (( $? != 0 )); then "${compose[@]}" logs --no-color sift || true; fi
    "${compose[@]}" down --volumes
}
trap cleanup EXIT

start() {
    "${compose[@]}" up -d --no-build --pull never --force-recreate --wait --wait-timeout 90
    container=$("${compose[@]}" ps -q sift)
    docker inspect "$container" | jq -e --arg ip "$SIFT_BIND_IP" --arg port "$SIFT_PORT" '
      .[0] | .State.Health.Status == "healthy" and
      .Config.User == "10001:10001" and
      .NetworkSettings.Ports["8787/tcp"] == [{"HostIp": $ip, "HostPort": $port}] and
      (.Mounts | any(.Destination == "/data" and .Type == "volume" and .RW))
    ' >/dev/null
    endpoint="$SIFT_BIND_IP:$SIFT_PORT"
    base="http://$endpoint"
    request /health | jq -e '.ok' >/dev/null
    if [[ ${SIFT_SERVE_ONLY:-false} == true ]]; then
        # A fresh heartbeat on this volume should have been closed by SIGTERM.
        request /api/stats | jq -e '.runtime.running == false and .queue == 0' >/dev/null
    else
        request /api/stats | jq -e '
          .runtime.running and .runtime.bootstrap.state == "disabled" and
          .runtime.crawl.state == "paused" and .queue == 0
        ' >/dev/null
    fi
}

request() {
    curl --noproxy '*' -fsS --max-time 10 "$base$1"
}

expect_status() {
    local expected=$1 path=$2 actual
    shift 2
    actual=$(curl --noproxy '*' -sS --max-time 10 -o /dev/null -w '%{http_code}' "$@" "$base$path")
    if [[ $actual != "$expected" ]]; then
        echo "$path returned $actual, expected $expected" >&2
        return 1
    fi
}

check_search() {
    request /api/stats | jq -e '.documents == 6' >/dev/null
    request '/api/search?q=solar' | jq -e '.results | any(.url == "https://energy.example/solar/storage")' >/dev/null
    expect_status 200 /
    expect_status 200 /api/search -H "Origin: $base" -H 'Content-Type: application/json' -d '{"q":"solar"}'
    expect_status 403 /api/stats -H 'Host: unrelated.example'
    expect_status 403 /api/stats -H 'Origin: http://unrelated.example'
    expect_status 403 /api/stats -H 'Sec-Fetch-Site: cross-site'
    expect_status 405 /api/stats -X POST
    expect_status 404 /admin
    echo "Search and request policy passed on $endpoint"
}

docker run --rm --pull never --network none sift:local --help >/dev/null
docker run --rm --pull never --network none sift:local seeds --starter-sites --max-queue 3 |
    jq -e '.registered == 71 and .queued == 3 and .waiting == 68' >/dev/null
start
original=$container
"${compose[@]}" exec -T sift sift --dir /data import - --format jsonl <examples/pages.jsonl |
    jq -e '.indexed == 6' >/dev/null
check_search
start
[[ $container != "$original" ]]
check_search
echo "The named volume retained all six documents after container replacement."

# Check the exit code before recreating the same volume in search-only mode.
"${compose[@]}" stop sift
docker inspect "$container" | jq -e '.[0].State | .Status == "exited" and .ExitCode == 0' >/dev/null
export SIFT_SERVE_ONLY=true
private_ip=$(ip -o -4 addr show up scope global | awk '
    !found && $4 ~ /^(10\.|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.)/ {
        split($4, addr, "/"); print addr[1]; found=1
    }
')
if [[ -n $private_ip ]]; then
    export SIFT_BIND_IP="$private_ip"
else
    echo "No private IPv4 interface was available for the LAN publication check."
fi
start
check_search
echo "Automatic shutdown and search-only startup passed."
