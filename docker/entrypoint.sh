#!/bin/sh
set -eu
# Explicit subcommands run directly. The default process supervises automatic
# collection and turns a Docker stop into a bounded SIFT shutdown.
if [ "$#" -gt 0 ]; then
    exec sift --dir /data "$@"
fi
for flag in "${SIFT_SERVE_ONLY:-false}" "${SIFT_NO_SEED:-false}" "${SIFT_NO_CRAWL:-false}" \
    "${SIFT_STARTER_SITES:-false}" "${SIFT_NO_STARTER_SITES:-false}" "${SIFT_DIRECT_PACK:-false}" \
    "${SIFT_TOKEN_COMPRESSION:-false}" "${SIFT_DISCOVERY:-false}" "${SIFT_EMERGENCY_READ_ONLY:-false}"; do
    case "$flag" in
        true|false) ;;
        *) echo "Boolean SIFT settings must be true or false" >&2; exit 2 ;;
    esac
done
set -- --dir /data --lan --allow-host "${SIFT_BIND_IP:-127.0.0.1}:${SIFT_PORT:-8787}" \
    --ram-mb "${SIFT_RAM_MB:-1024}" --query-cache-mib "${SIFT_QUERY_CACHE_MIB:-8}"
if [ "${SIFT_EMERGENCY_READ_ONLY:-false}" = true ]; then
    exec sift "$@" --bind 0.0.0.0:8787 --emergency-read-only --search-workers "${SIFT_SEARCH_WORKERS:-4}"
fi
if [ "${SIFT_SERVE_ONLY:-false}" = true ]; then
    exec sift "$@" serve --bind 0.0.0.0:8787 --workers "${SIFT_SEARCH_WORKERS:-4}"
fi

set -- "$@" --bind 0.0.0.0:8787 \
    --wal-mib-per-hour "${SIFT_WAL_MIB_PER_HOUR:-0}" \
    --search-workers "${SIFT_SEARCH_WORKERS:-4}" \
    --seed-workers "${SIFT_SEED_WORKERS:-4}" --crawl-workers "${SIFT_CRAWL_WORKERS:-16}" \
    --seed-source "${SIFT_SEED_SOURCE:-cci}" --seed-files "${SIFT_SEED_FILES:-0}" \
    --cci-files "${SIFT_CCI_FILES:-0}" --cci-urls "${SIFT_CCI_URLS:-128}" \
    --max-queue "${SIFT_MAX_QUEUE:-100000}" --max-depth "${SIFT_MAX_DEPTH:-6}" \
    --delay-ms "${SIFT_DELAY_MS:-2000}" --refresh-hours "${SIFT_REFRESH_HOURS:-168}" \
    --user-agent "${SIFT_USER_AGENT:-SkimBot/0.3}" \
    --rank-interval-secs "${SIFT_RANK_INTERVAL_SECS:-21600}" \
    --maintenance-interval-secs "${SIFT_MAINTENANCE_INTERVAL_SECS:-900}"

set -- "$@" --news-refresh-minutes "${SIFT_NEWS_REFRESH_MINUTES:-0}" \
    --integrity-interval-secs "${SIFT_INTEGRITY_INTERVAL_SECS:-86400}" \
    --emergency-free-bytes "${SIFT_EMERGENCY_FREE_BYTES:-0}"
if [ "${SIFT_TOKEN_COMPRESSION:-false}" = true ]; then set -- "$@" --token-compression; fi
if [ "${SIFT_DISCOVERY:-false}" = true ]; then
    set -- "$@" --discovery --target-page-bytes "${SIFT_TARGET_PAGE_BYTES:-640}" --premium-percent "${SIFT_PREMIUM_PERCENT:-3}"
fi
if [ "${SIFT_NO_SEED:-false}" = true ]; then set -- "$@" --no-seed; fi
if [ "${SIFT_NO_CRAWL:-false}" = true ]; then set -- "$@" --no-crawl; fi
if [ "${SIFT_STARTER_SITES:-false}" = true ]; then set -- "$@" --starter-sites; fi
if [ "${SIFT_NO_STARTER_SITES:-false}" = true ]; then set -- "$@" --no-starter-sites; fi
if [ "${SIFT_DIRECT_PACK:-false}" = true ]; then set -- "$@" --direct-pack; fi
if [ -n "${SIFT_SEED_LIST:-}" ]; then set -- "$@" --seed-list "$SIFT_SEED_LIST"; fi
if [ -n "${SIFT_MAX_STORAGE:-}" ]; then set -- "$@" --max-storage "$SIFT_MAX_STORAGE"; fi
if [ -n "${SIFT_START_URL:-}" ]; then set -- "$@" --start-url "$SIFT_START_URL"; fi
if [ -n "${SIFT_DISPLAY_BUDGET_BYTES:-}" ]; then set -- "$@" --display-budget-bytes "$SIFT_DISPLAY_BUDGET_BYTES"; fi
if [ -n "${SIFT_SSD_TBW:-}" ]; then set -- "$@" --ssd-tbw "$SIFT_SSD_TBW"; fi
if [ -n "${SIFT_SSD_TARGET_YEARS:-}" ]; then set -- "$@" --ssd-target-years "$SIFT_SSD_TARGET_YEARS"; fi
if [ -n "${SIFT_SSD_WRITTEN_TB:-}" ]; then set -- "$@" --ssd-written-tb "$SIFT_SSD_WRITTEN_TB"; fi
if [ -n "${SIFT_SSD_WRITE_BUDGET_GB_DAY:-}" ]; then set -- "$@" --ssd-write-budget-gb-day "$SIFT_SSD_WRITE_BUDGET_GB_DAY"; fi
if [ -n "${SIFT_SSD_DEVICE:-}" ]; then set -- "$@" --ssd-device "$SIFT_SSD_DEVICE"; fi

if [ -n "${SIFT_RENDER_SOCKET:-}" ]; then
    set -- "$@" --render-socket "$SIFT_RENDER_SOCKET" --render-workers "${SIFT_RENDER_WORKERS:-1}"
fi

sift "$@" &
child=$!
shutdown() {
    trap '' INT TERM
    if ! sift --dir /data stop >/dev/null; then
        kill -TERM "$child" 2>/dev/null || true
    fi
    wait "$child" || true
    exit 0
}
trap shutdown INT TERM
wait "$child"
