// lazytest: files mapped into memory are read when they're touched, not when
// they're mapped, and nobody can tell but by how long it takes: what's in
// them, private writes, fork, mprotect, mremap, system calls given such
// memory, a file that's removed or cut short before it's read, many
// mappings of one page, threads that touch and replace the same pages; and a
// program that runs can't be written to. Prints one line per check and
// "lazytest: OK" if every one passed; `lazytest NAME` runs one part.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096UL
#define PAGES 700UL
#define RW (PROT_READ | PROT_WRITE)

static int failures;
static const char *self;

static void check(int ok, const char *what) {
    printf("lazytest: %-58s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// What's in byte `at` of the test's file.
static unsigned char byte_at(size_t at) { return (at / PAGE * 7 + at % PAGE * 13 + 1) & 0xff; }

static int right(const unsigned char *p, size_t page) {
    for (size_t i = 0; i < PAGE; i += 61)
        if (p[i] != byte_at(page * PAGE + i)) return 0;
    return 1;
}

static int make(const char *name, size_t size) {
    int fd = open(name, O_CREAT | O_TRUNC | O_RDWR, 0755);
    static unsigned char buffer[PAGE];
    for (size_t at = 0; at < size; at += PAGE) {
        size_t count = size - at < PAGE ? size - at : PAGE;
        for (size_t i = 0; i < count; i++) buffer[i] = byte_at(at + i);
        if (write(fd, buffer, count) != (ssize_t)count) { perror("write"); exit(2); }
    }
    return fd;
}

static unsigned char *map(int fd, size_t pages, int prot, int flags) {
    unsigned char *p = mmap(NULL, pages * PAGE, prot, flags, fd, 0);
    if (p == MAP_FAILED) { perror("mmap"); exit(2); }
    return p;
}

static long resident_pages(void) {
    long size = 0, resident = 0;
    FILE *f = fopen("/proc/self/statm", "r");
    if (f && fscanf(f, "%ld %ld", &size, &resident) != 2) resident = 0;
    if (f) fclose(f);
    return resident;
}

static int dies_of(void (*body)(unsigned char *), unsigned char *p) {
    pid_t pid = fork();
    if (pid == 0) { body(p); _exit(0); }
    int status = 0;
    waitpid(pid, &status, 0);
    return WIFSIGNALED(status) ? WTERMSIG(status) : 0;
}
static void look(unsigned char *p) { (void)*(volatile unsigned char *)p; }
static void touch(unsigned char *p) { *(volatile unsigned char *)p = 1; }

static void read_part(void) {
    int fd = make("lazy.f", PAGES * PAGE - 100);
    long before = resident_pages();
    unsigned char *p = map(fd, PAGES, PROT_READ, MAP_PRIVATE);
    check(resident_pages() - before < 40, "a mapped file takes no memory yet");
    check(right(p + 333 * PAGE, 333), "a page in the middle");
    check(resident_pages() - before < 200, "that doesn't bring all the others");
    int ok = 1;
    for (size_t i = 0; i < PAGES - 1; i++) { size_t page = i * 389 % (PAGES - 1); ok &= right(p + page * PAGE, page); }
    check(ok, "each page, in no order");
    unsigned char *last = p + (PAGES - 1) * PAGE;
    ok = last[PAGE - 101] == byte_at(PAGES * PAGE - 101);
    for (size_t i = PAGE - 100; i < PAGE; i++) ok &= last[i] == 0;
    check(ok, "after the file's end, the rest of the page is zeros");
    munmap(p, PAGES * PAGE);

    p = mmap(NULL, 20 * PAGE, PROT_READ, MAP_SHARED, fd, 100 * PAGE);
    check(right(p + 19 * PAGE, 119) && right(p, 100), "from the middle of the file, shared");
    unsigned char changed[8] = "changed";
    ok = pwrite(fd, changed, 8, 107 * PAGE) == 8 && !memcmp(p + 7 * PAGE, changed, 8);
    ok &= pwrite(fd, changed, 8, 119 * PAGE) == 8 && !memcmp(p + 19 * PAGE, changed, 8);
    check(ok, "...what's written to the file is seen there");
    munmap(p, 20 * PAGE);
    p = map(fd, PAGES, PROT_READ, MAP_PRIVATE | MAP_POPULATE);
    check(right(p + 50 * PAGE, 50), "MAP_POPULATE");
    munmap(p + 50 * PAGE, PAGE);
    check(right(p + 49 * PAGE, 49) && right(p + 51 * PAGE, 51) && dies_of(look, p + 50 * PAGE) == SIGSEGV, "a hole unmapped in it");
    munmap(p, PAGES * PAGE);
    close(fd);
}

static void write_part(void) {
    int fd = make("lazy.f", 64 * PAGE);
    unsigned char *p = map(fd, 64, RW, MAP_PRIVATE), c = 0;
    p[5 * PAGE + 1] = 'w'; // the first touch is a write
    check(p[5 * PAGE + 1] == 'w' && p[5 * PAGE] == byte_at(5 * PAGE) && p[5 * PAGE + 2] == byte_at(5 * PAGE + 2), "a private page, written before it's read");
    check(pread(fd, &c, 1, 5 * PAGE + 1) == 1 && c == byte_at(5 * PAGE + 1), "...the file doesn't change");
    unsigned char *q = map(fd, 64, PROT_READ, MAP_PRIVATE);
    check(right(q + 5 * PAGE, 5), "...nor does another mapping");

    // fork, with pages neither has touched.
    pid_t pid = fork();
    if (pid == 0) {
        int ok = p[5 * PAGE + 1] == 'w' && right(p + 40 * PAGE, 40);
        for (int i = 6; i < 64; i++) p[i * PAGE] = 'c';
        for (int i = 6; i < 64; i++) ok &= p[i * PAGE] == 'c' && p[i * PAGE + 1] == byte_at(i * PAGE + 1);
        _exit(!ok);
    }
    int status = -1, ok = 1;
    waitpid(pid, &status, 0);
    for (int i = 6; i < 64; i++) ok &= right(p + i * PAGE, i);
    check(status == 0, "a child of fork reads and writes its own");
    check(ok, "...and the parent's stay the file's");
    munmap(p, 64 * PAGE);
    munmap(q, 64 * PAGE);
    close(fd);
}

static void protect_part(void) {
    int fd = make("lazy.f", 64 * PAGE);
    unsigned char *p = map(fd, 64, PROT_READ, MAP_PRIVATE);
    check(dies_of(touch, p + PAGE) == SIGSEGV, "a write to an untouched read-only page: SIGSEGV");
    mprotect(p + 2 * PAGE, PAGE, PROT_NONE);
    check(dies_of(look, p + 2 * PAGE) == SIGSEGV && right(p + 3 * PAGE, 3), "made PROT_NONE before it's touched");
    mprotect(p + 2 * PAGE, PAGE, RW);
    p[2 * PAGE + 9] = 'w';
    check(p[2 * PAGE + 9] == 'w' && p[2 * PAGE] == byte_at(2 * PAGE), "...then writable: the file's, with what's written");
    mprotect(p + 32 * PAGE, PAGE, RW);
    mprotect(p + 32 * PAGE, PAGE, PROT_READ);
    check(dies_of(touch, p + 32 * PAGE) == SIGSEGV && right(p + 32 * PAGE, 32), "writable and back, untouched");
    unsigned char *n = map(fd, 4, PROT_NONE, MAP_PRIVATE);
    check(dies_of(look, n) == SIGSEGV && !mprotect(n, 4 * PAGE, PROT_READ) && right(n + PAGE, 1), "mapped PROT_NONE, readable later");
    munmap(n, 4 * PAGE);
    int rd = open("lazy.f", O_RDONLY);
    unsigned char *s = map(rd, 4, PROT_READ, MAP_SHARED);
    check(mprotect(s, PAGE, RW) == -1 && errno == EACCES && right(s, 0), "shared, of a file open for reading: EACCES");
    munmap(s, 4 * PAGE);
    close(rd);
    check(!madvise(p + 40 * PAGE, 4 * PAGE, MADV_DONTNEED) && right(p + 41 * PAGE, 41), "MADV_DONTNEED on untouched pages");
    unsigned char *to = map(-1, 8, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS);
    unsigned char *m = mremap(p + 48 * PAGE, 8 * PAGE, 8 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, to);
    check(m == to && right(m + 3 * PAGE, 51) && right(m, 48), "mremap moves them unread");
    munmap(m, 8 * PAGE);
    // Code from a file: `mov eax, 42; ret`.
    static const unsigned char code[] = {0xb8, 42, 0, 0, 0, 0xc3};
    if (pwrite(fd, code, sizeof code, 60 * PAGE) != sizeof code) failures++;
    int (*run)(void) = (int (*)(void))mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 60 * PAGE);
    check(run() == 42, "code that's read as it runs");
    munmap(p, 64 * PAGE);
    close(fd);
}

static void calls_part(void) {
    int fd = make("lazy.f", 64 * PAGE), out = open("lazy.out", O_CREAT | O_TRUNC | O_RDWR, 0644), fds[2];
    unsigned char *p = map(fd, 64, RW, MAP_PRIVATE);
    int ok = write(out, p, 40 * PAGE) == 40 * PAGE;
    unsigned char *q = map(out, 40, PROT_READ, MAP_PRIVATE);
    for (int i = 0; i < 40; i++) ok &= right(q + i * PAGE, i);
    check(ok, "write() of untouched pages");
    ok = pipe(fds) == 0 && write(fds[1], "hello", 5) == 5 && read(fds[0], p + 50 * PAGE + 4090, 5) == 5;
    check(ok && !memcmp(p + 50 * PAGE + 4090, "hello", 5) && p[50 * PAGE + 4095] == byte_at(50 * PAGE + 4095), "read() into one");
    int other = open("lazy.f", O_RDONLY);
    ok = pread(other, p + 60 * PAGE, PAGE, 60 * PAGE) == (ssize_t)PAGE && right(p + 60 * PAGE, 60);
    check(ok, "read() of a file into its own mapping");
    int rd = open("lazy.f", O_RDONLY);
    unsigned char *r = map(rd, 64, PROT_READ, MAP_PRIVATE);
    check(write(fds[1], "x", 1) == 1 && read(fds[0], r + 33 * PAGE, 1) == -1 && errno == EFAULT, "read() into a read-only one: EFAULT");
    // A futex in one, private and shared: the word isn't what it's said to be.
    unsigned word;
    memcpy(&word, (unsigned char[]){byte_at(20 * PAGE), byte_at(20 * PAGE + 1), byte_at(20 * PAGE + 2), byte_at(20 * PAGE + 3)}, 4);
    struct timespec short_time = {0, 20000000};
    unsigned char *s = map(rd, 64, PROT_READ, MAP_SHARED);
    ok = syscall(SYS_futex, r + 20 * PAGE, FUTEX_WAIT, word, &short_time, 0, 0) == -1 && errno == ETIMEDOUT;
    ok &= syscall(SYS_futex, s + 20 * PAGE, FUTEX_WAIT, word + 1, &short_time, 0, 0) == -1 && errno == EAGAIN;
    check(ok, "futex() on them");
    munmap(p, 64 * PAGE), munmap(q, 40 * PAGE), munmap(r, 64 * PAGE), munmap(s, 64 * PAGE);
    close(fd), close(out), close(other), close(rd), close(fds[0]), close(fds[1]);
}

static void gone_part(void) {
    int fd = make("lazy.g", 64 * PAGE);
    unsigned char *p = map(fd, 64, PROT_READ, MAP_PRIVATE);
    close(fd);
    unlink("lazy.g");
    int again = make("lazy.g", PAGE); // may get its number
    int ok = 1;
    for (int i = 63; i >= 0; i--) ok &= right(p + i * PAGE, i);
    check(ok, "a file removed before it's read");
    munmap(p, 64 * PAGE);
    close(again);

    fd = make("lazy.f", 64 * PAGE);
    p = map(fd, 64, RW, MAP_PRIVATE);
    if (ftruncate(fd, 10 * PAGE)) failures++;
    check(right(p + 9 * PAGE, 9) && dies_of(look, p + 40 * PAGE) == SIGBUS, "cut short before it's read: SIGBUS");
    int null = open("lazy.out", O_CREAT | O_RDWR, 0644);
    check(write(null, p + 40 * PAGE, 100) == -1 && errno == EFAULT, "...and EFAULT for a system call");
    close(null);
    munmap(p, 64 * PAGE);
    close(fd);
}

static void many_part(void) {
    enum { MANY = 600 };
    static unsigned char *all[MANY];
    int fd = make("lazy.f", 2 * PAGE), ok = 1;
    for (int i = 0; i < MANY; i++) all[i] = map(fd, 2, RW, MAP_PRIVATE);
    for (int i = 0; i < MANY; i++) ok &= right(all[i] + PAGE, 1);
    check(ok, "one page mapped 600 times");
    for (int i = 0; i < MANY; i++) all[i][PAGE] = i;
    for (int i = 0; i < MANY; i++) ok &= all[i][PAGE] == (unsigned char)i && all[i][PAGE + 1] == byte_at(PAGE + 1);
    check(ok, "...each with its own writes");
    for (int i = 0; i < MANY; i++) munmap(all[i], 2 * PAGE);
    close(fd);
}

// ---- Threads: some read and check, one puts other mappings there.

static unsigned char *volatile place;
static volatile int stop;
static int wrong;

static void *reader(void *seed) {
    unsigned x = (unsigned)(long)seed;
    while (!stop) {
        x = x * 1103515245 + 12345;
        size_t page = (x >> 8) % 256;
        if (!right(place + page * PAGE, page)) __atomic_fetch_add(&wrong, 1, __ATOMIC_RELAXED);
    }
    return NULL;
}

static void threads_part(void) {
    int fd = make("lazy.f", 256 * PAGE);
    place = map(fd, 256, PROT_READ, MAP_PRIVATE);
    pthread_t threads[4];
    for (long i = 0; i < 4; i++) pthread_create(&threads[i], NULL, reader, (void *)(i + 1));
    for (int i = 0; i < 600; i++) {
        size_t at = i * 37 % 200;
        mmap(place + at * PAGE, 56 * PAGE, i % 3 ? PROT_READ : RW, MAP_PRIVATE | MAP_FIXED, fd, at * PAGE);
        if (i % 5 == 0) mprotect(place, 256 * PAGE, i % 2 ? RW : PROT_READ);
        if (i % 50 == 0) {
            pid_t pid = fork();
            if (pid == 0) _exit(!right(place + at * PAGE, at));
            int status = -1;
            waitpid(pid, &status, 0);
            if (status) __atomic_fetch_add(&wrong, 1, __ATOMIC_RELAXED);
        }
    }
    stop = 1;
    for (int i = 0; i < 4; i++) pthread_join(threads[i], NULL);
    check(wrong == 0, "four threads read what a fifth maps again and again");
    munmap(place, 256 * PAGE);
    close(fd);
}

// ---- A program that runs.

static int copy_self(const char *name) {
    static char buffer[65536];
    int from = open(self, O_RDONLY), to = open(name, O_CREAT | O_TRUNC | O_WRONLY, 0755);
    ssize_t count;
    while ((count = read(from, buffer, sizeof buffer)) > 0) if (write(to, buffer, count) != count) return 0;
    close(from), close(to);
    return count == 0;
}

static void running_part(void) {
    int in[2], out[2], status = -1;
    char c = 0;
    if (!copy_self("lazy.prog") || pipe(in) || pipe(out)) { check(0, "a copy of this program"); return; }
    int early = open("lazy.prog", O_RDONLY);
    pid_t pid = fork();
    if (pid == 0) {
        dup2(in[0], 0), dup2(out[1], 1);
        close(in[1]), close(out[0]);
        execl("./lazy.prog", "lazy.prog", "wait", NULL);
        _exit(9);
    }
    check(read(out[0], &c, 1) == 1 && c == 'r', "it runs");
    int fd = open("lazy.prog", O_WRONLY);
    check(fd == -1 && errno == ETXTBSY, "a running program can't be opened for writing: ETXTBSY");
    fd = open("lazy.prog", O_RDWR | O_TRUNC);
    check(fd == -1 && errno == ETXTBSY, "...nor cut");
    check(truncate("lazy.prog", 0) == -1 && errno == ETXTBSY, "...nor by truncate()");
    fd = open("lazy.prog", O_RDONLY);
    check(fd >= 0, "...but read");
    close(fd);
    check(rename("lazy.prog", "lazy.old") == 0 && copy_self("lazy.prog"), "...and replaced by another of its name");
    if (write(in[1], "go", 1) != 1) failures++;
    waitpid(pid, &status, 0);
    check(status == 0, "it, and its child, go on with the old one");
    fd = open("lazy.old", O_WRONLY);
    check(fd >= 0, "once it has ended it can be written");
    close(fd), close(early);
    close(in[0]), close(in[1]), close(out[0]), close(out[1]);
    unlink("lazy.prog"), unlink("lazy.old");
}

// What the copy does: say it's there, wait, then have a child do something
// neither has done yet.
static int wait_here(void) {
    char c;
    if (write(1, "r", 1) != 1 || read(0, &c, 1) != 1) return 1;
    pid_t pid = fork();
    if (pid == 0) {
        char text[64];
        snprintf(text, sizeof text, "%.3f %s", 1.5, strerror(ENOENT));
        _exit(strncmp(text, "1.500 No", 8) != 0);
    }
    int status = -1;
    waitpid(pid, &status, 0);
    return status != 0;
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "wait")) return wait_here();
    self = "/proc/self/exe";
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"read", read_part}, {"write", write_part}, {"protect", protect_part}, {"calls", calls_part},
        {"gone", gone_part}, {"many", many_part}, {"threads", threads_part}, {"running", running_part},
    };
    if (chdir("/tmp")) return 2;
    char dir[] = "/tmp/lazyXXXXXX";
    if (!mkdtemp(dir) || chdir(dir)) return 2;
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    unlink("lazy.f"), unlink("lazy.g"), unlink("lazy.out");
    if (chdir("/") == 0) rmdir(dir);
    puts(failures ? "lazytest: FAILED" : "lazytest: OK");
    return failures != 0;
}
