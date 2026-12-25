// vmtest: the memory fixes from the first audit (crashes_audit_1.md,
// item 3). brk grows again after shrinking; munmap works anywhere and
// frees page tables, and freed addresses are handed out again;
// MAP_FIXED_NOREPLACE and MAP_SHARED_VALIDATE; file pages past the end
// of the file (SIGBUS, and mprotect/munmap over them); mmap's offset
// check; mprotect's PROT_GROWSDOWN; msync over unmapped memory; and a
// stack that grows to 8 MiB, from a program or a syscall, and no
// further; and madvise giving memory back. Prints one line per check and "vmtest: OK" if every one
// passed; `vmtest NAME` runs one part.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif
#ifndef MAP_SHARED_VALIDATE
#define MAP_SHARED_VALIDATE 0x03
#endif

#define PAGE 4096UL
// Free in both Velora's and Linux's layout: below Velora's mmap region,
// far above any program.
#define SPOT ((char *)0x300000000000UL)

static int failures;

static void check(int ok, const char *what) {
    printf("vmtest: %-56s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static long raw_mmap(void *addr, size_t len, int prot, int flags, int fd, long off) {
    return syscall(SYS_mmap, addr, len, prot, flags, fd, off);
}

// errno of a raw syscall that failed, or 0 if it didn't.
static int err_of(long r) { return r == -1 ? errno : 0; }

// What a child that runs `body` dies of: its signal, 0 if it exits.
static int dies_of(void (*body)(void *), void *arg) {
    pid_t pid = fork();
    if (pid == 0) {
        body(arg);
        _exit(0);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    return WIFSIGNALED(status) ? WTERMSIG(status) : 0;
}

static void touch(void *p) { *(volatile char *)p = 1; }

static unsigned long free_kib(void) {
    struct sysinfo info;
    sysinfo(&info);
    return info.freeram * info.mem_unit / 1024;
}

// A file of `size` bytes of 'x', for mapping.
static int make_file(const char *path, size_t size) {
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    char buf[256];
    memset(buf, 'x', sizeof buf);
    for (size_t done = 0; done < size;) {
        size_t n = size - done < sizeof buf ? size - done : sizeof buf;
        done += write(fd, buf, n);
    }
    return fd;
}

// ---- brk: shrink, then grow again ----

static void brk_part(void) {
    char *start = (char *)syscall(SYS_brk, 0);
    char *grown = (char *)syscall(SYS_brk, start + 3 * PAGE);
    check(grown == start + 3 * PAGE, "brk grows by three pages");
    memset(start, 'a', 3 * PAGE);
    char *shrunk = (char *)syscall(SYS_brk, start + PAGE);
    check(shrunk == start + PAGE, "brk shrinks to one page");
    char *again = (char *)syscall(SYS_brk, start + 2 * PAGE);
    check(again == start + 2 * PAGE, "brk grows again after shrinking");
    check(again == start + 2 * PAGE && start[PAGE] == 0 && start[0] == 'a',
          "the page given back comes back zeroed");
    syscall(SYS_brk, start);
}

// ---- munmap: anywhere, and what it frees ----

static void unmap_everything(void *unused) {
    (void)unused;
    syscall(SYS_munmap, 0, 0x7ffffffff000UL);
}

static void munmap_part(void) {
    long p = raw_mmap(SPOT, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    check(p == (long)SPOT, "MAP_FIXED outside the mmap region");
    touch(SPOT);
    check(munmap(SPOT, PAGE) == 0, "munmap outside the mmap region");
    check(dies_of(touch, SPOT) == SIGSEGV, "the page is gone after munmap");
    check(munmap(SPOT + 64 * PAGE, 4 * PAGE) == 0, "munmap of nothing mapped is 0");
    check(err_of(munmap(SPOT + 1, PAGE)) == EINVAL, "munmap of an unaligned address is EINVAL");
    check(err_of(munmap(SPOT, 0)) == EINVAL, "munmap of no length is EINVAL");
    check(err_of(munmap((void *)0x7ffffffff000UL, 2 * PAGE)) == EINVAL, "munmap past the user half is EINVAL");

    // Everything the program has, code and stack included: it dies, and
    // the kernel's own pages in its address space stay.
    check(dies_of(unmap_everything, NULL) == SIGSEGV, "munmap of the whole user half kills only the program");

    // A freed range is handed out again.
    void *a = mmap(NULL, 16 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    munmap(a, 16 * PAGE);
    void *b = mmap(NULL, 16 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(a == b, "mmap hands a freed range out again");
    munmap(b, 16 * PAGE);

    // Each page 2 MiB apart needs a page table of its own: munmap must
    // free it, or 2000 rounds keep about 8 MiB. Other programs move free
    // memory too (on Linux), so the least of three batches counts.
    long least = -1;
    for (int batch = 0; batch < 3; batch++) {
        unsigned long before = free_kib();
        for (int i = 0; i < 2000; i++) {
            char *at = SPOT + (unsigned long)(batch * 2000 + i) * (2UL << 20);
            if (raw_mmap(at, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) != (long)at) break;
            touch(at);
            munmap(at, PAGE);
        }
        long kept = (long)before - (long)free_kib();
        if (least < 0 || kept < least) least = kept;
    }
    printf("vmtest: 2000 rounds kept %ld KiB\n", least);
    check(least < 2048, "munmap frees the page tables it emptied");
}

// ---- MAP_FIXED_NOREPLACE and MAP_SHARED_VALIDATE ----

static void flags_part(void) {
    // Anywhere a program asks for memory it gets some, there or elsewhere:
    // the kernel's own addresses are nobody's business.
    int ok = 1;
    for (unsigned long at = 0x7ff0000000UL; at < 0x7f0000000000UL; at += 0x4000000000UL) {
        char *p = mmap((void *)at, 5 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) { ok = 0; continue; }
        ok &= p[4 * PAGE] == 0;
        p[4 * PAGE] = 1;
        munmap(p, 5 * PAGE);
    }
    check(ok, "memory asked for at any address: there or elsewhere");
    long p = raw_mmap(SPOT, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    check(p == (long)SPOT, "a mapping to collide with");
    long q = raw_mmap(SPOT + PAGE, 2 * PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(err_of(q) == EEXIST, "MAP_FIXED_NOREPLACE over a mapping is EEXIST");
    check(*(volatile char *)(SPOT + PAGE) == 0, "and the mapping is still there");
    q = raw_mmap(SPOT + 2 * PAGE, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(q == (long)(SPOT + 2 * PAGE), "MAP_FIXED_NOREPLACE on free space maps there");
    q = raw_mmap(SPOT + 3 * PAGE + 1, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(err_of(q) == EINVAL, "MAP_FIXED_NOREPLACE unaligned is EINVAL");
    munmap(SPOT, 3 * PAGE);

    int fd = make_file("vmtest.map", 2 * PAGE);
    q = raw_mmap(NULL, PAGE, PROT_READ, MAP_SHARED_VALIDATE | 0x200000, fd, 0);
    check(err_of(q) == EOPNOTSUPP, "MAP_SHARED_VALIDATE with an unknown flag is EOPNOTSUPP");
    q = raw_mmap(NULL, PAGE, PROT_READ, MAP_SHARED_VALIDATE, fd, 0);
    check(q > 0 && *(volatile char *)q == 'x', "MAP_SHARED_VALIDATE with known flags maps");
    if (q > 0) munmap((void *)q, PAGE);
    q = raw_mmap(NULL, PAGE, PROT_READ, MAP_SHARED | 0x200000, fd, 0);
    check(q > 0, "MAP_SHARED ignores an unknown flag");
    if (q > 0) munmap((void *)q, PAGE);
    close(fd);

    q = raw_mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 100);
    check(err_of(q) == EINVAL, "anonymous mmap with an unaligned offset is EINVAL");
    q = raw_mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, PAGE);
    check(q > 0, "anonymous mmap with an aligned offset maps");
    if (q > 0) munmap((void *)q, PAGE);
}

// ---- pages past the end of a file ----

static void eof_part(void) {
    int fd = make_file("vmtest.eof", 100);
    char *p = mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    check(p != MAP_FAILED && p[99] == 'x' && p[100] == 0, "the file's page maps, zero past its end");
    check(dies_of(touch, p + 2 * PAGE) == SIGBUS, "a page past the end of the file is SIGBUS");
    check(mprotect(p, 3 * PAGE, PROT_READ) == 0, "mprotect over the whole mapping");
    long q = raw_mmap(p + PAGE, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(err_of(q) == EEXIST, "the pages past the end are still taken");
    check(munmap(p, 3 * PAGE) == 0, "munmap over the whole mapping");
    q = raw_mmap(p + PAGE, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(q == (long)(p + PAGE), "and then they're free");
    munmap(p + PAGE, PAGE);

    char *s = mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(s != MAP_FAILED && msync(s, 3 * PAGE, MS_SYNC) == 0, "msync over a shared mapping past the end");
    munmap(s, 3 * PAGE);
    close(fd);
}

// ---- mprotect's PROT_GROWSDOWN and PROT_GROWSUP ----

static void grows_part(void) {
    char *p = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(err_of(mprotect(p, PAGE, PROT_READ | PROT_GROWSDOWN)) == EINVAL,
          "PROT_GROWSDOWN on memory that doesn't grow is EINVAL");
    check(err_of(mprotect(p, PAGE, PROT_READ | PROT_GROWSUP)) == EINVAL, "PROT_GROWSUP is EINVAL");
    check(err_of(mprotect(p, PAGE, PROT_READ | PROT_GROWSDOWN | PROT_GROWSUP)) == EINVAL, "both is EINVAL");
    munmap(p, PAGE);
    char here;
    char *page = (char *)((uintptr_t)&here & ~(PAGE - 1));
    check(mprotect(page, PAGE, PROT_READ | PROT_WRITE | PROT_GROWSDOWN) == 0, "PROT_GROWSDOWN on the stack");
    here = 1;
    check(here == 1, "the stack is still writable");
}

// ---- msync over unmapped memory ----

static void msync_part(void) {
    char *p = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(msync(p, 2 * PAGE, MS_SYNC) == 0, "msync over a mapping");
    munmap(p + PAGE, PAGE);
    check(err_of(msync(p, 2 * PAGE, MS_SYNC)) == ENOMEM, "msync partly over nothing is ENOMEM");
    check(err_of(msync(SPOT, PAGE, MS_ASYNC)) == ENOMEM, "msync over nothing is ENOMEM");
    check(msync(p, 0, MS_SYNC) == 0, "msync of no length is 0");
    munmap(p, PAGE);
}

// ---- a stack that grows ----

// Touches the lowest byte of a 2 MiB array first.
__attribute__((noinline)) static int deep_array(void) {
    volatile char big[2 << 20];
    big[0] = 1;
    big[sizeof big - 1] = 2;
    return big[0] + big[sizeof big - 1];
}

__attribute__((noinline)) static int recurse(int n) {
    volatile char frame[1024];
    frame[0] = (char)n;
    return n == 0 ? 0 : recurse(n - 1) + frame[0] - (char)n + 1;
}

// A syscall writes the lowest part of a 1 MiB array nobody touched.
__attribute__((noinline)) static long read_into_stack(void) {
    char big[1 << 20];
    int fds[2];
    pipe(fds);
    write(fds[1], "grown", 5);
    long n = read(fds[0], big, 5);
    close(fds[0]);
    close(fds[1]);
    return n == 5 && memcmp(big, "grown", 5) == 0;
}

__attribute__((noinline)) static void too_deep(void *unused) {
    (void)unused;
    volatile char huge[16 << 20];
    huge[0] = 1;
}

static void stack_part(void) {
    struct rlimit limit;
    check(getrlimit(RLIMIT_STACK, &limit) == 0 && limit.rlim_cur == 8UL << 20, "RLIMIT_STACK is 8 MiB");
    check(deep_array() == 3, "a 2 MiB array on the stack");
    check(recurse(3000) == 3000, "recursion 3 MiB deep");
    check(read_into_stack() == 1, "a syscall writing into an untouched stack page");
    check(dies_of(too_deep, NULL) == SIGSEGV, "a 16 MiB array is SIGSEGV");
}

// How much memory this process has, from /proc/self/statm.
static long resident_kib(void) {
    long size = 0, resident = 0;
    FILE *f = fopen("/proc/self/statm", "r");
    if (f) {
        if (fscanf(f, "%ld %ld", &size, &resident) != 2) resident = 0;
        fclose(f);
    }
    return resident * 4;
}

static int all_are(const char *p, size_t len, int byte) {
    for (size_t i = 0; i < len; i++) if (p[i] != byte) return 0;
    return 1;
}

static void madvise_part(void) {
    char *p = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(p, 'a', 8 * PAGE);
    check(madvise(p + PAGE, 2 * PAGE, MADV_DONTNEED) == 0, "MADV_DONTNEED");
    check(all_are(p + PAGE, 2 * PAGE, 0), "what it gave back reads as zeros");
    check(all_are(p, PAGE, 'a') && all_are(p + 3 * PAGE, 5 * PAGE, 'a'), "the pages around it are kept");
    p[PAGE] = 'b';
    check(p[PAGE] == 'b' && p[PAGE + 1] == 0, "it can be written again");
    check(madvise(p + 3 * PAGE, 1, MADV_DONTNEED) == 0 && all_are(p + 3 * PAGE, PAGE, 0), "a length is rounded up to a page");

    int fds[2];
    if (pipe(fds) == 0 && write(fds[1], "hello", 5) == 5) {
        madvise(p + PAGE, PAGE, MADV_DONTNEED);
        check(read(fds[0], p + PAGE, 5) == 5 && !memcmp(p + PAGE, "hello", 6), "read() into it");
    }
    memset(p, 'a', 8 * PAGE);
    pid_t pid = fork();
    if (pid == 0) _exit(madvise(p, 8 * PAGE, MADV_DONTNEED) || !all_are(p, 8 * PAGE, 0));
    int status = -1;
    waitpid(pid, &status, 0);
    check(status == 0 && all_are(p, 8 * PAGE, 'a'), "in a child of fork, the parent keeps its own");

    mprotect(p, PAGE, PROT_READ);
    madvise(p, PAGE, MADV_DONTNEED);
    check(p[0] == 0 && dies_of(touch, p) == SIGSEGV, "read-only memory stays read-only");
    mprotect(p, PAGE, PROT_NONE);
    check(madvise(p, PAGE, MADV_DONTNEED) == 0 && dies_of(touch, p) == SIGSEGV, "PROT_NONE memory too");
    mprotect(p, PAGE, PROT_READ | PROT_WRITE);
    check(p[0] == 0, "and it's zeros once it can be read");

    memset(p, 'a', 8 * PAGE);
    munmap(p + 2 * PAGE, PAGE);
    check(err_of(madvise(p, 8 * PAGE, MADV_DONTNEED)) == ENOMEM, "a range with a hole is ENOMEM");
    check(all_are(p, 2 * PAGE, 0) && all_are(p + 3 * PAGE, 5 * PAGE, 0), "but the rest is given back");
    check(err_of(madvise(p + 1, PAGE, MADV_DONTNEED)) == EINVAL, "an address inside a page is EINVAL");
    check(err_of(madvise(p, PAGE, 12345)) == EINVAL, "advice there isn't is EINVAL");
    check(madvise(p, 0, MADV_DONTNEED) == 0, "a length of 0 is fine");
    check(err_of(madvise(p, -PAGE, MADV_DONTNEED)) != 0, "a length past the end of memory isn't");
    munmap(p, 8 * PAGE);

    p = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    p[0] = 's';
    check(madvise(p, PAGE, MADV_DONTNEED) == 0 && p[0] == 's', "shared memory keeps what's in it");
    munmap(p, PAGE);
    int fd = make_file("vmtest.map", PAGE);
    p = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    check(madvise(p, PAGE, MADV_DONTNEED) == 0 && p[0] == 'x', "a file's page is the file's again");
    munmap(p, PAGE);
    close(fd);

    // What isn't touched, or is given back, takes no memory.
    size_t big = 64UL << 20;
    long before = resident_kib();
    p = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(resident_kib() - before < 4 << 10, "64 MiB nobody touched takes next to nothing");
    memset(p, 1, big);
    check(resident_kib() - before > 60 << 10, "touched, it takes its 64 MiB");
    madvise(p, big, MADV_DONTNEED);
    check(resident_kib() - before < 4 << 10, "given back, it takes nothing again");
    munmap(p, big);
    check(raw_mmap(NULL, 1UL << 44, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == -1 && errno == ENOMEM,
          "16 TiB is ENOMEM");
}

// ---- mremap: longer, shorter, elsewhere.

static char *anon(char *at, size_t pages, int prot) {
    return mmap(at, pages * PAGE, prot, MAP_PRIVATE | MAP_ANONYMOUS | (at ? MAP_FIXED : 0), -1, 0);
}
static int numbered(const char *p, size_t pages, int base) {
    for (size_t i = 0; i < pages; i++)
        if (p[i * PAGE] != (char)(base + i) || p[i * PAGE + PAGE - 1] != 0) return 0;
    return 1;
}
static void number(char *p, size_t pages, int base) {
    for (size_t i = 0; i < pages; i++) p[i * PAGE] = base + i;
}
static int fails(void *p, int wanted) { return p == MAP_FAILED && errno == wanted; }
static int is_mapped(char *p) { return msync(p, PAGE, MS_ASYNC) == 0; }

static void mremap_part(void) {
    // A place of our own, so it's known what's free.
    char *area = SPOT;
    char *p = anon(area, 4, PROT_READ | PROT_WRITE);
    number(p, 4, 1);
    check(mremap(p, 4 * PAGE, 8 * PAGE, 0) == p && numbered(p, 4, 1) && p[7 * PAGE] == 0, "mremap: longer where it is");
    p[7 * PAGE] = 9;
    check(mremap(p, 8 * PAGE, 3 * PAGE + 1, 0) == p && numbered(p, 4, 1) && !is_mapped(p + 4 * PAGE), "...shorter: the rest is gone");
    check(mremap(p, 4 * PAGE, 8 * PAGE, 0) == p && p[7 * PAGE] == 0, "...longer again: new zeros");
    check(mremap(p, 8 * PAGE, 8 * PAGE, 0) == p, "...as long as it was");
    char *wall = anon(area + 8 * PAGE, 1, PROT_READ);
    check(fails(mremap(p, 8 * PAGE, 9 * PAGE, 0), ENOMEM) && numbered(p, 4, 1), "no room: ENOMEM");
    char *q = mremap(p, 8 * PAGE, 600 * PAGE, MREMAP_MAYMOVE);
    check(q != MAP_FAILED && q != p && numbered(q, 4, 1) && q[599 * PAGE] == 0 && !is_mapped(p), "...or elsewhere, with what's in it");
    q[599 * PAGE] = 5;
    char *to = area + 16 * PAGE;
    anon(to, 6, PROT_READ | PROT_WRITE)[5 * PAGE] = 7;
    check(mremap(q, 600 * PAGE, 4 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, to) == to && numbered(to, 4, 1) && !is_mapped(q) && !is_mapped(q + 599 * PAGE), "MREMAP_FIXED, shorter as well");
    check(to[5 * PAGE] == 7, "...what's after it stays");
    check(fails(mremap(to, 4 * PAGE, 4 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, to + PAGE), EINVAL), "onto itself: EINVAL");
    check(fails(mremap(to, 4 * PAGE, 4 * PAGE, MREMAP_FIXED, area), EINVAL), "MREMAP_FIXED alone: EINVAL");
    check(fails(mremap(to + 1, PAGE, PAGE, 0), EINVAL) && fails(mremap(to, PAGE, 0, 0), EINVAL) && fails(mremap(to, PAGE, PAGE, 64), EINVAL), "nonsense: EINVAL");
    check(fails(mremap(area + 40 * PAGE, PAGE, 2 * PAGE, MREMAP_MAYMOVE), EFAULT), "nothing there: EFAULT");
    munmap(wall, PAGE);

    // The protection goes along, and is the new pages' too.
    char *r = anon(area, 2, PROT_READ | PROT_WRITE);
    r[0] = 3, r[PAGE] = 4;
    mprotect(r, 2 * PAGE, PROT_READ);
    r = mremap(r, 2 * PAGE, 4 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, area + 30 * PAGE);
    check(r[0] == 3 && r[PAGE] == 4 && r[3 * PAGE] == 0, "read-only: still readable");
    check(dies_of(touch, r) == SIGSEGV && dies_of(touch, r + 3 * PAGE) == SIGSEGV, "...and not writable, new pages neither");
    munmap(r, 4 * PAGE);

    // After a fork each has its own.
    if (fork() == 0) {
        char *mine = mremap(to, 4 * PAGE, 5000 * PAGE, MREMAP_MAYMOVE);
        int ok = mine != MAP_FAILED && numbered(mine, 4, 1);
        if (ok) number(mine, 5000, 50);
        _exit(!ok || !numbered(mine, 5000, 50));
    }
    int status;
    wait(&status);
    check(status == 0 && numbered(to, 4, 1), "a child moves and writes its own");
    munmap(area, 64 * PAGE);

    // A file's pages stay the file's.
    int fd = make_file("vmtest.map", 3 * PAGE);
    p = mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    q = anon(NULL, 3, PROT_NONE);
    q = mremap(p, 3 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, q);
    q[PAGE] = 'M';
    char byte = 0;
    check(q != MAP_FAILED && pread(fd, &byte, 1, PAGE) == 1 && byte == 'M', "a shared file mapping, moved, still writes to it");
    munmap(q, 3 * PAGE);
    close(fd);

    // As realloc does it, a page at a time.
    p = anon(NULL, 1, PROT_READ | PROT_WRITE);
    p[0] = 1;
    size_t pages = 1;
    for (; pages < 2000 && p != MAP_FAILED; pages++) {
        p = mremap(p, pages * PAGE, (pages + 1) * PAGE, MREMAP_MAYMOVE);
        if (p != MAP_FAILED) p[pages * PAGE] = 1 + pages;
        if (pages % 100 == 0) anon(NULL, 1, PROT_READ); // in the way
    }
    check(p != MAP_FAILED && numbered(p, pages, 1), "2000 times a page more");
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"brk", brk_part}, {"munmap", munmap_part}, {"flags", flags_part}, {"eof", eof_part},
        {"grows", grows_part}, {"msync", msync_part}, {"stack", stack_part},
        {"madvise", madvise_part}, {"mremap", mremap_part},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    unlink("vmtest.map");
    unlink("vmtest.eof");
    puts(failures ? "vmtest: FAILED" : "vmtest: OK");
    return failures != 0;
}
