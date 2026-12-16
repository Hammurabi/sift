/* Linux benchmark only. Rust SystemTime supplies the recency feature.
 * Keep Instant, elapsed timings, imports, and update writers on real clocks.
 * The executable and the ranking expression stay unchanged. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <time.h>

static int (*system_clock)(clockid_t, struct timespec *);
static time_t stamp;

__attribute__((constructor))
static void setup(void) {
    system_clock = dlsym(RTLD_NEXT, "clock_gettime");
    const char *s = getenv("SIFT_BENCHMARK_EPOCH");
    if (!system_clock || !s || !(stamp = (time_t)atoll(s))) abort();
}

int clock_gettime(clockid_t id, struct timespec *ts) {
    if (id == CLOCK_REALTIME && stamp) {
        ts->tv_sec = stamp;
        ts->tv_nsec = 0;
        return 0;
    }
    if (!system_clock) system_clock = dlsym(RTLD_NEXT, "clock_gettime");
    return system_clock(id, ts);
}
