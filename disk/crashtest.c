// crashtest: each check here used to halt the whole OS with a kernel panic
// (see crashes_audit_1.md). Reaching the end and printing "crashtest: OK"
// is most of the test; each check also wants the Linux result.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("crashtest: %-52s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// fork, and the child exits at once: 1 if that worked.
static int fork_works(void) {
    pid_t pid = fork();
    if (pid == 0) _exit(7);
    int status;
    return pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 7;
}

// Crash 1: mapping over the kernel heap's address range, then fork.
static void kernel_heap_range(void) {
    const uintptr_t heap = 0x444444440000;  // allocator::HEAP_START
    // In 64 KiB pieces, so the pieces clear of this thread's own kernel
    // stack (which can't be replaced anyway) are tried too.
    int mapped = 0;
    for (uintptr_t at = heap; at < heap + (16 << 20); at += 0x10000) {
        void *p = mmap((void *)at, 0x10000, PROT_READ | PROT_WRITE,
                       MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p != MAP_FAILED) mapped++;
    }
    check(mapped == 0, "MAP_FIXED over the kernel heap is refused");
    void *q = mmap((void *)(heap + 0x100000), 4 << 20, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int outside = q != MAP_FAILED && ((uintptr_t)q + (4 << 20) <= heap || (uintptr_t)q >= heap + (16 << 20));
    check(outside, "a hint at the kernel heap lands elsewhere");
    if (q != MAP_FAILED) munmap(q, 4 << 20);
    check(fork_works(), "fork afterwards");
}

// Crash 2: renameat through a directory descriptor with a long relative
// path, which joined to the directory's path passes 256 bytes.
static void long_renameat(void) {
    mkdir("/ctdir", 0755);
    int fd = open("/ctdir/a", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd >= 0) close(fd);
    int dir = open("/ctdir", O_RDONLY | O_DIRECTORY);
    char path[256];
    int n = 0;
    while (n < 250) { path[n++] = '.'; path[n++] = '/'; }
    path[n++] = 'a';
    path[n] = 0;
    int r = renameat(dir, path, AT_FDCWD, "/ctdir/b");
    struct stat st;
    check(r == 0 && stat("/ctdir/b", &st) == 0, "renameat with a 251-byte relative path");
    close(dir);
    unlink("/ctdir/b");
    unlink("/ctdir/a");
    rmdir("/ctdir");
}

// Crash 3: ppoll with a timeout of 2^40 seconds.
static void ppoll_timeout(void) {
    int p[2];
    pipe(p);
    write(p[1], "x", 1);
    struct pollfd fds = {p[0], POLLIN, 0};
    struct timespec huge = {1LL << 40, 0};
    long r = syscall(SYS_ppoll, &fds, 1, &huge, NULL, 8);
    check(r == 1 && (fds.revents & POLLIN), "ppoll with a 2^40-second timeout");
    struct timespec bad = {-1, 0};
    r = syscall(SYS_ppoll, &fds, 1, &bad, NULL, 8);
    check(r == -1 && errno == EINVAL, "ppoll with a negative timeout: EINVAL");
    bad = (struct timespec){0, 1000000000};
    r = syscall(SYS_ppoll, &fds, 1, &bad, NULL, 8);
    check(r == -1 && errno == EINVAL, "ppoll with tv_nsec = 1e9: EINVAL");
    struct timespec far = {1LL << 62, 0};
    pid_t pid = fork();
    if (pid == 0) {  // sleeps "forever": killed below
        clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &far, NULL);
        _exit(0);
    }
    usleep(100000);
    kill(pid, SIGKILL);
    int status;
    waitpid(pid, &status, 0);
    check(WIFSIGNALED(status), "clock_nanosleep until 2^62 seconds");
    close(p[0]);
    close(p[1]);
}

static long meminfo(const char *key) {
    FILE *f = fopen("/proc/meminfo", "r");
    char line[128];
    long value = 0;
    while (f && fgets(line, sizeof line, f))
        if (strncmp(line, key, strlen(key)) == 0) value = atol(line + strlen(key) + 1);
    if (f) fclose(f);
    return value * 1024;
}

