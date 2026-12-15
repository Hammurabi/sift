/*
 * Linux-only I/O fault fixture for fault21.py. The hook only acts on the
 * generated files in the harness's private disposable store. Each fault is
 * recorded outside the store so a test that missed its target cannot pass.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/statvfs.h>
#include <unistd.h>

#define NEXT(fn) ((__typeof__(&fn))dlsym(RTLD_NEXT, #fn))

static int selected(const char *target, const char *suffix, const char *mode) {
    const char *fault = getenv("FAULT21_MODE");
    const char *root = getenv("FAULT21_STORE");
    if (!fault || !root || !*root || strcmp(mode, fault)) return 0;
    size_t n = strlen(target), len = strlen(root);
    return n > len && !strncmp(root, target, len) && target[len] == '/'
        && n >= strlen(suffix) && !strcmp(target + n - strlen(suffix), suffix);
}

static int match(int fd, const char *suffix, const char *mode) {
    char target[PATH_MAX], link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, target, sizeof target - 1);
    if (n <= 0 || (size_t)n >= sizeof target - 1) return 0;
    target[n] = 0;
    return selected(target, suffix, mode);
}

static unsigned shift(void) {
    const char *val = getenv("FAULT21_SHIFT");
    return val ? (unsigned)strtoul(val, NULL, 10) : 0;
}

static void record(void) {
    const char *proof = getenv("FAULT21_PROOF");
    int out = proof ? open(proof, O_WRONLY | O_APPEND | O_NOFOLLOW | O_CLOEXEC) : -1;
    if (out < 0 || syscall(SYS_write, out, "!", 1) != 1) _exit(119);
    close(out);
}

static int fault(int code) {
    record();
    if (!code) raise(SIGKILL);
    errno = code;
    return -1;
}

int posix_fallocate(int fd, off_t offset, off_t len) {
    if (match(fd, "/atlas.sft", "preallocate")) {
        fault(ENOSPC);
        return ENOSPC;  /* posix_fallocate returns the error number itself. */
    }
    return NEXT(posix_fallocate)(fd, offset, len);
}

int posix_fallocate64(int fd, off64_t offset, off64_t len) {
    if (match(fd, "/atlas.sft", "preallocate")) {
        fault(ENOSPC);
        return ENOSPC;
    }
    return NEXT(posix_fallocate64)(fd, offset, len);
}

ssize_t write(int fd, const void *buf, size_t len) {
    if (match(fd, "/atlas.sft", "write")) return fault(ENOSPC);
    if (match(fd, "/atlas.sft", "quota")) return fault(EDQUOT);
    if (match(fd, "/atlas.sft", "partial")) {
        /* Return a short successful write before failing the remaining bytes. */
        static int started;
        if (started++ || len < 2) return fault(ENOSPC);
        len = 1 + shift() % (len - 1);
    }
    return NEXT(write)(fd, buf, len);
}

ssize_t pwrite64(int fd, const void *buf, size_t len, off64_t offset) {
    int fail = match(fd, "/sift.sqlite3-wal", "wal");
    if (fail || match(fd, "/sift.sqlite3-wal", "wal-kill")) {
        static unsigned calls;
        if (calls++ >= shift() % 6) return fault(fail ? ENOSPC : 0);
    }
    return NEXT(pwrite64)(fd, buf, len, offset);
}

int fsync(int fd) {
    if (match(fd, "/.sift-reservation-21/payload", "reserve-kill")) return fault(0);
    if (match(fd, "/atlas.sft", "append-kill")) return fault(0);
    if (match(fd, "/atlas.sft", "sync")) return fault(EIO);
    if (match(fd, "/atlas.sft", "worker-kill")) return fault(0);
    if (match(fd, "/0000", "directory")) return fault(EIO);
    return NEXT(fsync)(fd);
}

int unlink(const char *path) {
    int result = NEXT(unlink)(path);
    /* A replacement has committed and retirement has removed the payload.
       Interrupt before the supervisor can give the workspace back. */
    if (!result && selected(path, "/.sift-stage", "retire-kill")) return fault(0);
    return result;
}

static int volume(const char *path, const char *mode) {
    const char *root = getenv("FAULT21_STORE");
    const char *test = getenv("FAULT21_MODE");
    if (!root || !test || strcmp(path, root) || strcmp(mode, test)) return 0;
    record();
    return 1;
}

int statvfs(const char *path, struct statvfs *out) {
    int result = NEXT(statvfs)(path, out);
    if (!result && volume(path, "blocks")) out->f_bavail = 0;
    if (!result && volume(path, "inodes")) out->f_favail = 0;
    return result;
}

int statvfs64(const char *path, struct statvfs64 *out) {
    int result = NEXT(statvfs64)(path, out);
    if (!result && volume(path, "blocks")) out->f_bavail = 0;
    if (!result && volume(path, "inodes")) out->f_favail = 0;
    return result;
}
