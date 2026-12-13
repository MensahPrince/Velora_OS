// nxtest: checks no-execute enforcement and mprotect. Code copied into
// the stack, the heap, read-only data or memory mapped without PROT_EXEC
// must fault (each try runs in a child, which should die of SIGSEGV),
// while PROT_EXEC and mprotect make memory run. Prints one line per check
// and "nxtest: OK" if every one passed.
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("nxtest: %-52s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// mov eax, 42; ret
static const unsigned char code[] = {0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3};
typedef int (*function)(void);

static int run(void *where) {
    return ((function)where)();
}

// What happens to a child that runs `body`: its exit status, or 1000 plus
// the signal that killed it.
static int outcome(void (*body)(void *), void *arg) {
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        body(arg);
        _exit(0);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    return WIFSIGNALED(status) ? 1000 + WTERMSIG(status) : WEXITSTATUS(status);
}

static void run_it(void *where) {
    _exit(run(where));
}
static void write_it(void *where) {
    *(volatile char *)where = 1;
}
static void on_stack(void *arg) {
    (void)arg;
    unsigned char local[16];
    memcpy(local, code, sizeof code);
    run_it(local);
}

static void read_it(void *where) {
    _exit(*(volatile char *)where);
}

// Recurses until the stack runs out: the guard page below a thread's
// stack has to stop it with SIGSEGV, not let it write into whatever lies
// below.
#pragma GCC diagnostic ignored "-Winfinite-recursion" // on purpose
static int deep(int n) {
    volatile char pad[512];
    pad[0] = (char)n;
    return deep(n + 1) + pad[0];
}
static void *overflow(void *arg) {
    (void)arg;
    deep(0);
    return 0;
}
static void overflow_a_thread(void *arg) {
    (void)arg;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, 64 * 1024);
    pthread_t t;
    pthread_create(&t, &attr, overflow, 0);
    pthread_join(t, 0);
    _exit(0); // the guard page didn't stop it
}

static const unsigned char in_rodata[] = {0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3};

#define SEGV (1000 + SIGSEGV)