// Crash 4: writing past the end of a file while the page cache is full.
// An unlinked file's pages can't be evicted, so filling the cache with
// one makes every new page written elsewhere write that file back first,
// in the middle of a write.
static void cache_full_write(void) {
    long fill = meminfo("MemTotal") / 4 + (1 << 20);
    int big = open("/ctfill", O_CREAT | O_RDWR | O_TRUNC, 0644);
    unlink("/ctfill");
    static char block[4096];
    memset(block, 0x5a, sizeof block);
    for (long done = 0; done < fill; done += sizeof block)
        if (write(big, block, sizeof block) != sizeof block) break;

    // Writes of 4096 bytes, each starting a page and one byte past the
    // end of the file, so each covers a page wholly past the old end and
    // then needs a new page.
    enum { ROUNDS = 40 };
    static char expect[ROUNDS * 8194 + 8192];
    int fd = open("/ctgap", O_CREAT | O_RDWR | O_TRUNC, 0644);
    long size = 0, wrote = 0;
    for (int i = 0; i < ROUNDS; i++) {
        long at = size + 4097;
        for (int j = 0; j < 4096; j++) block[j] = (char)(i * 31 + j);
        if (pwrite(fd, block, 4096, at) == 4096) wrote++;
        memcpy(expect + at, block, 4096);
        size = at + 4096;
    }
    close(fd);
    close(big);  // frees the filler's pages

    static char got[sizeof expect];
    fd = open("/ctgap", O_RDONLY);
    long n = read(fd, got, sizeof got);
    close(fd);
    unlink("/ctgap");
    check(wrote == ROUNDS && n == size, "past-the-end writes with the cache full");
    check(n == size && memcmp(got, expect, size) == 0, "and the file reads back as written");
}

// Crash 5: lengths no file can have.
static void file_sizes(void) {
    int fd = open("/ctsize", O_CREAT | O_RDWR | O_TRUNC, 0644);
    check(ftruncate(fd, -1) == -1 && errno == EINVAL, "ftruncate(-1): EINVAL");
    // The most a file can hold depends on the filesystem: find it.
    long long most = 0;
    for (long long step = 1LL << 62; step; step >>= 1)
        if (ftruncate(fd, most + step) == 0) most += step;
    check(most >= 0xFFFFFFFFLL, "a file can be 4 GiB - 1 at least");
    check(ftruncate(fd, 0) == 0, "ftruncate back to 0");
    if (most < INT64_MAX) {
        check(ftruncate(fd, most + 1) == -1 && errno == EFBIG, "ftruncate past the most: EFBIG");
        check(pwrite(fd, "x", 1, most) == -1 && errno == EFBIG, "write at the most: EFBIG");
        check(pwrite(fd, "0123456789abcdef", 16, most - 6) == 6, "write across the most is cut short");
    }
    lseek(fd, INT64_MAX, SEEK_SET);
    check(write(fd, "xy", 2) == -1 && errno == EFBIG, "write at INT64_MAX: EFBIG");
    check(ftruncate(fd, 0) == 0, "ftruncate back to 0");
    close(fd);
    struct stat st;
    check(stat("/ctsize", &st) == 0 && st.st_size == 0, "and it's empty on close");
    unlink("/ctsize");
}

// With an argument, only that check: heap, rename, ppoll, sizes or cache.
int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } checks[] = {
        {"heap", kernel_heap_range}, {"rename", long_renameat}, {"ppoll", ppoll_timeout},
        {"sizes", file_sizes}, {"cache", cache_full_write},
    };
    for (unsigned i = 0; i < sizeof checks / sizeof checks[0]; i++)
        if (argc < 2 || strcmp(argv[1], checks[i].name) == 0) checks[i].run();
    puts(failures ? "crashtest: FAILED" : "crashtest: OK");
    return failures != 0;
}
