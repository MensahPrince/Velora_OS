// randomtest: random bytes and clock resolutions, checked against what
// Linux does: getrandom's flags, lengths, bad and partly bad buffers;
// /dev/random and /dev/urandom read, written, stat'ed, polled, seeked and
// asked their entropy count; clock_getres for every clock, and
// clock_gettime refusing the clocks there aren't. Prints one line per
// check and "randomtest: OK" if every one passed; `randomtest NAME` runs
// one part (getrandom, devices, clocks).
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// From <linux/random.h>, which musl doesn't have.
#define RNDGETENTCNT _IOR('R', 0x00, int)

static int failures;

static void check(int ok, const char *what) {
    printf("randomtest: %-62s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// The result of a call that should fail: -errno, or what it returned.
static long err(long result) { return result < 0 ? -errno : result; }

// getrandom past the C library.
static long grnd(void *buf, size_t len, unsigned flags) { return err(syscall(SYS_getrandom, buf, len, flags)); }

static int all_zero(const unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (p[i]) return 0;
    return 1;
}

static unsigned char big[1 << 20];

static void test_getrandom(void) {
    unsigned char a[64], b[64];
    memset(a, 0, sizeof a);
    memset(b, 0, sizeof b);
    check(grnd(a, 16, 0) == 16, "16 bytes");
    check(grnd(a, 32, 0) == 32 && grnd(b, 32, 0) == 32, "32 bytes, twice");
    check(!all_zero(a, 32) && memcmp(a, b, 32) != 0, "two reads differ and aren't zero");
    check(grnd(a, 33, 0) == 33, "33 bytes");
    check(grnd(a, 64, 0) == 64, "64 bytes");
    check(grnd(big, 4096, 0) == 4096, "4096 bytes");
    check(grnd(big, sizeof big, 0) == (long)sizeof big, "1 MiB at once");
    unsigned seen[256] = {0};
    for (size_t i = 0; i < 65536; i++) seen[big[i]]++;
    int spread = 1;
    for (int i = 0; i < 256; i++) spread &= seen[i] > 128 && seen[i] < 384; // 256 expected each
    check(spread, "every byte value about as often as the others");
    int halves_differ = memcmp(big, big + sizeof big / 2, 4096) != 0;
    check(halves_differ, "no repeat between the halves of a big read");

    check(grnd(a, 16, GRND_NONBLOCK) == 16, "GRND_NONBLOCK (the pool is ready)");
    check(grnd(a, 16, GRND_RANDOM) == 16, "GRND_RANDOM");
    check(grnd(a, 16, GRND_INSECURE) == 16, "GRND_INSECURE");
    check(grnd(a, 16, GRND_INSECURE | GRND_NONBLOCK) == 16, "GRND_INSECURE|GRND_NONBLOCK");
    check(grnd(a, 16, GRND_RANDOM | GRND_NONBLOCK) == 16, "GRND_RANDOM|GRND_NONBLOCK");
    check(grnd(a, 16, GRND_INSECURE | GRND_RANDOM) == -EINVAL, "GRND_INSECURE|GRND_RANDOM is EINVAL");
    check(grnd(a, 16, 8) == -EINVAL, "an unknown flag is EINVAL");
    check(grnd(a, 16, 0x80000000u) == -EINVAL, "the top flag bit is EINVAL");
    check(grnd(NULL, 16, 8) == -EINVAL, "flags are checked before the buffer");

    check(grnd(a, 0, 0) == 0, "0 bytes is 0");
    check(grnd(NULL, 0, 0) == 0, "0 bytes at NULL is 0");
    check(grnd(NULL, 16, 0) == -EFAULT, "NULL buffer is EFAULT");
    check(grnd((void *)0xffff800000000000ul, 16, 0) == -EFAULT, "kernel address is EFAULT");
    check(grnd((void *)0x0000800000000000ul, 16, 0) == -EFAULT, "non-canonical address is EFAULT");

    unsigned char *pages = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    munmap(pages + 4096, 4096);
    check(grnd(pages + 4096 - 10, 100, 0) == 10, "stops at an unmapped page: what fit");
    check(grnd(pages + 4096, 16, 0) == -EFAULT, "starting on an unmapped page is EFAULT");
    check(grnd(pages + 4096 - 4096, 3 * 4096, 0) == 4096, "a long read stops at the hole");
    mprotect(pages + 2 * 4096, 4096, PROT_READ);
    check(grnd(pages + 2 * 4096, 16, 0) == -EFAULT, "a read-only page is EFAULT");
    munmap(pages, 3 * 4096);

    // Parent and child, after fork, don't see the same bytes.
    int fds[2];
    pipe(fds);
    pid_t pid = fork();
    if (pid == 0) {
        unsigned char c[32];
        grnd(c, 32, 0);
        write(fds[1], c, 32);
        _exit(0);
    }
    unsigned char mine[32], theirs[32];
    grnd(mine, 32, 0);
    read(fds[0], theirs, 32);
    waitpid(pid, NULL, 0);
    close(fds[0]);
    close(fds[1]);
    check(memcmp(mine, theirs, 32) != 0, "parent and child after fork differ");
}

static void test_device(const char *path, int minor) {
    char what[100];
    int fd = open(path, O_RDONLY);
    snprintf(what, sizeof what, "%s opens", path);
    check(fd >= 0, what);
    unsigned char a[64], b[64];
    snprintf(what, sizeof what, "%s: two reads of 64, different", path);
    check(read(fd, a, 64) == 64 && read(fd, b, 64) == 64 && memcmp(a, b, 64) != 0, what);
    snprintf(what, sizeof what, "%s: one read of 1 MiB, whole", path);
    check(read(fd, big, sizeof big) == (long)sizeof big, what);
    snprintf(what, sizeof what, "%s: reading 0 bytes is 0", path);
    check(read(fd, a, 0) == 0, what);
    snprintf(what, sizeof what, "%s: reading into NULL is EFAULT", path);
    check(err(read(fd, NULL, 16)) == -EFAULT, what);
    snprintf(what, sizeof what, "%s: lseek does nothing, returns 0", path);
    check(lseek(fd, 100, SEEK_SET) == 0 && lseek(fd, 0, SEEK_CUR) == 0, what);
    snprintf(what, sizeof what, "%s: writing needs it open for writing", path);
    check(err(write(fd, "x", 1)) == -EBADF, what);

    struct stat st;
    snprintf(what, sizeof what, "%s: fstat, character device 1:%d", path, minor);
    check(fstat(fd, &st) == 0 && S_ISCHR(st.st_mode) && st.st_rdev == makedev(1, minor), what);
    snprintf(what, sizeof what, "%s: stat, rw-rw-rw-", path);
    check(stat(path, &st) == 0 && S_ISCHR(st.st_mode) && (st.st_mode & 0777) == 0666 && st.st_rdev == makedev(1, minor), what);

    int count = -1;
    snprintf(what, sizeof what, "%s: RNDGETENTCNT says the pool is full", path);
    check(ioctl(fd, RNDGETENTCNT, &count) == 0 && count == 256, what);
    struct winsize ws;
    snprintf(what, sizeof what, "%s: a terminal ioctl is EINVAL", path);
    check(err(ioctl(fd, TIOCGWINSZ, &ws)) == -EINVAL, what);
    snprintf(what, sizeof what, "%s: isatty is false", path);
    check(!isatty(fd), what);
    snprintf(what, sizeof what, "%s: mmap is ENODEV", path);
    check(mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0) == MAP_FAILED && errno == ENODEV, what);
    snprintf(what, sizeof what, "%s: ftruncate is EINVAL", path);
    check(err(ftruncate(fd, 0)) == -EINVAL, what);
    close(fd);

    fd = open(path, O_RDWR | O_NONBLOCK);
    snprintf(what, sizeof what, "%s: O_RDWR|O_NONBLOCK, read works", path);
    check(fd >= 0 && read(fd, a, 16) == 16, what);
    snprintf(what, sizeof what, "%s: writing mixes in, returns the count", path);
    check(write(fd, "some entropy", 12) == 12, what);
    snprintf(what, sizeof what, "%s: writing a page and a bit", path);
    check(write(fd, big, 5000) == 5000, what);
    snprintf(what, sizeof what, "%s: writing from NULL is EFAULT", path);
    check(err(write(fd, NULL, 16)) == -EFAULT, what);
    struct pollfd p = {fd, POLLIN | POLLOUT, 0};
    // /dev/random polls readable once the pool is ready, and never
    // writable; /dev/urandom has no poll of its own, so it's both.
    short expected = minor == 8 ? POLLIN : (POLLIN | POLLOUT);
    snprintf(what, sizeof what, "%s: poll gives %s", path, minor == 8 ? "POLLIN" : "POLLIN|POLLOUT");
    check(poll(&p, 1, 0) == 1 && p.revents == expected, what);
    close(fd);
}

static void test_devices(void) {
    test_device("/dev/urandom", 9);
    test_device("/dev/random", 8);
}

static long getres(long clock, struct timespec *ts) { return err(syscall(SYS_clock_getres, clock, ts)); }
static long gettime(long clock, struct timespec *ts) { return err(syscall(SYS_clock_gettime, clock, ts)); }

static void test_clocks(void) {
    struct timespec ts;
    static const struct {
        long id;
        const char *name;
    } fine[] = {
        {CLOCK_REALTIME, "REALTIME"},   {CLOCK_MONOTONIC, "MONOTONIC"},
        {CLOCK_PROCESS_CPUTIME_ID, "PROCESS_CPUTIME_ID"},
        {CLOCK_THREAD_CPUTIME_ID, "THREAD_CPUTIME_ID"},
        {CLOCK_MONOTONIC_RAW, "MONOTONIC_RAW"}, {CLOCK_BOOTTIME, "BOOTTIME"}, {CLOCK_TAI, "TAI"},
    };
    char what[100];
    for (unsigned i = 0; i < sizeof fine / sizeof fine[0]; i++) {
        ts.tv_sec = ts.tv_nsec = 99;
        snprintf(what, sizeof what, "clock_getres %s is 1 ns", fine[i].name);
        check(getres(fine[i].id, &ts) == 0 && ts.tv_sec == 0 && ts.tv_nsec == 1, what);
        snprintf(what, sizeof what, "clock_gettime %s works", fine[i].name);
        check(gettime(fine[i].id, &ts) == 0 && ts.tv_nsec >= 0 && ts.tv_nsec < 1000000000, what);
    }
    // The coarse clocks tick with the timer interrupt: Linux reports its
    // period. Anything from 1 ns to 100 ms will do.
    for (long id = CLOCK_REALTIME_COARSE; id <= CLOCK_MONOTONIC_COARSE; id++) {
        ts.tv_sec = ts.tv_nsec = 99;
        snprintf(what, sizeof what, "clock_getres %s_COARSE is at most 100 ms", id == 5 ? "REALTIME" : "MONOTONIC");
        check(getres(id, &ts) == 0 && ts.tv_sec == 0 && ts.tv_nsec >= 1 && ts.tv_nsec <= 100000000, what);
    }
    check(getres(CLOCK_MONOTONIC, NULL) == 0, "clock_getres with no timespec is 0");
    check(getres(10, &ts) == -EINVAL, "clock_getres 10 (none) is EINVAL");
    check(getres(12, &ts) == -EINVAL, "clock_getres 12 is EINVAL");
    check(getres(1000, &ts) == -EINVAL, "clock_getres 1000 is EINVAL");
    check(getres(CLOCK_MONOTONIC, (void *)1) == -EFAULT, "clock_getres to a bad pointer is EFAULT");
    check(getres(1000, (void *)1) == -EINVAL, "the clock is checked before the pointer");
    check(gettime(10, &ts) == -EINVAL, "clock_gettime 10 is EINVAL");
    check(gettime(12, &ts) == -EINVAL, "clock_gettime 12 is EINVAL");
    check(gettime(CLOCK_MONOTONIC, (void *)1) == -EFAULT, "clock_gettime to a bad pointer is EFAULT");

    struct timespec m1, m2, boot;
    gettime(CLOCK_MONOTONIC, &m1);
    gettime(CLOCK_BOOTTIME, &boot);
    gettime(CLOCK_MONOTONIC, &m2);
    long long n1 = m1.tv_sec * 1000000000ll + m1.tv_nsec, n2 = m2.tv_sec * 1000000000ll + m2.tv_nsec;
    long long nb = boot.tv_sec * 1000000000ll + boot.tv_nsec;
    check(n2 >= n1, "MONOTONIC doesn't go back");
    check(nb >= n1, "BOOTTIME is at least MONOTONIC");
    struct timespec real, coarse;
    gettime(CLOCK_REALTIME, &real);
    gettime(CLOCK_REALTIME_COARSE, &coarse);
    long long gap = (real.tv_sec - coarse.tv_sec) * 1000000000ll + (real.tv_nsec - coarse.tv_nsec);
    check(gap > -100000000ll && gap < 100000000ll, "REALTIME_COARSE is within 100 ms of REALTIME");
}

int main(int argc, char **argv) {
    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {{"getrandom", test_getrandom}, {"devices", test_devices}, {"clocks", test_clocks}};
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    if (failures) {
        printf("randomtest: %d FAILED\n", failures);
        return 1;
    }
    printf("randomtest: OK\n");
    return 0;
}