int main(void) {
    long page = sysconf(_SC_PAGESIZE);

    check(outcome(on_stack, 0) == SEGV, "code on the stack faults");

    unsigned char *heap = malloc(64);
    memcpy(heap, code, sizeof code);
    check(outcome(run_it, heap) == SEGV, "code on the heap faults");

    check(outcome(run_it, (void *)in_rodata) == SEGV, "code in read-only data faults");

    unsigned char *data = mmap(0, page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(data, code, sizeof code);
    check(outcome(run_it, data) == SEGV, "mmap without PROT_EXEC can't run");

    unsigned char *rwx = mmap(0, page, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(rwx, code, sizeof code);
    check(run(rwx) == 42, "mmap with PROT_EXEC runs");

    // The way a JIT works: write, then make it read-and-execute.
    check(mprotect(data, page, PROT_READ | PROT_EXEC) == 0 && run(data) == 42, "mprotect(PROT_EXEC) makes it run");
    check(outcome(write_it, data) == SEGV, "...and without PROT_WRITE, writing faults");
    check(outcome(run_it, data) == 42, "...and a fork child can run it too");
    check(mprotect(data, page, PROT_READ | PROT_WRITE) == 0 && outcome(run_it, data) == SEGV,
          "mprotect back to read-write stops it running");
    data[0] = 0xb8; // writable again
    check(data[0] == 0xb8, "...and it's writable again");

    // Write protection and fork's copy-on-write sharing.
    unsigned char *shared = mmap(0, page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    shared[0] = 'p';
    pid_t pid = fork();
    if (pid == 0) {
        // The frame is shared with the parent: back to writable must still
        // copy it, not write into the parent's.
        if (mprotect(shared, page, PROT_READ) != 0) _exit(1);
        if (mprotect(shared, page, PROT_READ | PROT_WRITE) != 0) _exit(2);
        shared[0] = 'c';
        _exit(shared[0] == 'c' ? 0 : 3);
    }
    int status;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0 && shared[0] == 'p', "mprotect keeps fork's copy-on-write");

    // A file mapped with PROT_EXEC.
    int fd = open("/nxcode.bin", O_RDWR | O_CREAT | O_TRUNC, 0755);
    write(fd, code, sizeof code);
    unsigned char *mapped = mmap(0, page, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
    check(mapped != MAP_FAILED && run(mapped) == 42, "file mapped with PROT_EXEC runs");
    unsigned char *plain = mmap(0, page, PROT_READ, MAP_PRIVATE, fd, 0);
    check(plain != MAP_FAILED && outcome(run_it, plain) == SEGV, "file mapped without it doesn't");
    close(fd);
    unlink("/nxcode.bin");

    errno = 0;
    check(syscall(SYS_mprotect, data + 1, page, PROT_READ) != 0 && errno == EINVAL, "mprotect of an unaligned address: EINVAL");
    munmap(rwx, page);
    errno = 0;
    check(mprotect(rwx, page, PROT_READ) != 0 && errno == ENOMEM, "mprotect of unmapped memory: ENOMEM");
    // The program's own code can still run after mprotect leaves it R+X.
    unsigned long text = (unsigned long)&run & ~(page - 1);
    // (`run` lives in that page, and calling it is what checks.)
    check(mprotect((void *)text, page, PROT_READ | PROT_EXEC) == 0 && run(mapped) == 42,
          "mprotect of the program's own code");

    // PROT_NONE: no access at all, until mprotect gives it back.
    unsigned char *none = mmap(0, 2 * page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(none != MAP_FAILED && outcome(read_it, none) == SEGV, "PROT_NONE memory can't be read");
    check(outcome(write_it, none + page) == SEGV, "...or written");
    int pipe_fds[2];
    pipe(pipe_fds);
    write(pipe_fds[1], "x", 1);
    errno = 0;
    check(read(pipe_fds[0], none, 1) < 0 && errno == EFAULT, "...and read() into it is EFAULT");
    check(mprotect(none, page, PROT_READ | PROT_WRITE) == 0 && (none[0] = 5, none[0] == 5) && outcome(read_it, none + page) == SEGV,
          "mprotect makes one page usable, not the other");
    check(mprotect(none, page, PROT_NONE) == 0 && outcome(read_it, none) == SEGV && mprotect(none, page, PROT_READ) == 0 && none[0] == 5,
          "...and PROT_NONE and back keeps its contents");
    unsigned char *readonly = mmap(0, page, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(readonly != MAP_FAILED && readonly[0] == 0 && outcome(write_it, readonly) == SEGV, "read-only anonymous memory can't be written");
    check(outcome(overflow_a_thread, 0) == SEGV, "a thread overflowing its stack hits the guard page");

    // A shared mapping made writable later, if its file allows it.
    fd = open("/nxshare.bin", O_RDWR | O_CREAT | O_TRUNC, 0644);
    write(fd, "before..", 8);
    unsigned char *share = mmap(0, page, PROT_READ, MAP_SHARED, fd, 0);
    check(share != MAP_FAILED && mprotect(share, page, PROT_READ | PROT_WRITE) == 0,
          "mprotect makes a shared mapping of a writable file writable");
    memcpy(share, "after!!!", 8);
    munmap(share, page);
    char back[9] = {0};
    pread(fd, back, 8, 0);
    check(strcmp(back, "after!!!") == 0, "...and its writes reach the file");
    close(fd);
    fd = open("/nxshare.bin", O_RDONLY);
    share = mmap(0, page, PROT_READ, MAP_SHARED, fd, 0);
    errno = 0;
    check(share != MAP_FAILED && mprotect(share, page, PROT_READ | PROT_WRITE) != 0 && errno == EACCES,
          "...but not of a file opened read-only: EACCES");
    errno = 0;
    check(msync(share, page, MS_SYNC) == 0 && msync(share, page, MS_SYNC | MS_ASYNC) != 0 && errno == EINVAL, "msync of a range");
    munmap(share, page);
    close(fd);
    unlink("/nxshare.bin");

    printf("nxtest: %s\n", failures ? "FAILED" : "OK");
    return failures != 0;
}
