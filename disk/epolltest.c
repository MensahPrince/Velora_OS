// epolltest: epoll and eventfd, checked against what Linux does: making
// an instance, epoll_ctl's checks, level- and edge-triggered and one-shot
// reports, what happens when a watched descriptor is closed, epoll
// instances watching each other, eventfd's counter, and waits that a
// write, an epoll_ctl from another process, a signal or a timeout ends.
// Prints one line per check and "epolltest: OK" if every one passed;
// `epolltest NAME` runs one part (create, ctl, wait, edge, close, nest,
// eventfd, block, tty). It writes a scratch file in the current directory.
//
// The tty part watches the terminal, and runs only when named
// (`epolltest tty`): it needs a terminal as standard input (it's skipped
// without one), and someone to type a line when it prints "type now" (on
// standard error, as the rest may be redirected).
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <termios.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef EPOLLEXCLUSIVE
#define EPOLLEXCLUSIVE (1u << 28)
#endif
#ifndef SYS_epoll_pwait2
#define SYS_epoll_pwait2 441
#endif

static int failures;

static void check(int ok, const char *what) {
    printf("epolltest: %-60s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// The result of a call that should fail: -errno, or what it returned.
static long err(long result) { return result < 0 ? -errno : result; }

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000};
    nanosleep(&t, NULL);
}

static int add(int ep, int fd, unsigned events, uint64_t data) {
    struct epoll_event event = {.events = events, .data.u64 = data};
    return epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event) < 0 ? -errno : 0;
}

static int mod(int ep, int fd, unsigned events, uint64_t data) {
    struct epoll_event event = {.events = events, .data.u64 = data};
    return epoll_ctl(ep, EPOLL_CTL_MOD, fd, &event) < 0 ? -errno : 0;
}

// Wait up to `ms` for one event; its events in *events and data in *data.
static int wait1(int ep, int ms, unsigned *events, uint64_t *data) {
    struct epoll_event event = {0};
    int n = epoll_wait(ep, &event, 1, ms);
    if (n < 0) return -errno;
    if (events) *events = event.events;
    if (data) *data = event.data.u64;
    return n;
}

static void put_byte(int fd) { write(fd, "x", 1); }

// ---- create ----

static void test_create(void) {
    int ep = epoll_create1(0);
    check(ep >= 0, "epoll_create1(0)");
    check(fcntl(ep, F_GETFD) == 0, "without EPOLL_CLOEXEC, not close-on-exec");
    int ep2 = epoll_create1(EPOLL_CLOEXEC);
    check(ep2 >= 0 && fcntl(ep2, F_GETFD) == FD_CLOEXEC, "EPOLL_CLOEXEC: close-on-exec");
    check(err(epoll_create1(1)) == -EINVAL, "an unknown flag: EINVAL");
    check(err(syscall(SYS_epoll_create, 0)) == -EINVAL, "epoll_create(0): EINVAL");
    int ep3 = syscall(SYS_epoll_create, 1);
    check(ep3 >= 0, "epoll_create(1)");
    char c;
    check(err(read(ep, &c, 1)) == -EINVAL, "read on an epoll fd: EINVAL");
    check(err(write(ep, "x", 1)) == -EINVAL, "write on an epoll fd: EINVAL");
    check(lseek(ep, 0, SEEK_SET) == 0, "lseek on an epoll fd: does nothing, gives 0");
    struct stat st;
    check(fstat(ep, &st) == 0 && (st.st_mode & S_IFMT) == 0, "fstat: no file type (an anonymous inode)");
    check((fcntl(ep, F_GETFL) & O_ACCMODE) == O_RDWR, "open for reading and writing");
    close(ep);
    close(ep2);
    close(ep3);
}

// ---- ctl ----

static void test_ctl(void) {
    int ep = epoll_create1(0), p[2], q[2];
    pipe(p);
    pipe(q);
    check(add(ep, p[0], EPOLLIN, 1) == 0, "add a pipe");
    check(add(ep, p[0], EPOLLIN, 1) == -EEXIST, "add it again: EEXIST");
    check(mod(ep, p[1], EPOLLOUT, 1) == -ENOENT, "change one not added: ENOENT");
    check(err(epoll_ctl(ep, EPOLL_CTL_DEL, p[1], NULL)) == -ENOENT, "remove one not added: ENOENT");
    check(err(epoll_ctl(ep, EPOLL_CTL_DEL, p[0], NULL)) == 0, "remove with a NULL event");
    check(add(ep, p[0], EPOLLIN, 1) == 0, "add it back");

    int file = open("epolltest.tmp", O_RDWR | O_CREAT | O_TRUNC, 0644);
    check(add(ep, file, EPOLLIN, 0) == -EPERM, "a regular file: EPERM");
    close(file);
    unlink("epolltest.tmp");
    check(add(ep, ep, EPOLLIN, 0) == -EINVAL, "the epoll fd itself: EINVAL");
    int same = dup(ep);
    check(add(ep, same, EPOLLIN, 0) == -EINVAL, "a dup of the epoll fd: EINVAL");
    close(same);
    check(add(p[0], q[0], EPOLLIN, 0) == -EINVAL, "a pipe as the epoll fd: EINVAL");
    check(add(ep, 99, EPOLLIN, 0) == -EBADF, "a closed fd: EBADF");
    check(add(ep, -1, EPOLLIN, 0) == -EBADF, "fd -1: EBADF");
    check(add(99, q[0], EPOLLIN, 0) == -EBADF, "a closed epoll fd: EBADF");
    struct epoll_event event = {.events = EPOLLIN};
    check(err(epoll_ctl(ep, 99, q[0], &event)) == -EINVAL, "an unknown op: EINVAL");
    check(err(epoll_ctl(ep, EPOLL_CTL_ADD, q[0], NULL)) == -EFAULT, "add with a NULL event: EFAULT");

    check(add(ep, q[0], EPOLLIN | EPOLLEXCLUSIVE | EPOLLONESHOT, 0) == -EINVAL, "EPOLLEXCLUSIVE with EPOLLONESHOT: EINVAL");
    int inner = epoll_create1(0);
    check(add(ep, inner, EPOLLIN | EPOLLEXCLUSIVE, 0) == -EINVAL, "EPOLLEXCLUSIVE on an epoll fd: EINVAL");
    check(mod(ep, p[0], EPOLLIN | EPOLLEXCLUSIVE, 0) == -EINVAL, "changing to EPOLLEXCLUSIVE: EINVAL");
    check(add(ep, q[0], EPOLLIN | EPOLLEXCLUSIVE, 0) == 0, "add with EPOLLEXCLUSIVE");
    check(mod(ep, q[0], EPOLLIN, 0) == -EINVAL, "changing an EPOLLEXCLUSIVE one: EINVAL");
    close(inner);
    close(ep);
    close(p[0]), close(p[1]), close(q[0]), close(q[1]);
}

// ---- wait ----

static void test_wait(void) {
    int ep = epoll_create1(0), p[2];
    pipe(p);
    struct epoll_event events[4];
    check(err(epoll_wait(ep, events, 0, 0)) == -EINVAL, "maxevents 0: EINVAL");
    check(err(epoll_wait(ep, events, -1, 0)) == -EINVAL, "maxevents -1: EINVAL");
    check(err(epoll_wait(99, events, 1, 0)) == -EBADF, "a closed epoll fd: EBADF");
    check(err(epoll_wait(p[0], events, 1, 0)) == -EINVAL, "a pipe as the epoll fd: EINVAL");

    add(ep, p[0], EPOLLIN, 0x1122334455667788ull);
    check(epoll_wait(ep, events, 4, 0) == 0, "nothing ready, timeout 0: 0");
    long start = now_ms();
    int n = epoll_wait(ep, events, 4, 100);
    long took = now_ms() - start;
    check(n == 0 && took >= 90, "nothing ready, timeout 100 ms: 0 after 100 ms");

    put_byte(p[1]);
    unsigned got = 0;
    uint64_t data = 0;
    check(wait1(ep, 0, &got, &data) == 1 && got == EPOLLIN, "a byte in the pipe: EPOLLIN");
    check(data == 0x1122334455667788ull, "with the data it was added with");
    check(wait1(ep, 0, &got, NULL) == 1, "level-triggered: reported again");
    check(err(epoll_wait(ep, NULL, 1, 0)) == -EFAULT, "events NULL with something ready: EFAULT");

    struct pollfd pfd = {.fd = ep, .events = POLLIN};
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLIN, "poll on the epoll fd: POLLIN when something's ready");
    char c;
    read(p[0], &c, 1);
    check(poll(&pfd, 1, 0) == 0, "and nothing when not");

    add(ep, p[1], EPOLLOUT, 2);
    check(wait1(ep, 0, &got, &data) == 1 && got == EPOLLOUT && data == 2, "the write end: EPOLLOUT");

    // Two ready, one at a time: they take turns.
    put_byte(p[1]);
    uint64_t first = 0, second = 0;
    wait1(ep, 0, NULL, &first);
    wait1(ep, 0, NULL, &second);
    check(first != second, "maxevents 1 with two ready: they take turns");
    check(epoll_wait(ep, events, 4, 0) == 2, "both at once with room for them");
    close(ep);
    close(p[0]), close(p[1]);

    // Hang-up and error, asked for or not.
    int q[2];
    ep = epoll_create1(0);
    pipe(q);
    add(ep, q[0], 0, 0);
    close(q[1]);
    check(wait1(ep, 0, &got, NULL) == 1 && got == EPOLLHUP, "writers gone: EPOLLHUP, though not asked for");
    close(ep);
    close(q[0]);
    ep = epoll_create1(0);
    pipe(q);
    add(ep, q[1], EPOLLOUT, 0);
    close(q[0]);
    check(wait1(ep, 0, &got, NULL) == 1 && got == (EPOLLOUT | EPOLLERR), "readers gone: EPOLLOUT and EPOLLERR");
    close(ep);
    close(q[1]);
}

// ---- edge-triggered and one-shot ----

static void test_edge(void) {
    int ep = epoll_create1(0), p[2];
    pipe(p);
    add(ep, p[0], EPOLLIN | EPOLLET, 0);
    check(wait1(ep, 0, NULL, NULL) == 0, "edge-triggered, empty: nothing");
    put_byte(p[1]);
    check(wait1(ep, 0, NULL, NULL) == 1, "a byte: reported");
    check(wait1(ep, 0, NULL, NULL) == 0, "then not again");
    put_byte(p[1]);
    check(wait1(ep, 0, NULL, NULL) == 1, "another byte: reported again");
    char c;
    read(p[0], &c, 1);
    check(wait1(ep, 0, NULL, NULL) == 0, "a read leaving data: nothing new");
    mod(ep, p[0], EPOLLIN | EPOLLET, 0);
    check(wait1(ep, 0, NULL, NULL) == 1, "EPOLL_CTL_MOD while ready: reported");

    // The write end: room again only once a full pipe drains.
    add(ep, p[1], EPOLLOUT | EPOLLET, 1);
    epoll_ctl(ep, EPOLL_CTL_DEL, p[0], NULL);
    check(wait1(ep, 0, NULL, NULL) == 1, "edge-triggered write end: reported");
    check(wait1(ep, 0, NULL, NULL) == 0, "then not again");
    read(p[0], &c, 1);
    check(wait1(ep, 0, NULL, NULL) == 0, "a read from a pipe that wasn't full: nothing");
    fcntl(p[1], F_SETFL, O_NONBLOCK);
    char block[4096];
    memset(block, 'y', sizeof block);
    long filled = 0, n;
    while ((n = write(p[1], block, sizeof block)) > 0) filled += n;
    check(filled > 60000 && errno == EAGAIN, "filled the pipe");
    check(wait1(ep, 0, NULL, NULL) == 0, "full: nothing");
    fcntl(p[0], F_SETFL, O_NONBLOCK);
    while (read(p[0], block, sizeof block) > 0) {
    }
    check(wait1(ep, 0, NULL, NULL) == 1, "drained: reported");
    close(ep);

    // One-shot.
    ep = epoll_create1(0);
    add(ep, p[0], EPOLLIN | EPOLLONESHOT, 0);
    put_byte(p[1]);
    check(wait1(ep, 0, NULL, NULL) == 1, "one-shot: reported");
    check(wait1(ep, 0, NULL, NULL) == 0, "then not, though still ready");
    put_byte(p[1]);
    check(wait1(ep, 0, NULL, NULL) == 0, "nor after more data");
    check(add(ep, p[0], EPOLLIN, 0) == -EEXIST, "still added");
    mod(ep, p[0], EPOLLIN | EPOLLONESHOT, 0);
    check(wait1(ep, 0, NULL, NULL) == 1, "EPOLL_CTL_MOD: reported again");
    close(ep);
    close(p[0]), close(p[1]);
}

// ---- closing what's watched ----

static void test_close(void) {
    int ep = epoll_create1(0), p[2];
    pipe(p);
    add(ep, p[0], EPOLLIN, 7);
    int copy = dup(p[0]);
    close(p[0]);
    put_byte(p[1]);
    uint64_t data = 0;
    check(wait1(ep, 0, NULL, &data) == 1 && data == 7, "added fd closed, a dup open: still reported");
    check(err(epoll_ctl(ep, EPOLL_CTL_DEL, p[0], NULL)) == -EBADF, "removing it by the closed number: EBADF");
    close(copy);
    check(wait1(ep, 0, NULL, NULL) == 0, "every fd for it closed: gone");
    int q[2];
    pipe(q); // likely reuses the numbers
    check(add(ep, q[0], EPOLLIN, 8) == 0, "a new pipe on the same number can be added");
    close(ep);
    close(p[1]), close(q[0]), close(q[1]);
}

// ---- epoll instances watching each other ----

static void test_nest(void) {
    int outer = epoll_create1(0), inner = epoll_create1(0), p[2];
    pipe(p);
    add(inner, p[0], EPOLLIN, 1);
    check(add(outer, inner, EPOLLIN, 2) == 0, "an epoll fd in another");
    check(wait1(outer, 0, NULL, NULL) == 0, "nothing ready: nothing");
    put_byte(p[1]);
    unsigned got = 0;
    uint64_t data = 0;
    check(wait1(outer, 0, &got, &data) == 1 && got == EPOLLIN && data == 2, "a byte in the pipe: the inner one is readable");
    check(wait1(inner, 0, NULL, &data) == 1 && data == 1, "and the inner one has the pipe");
    check(add(inner, outer, EPOLLIN, 0) == -ELOOP, "a loop: ELOOP");
    close(outer);
    close(inner);

    int chain[6];
    for (int i = 0; i < 6; i++) chain[i] = epoll_create1(0);
    int ok = 1;
    for (int i = 0; i < 4; i++) ok &= add(chain[i], chain[i + 1], EPOLLIN, 0) == 0;
    check(ok, "a chain of five");
    check(add(chain[4], chain[5], EPOLLIN, 0) == -ELOOP, "a sixth: ELOOP");
    check(add(chain[5], chain[0], EPOLLIN, 0) == -ELOOP, "a sixth on top: ELOOP");
    for (int i = 0; i < 6; i++) close(chain[i]);
    close(p[0]), close(p[1]);
}

// ---- eventfd ----

static uint64_t take(int fd) {
    uint64_t value = 0;
    return read(fd, &value, 8) == 8 ? value : (uint64_t)-errno;
}

static long give(int fd, uint64_t value) { return err(write(fd, &value, 8)); }

static void test_eventfd(void) {
    int fd = eventfd(5, EFD_NONBLOCK);
    check(fd >= 0, "eventfd(5)");
    check(take(fd) == 5, "read: 5");
    check(take(fd) == (uint64_t)-EAGAIN, "empty, non-blocking: EAGAIN");
    give(fd, 3);
    give(fd, 4);
    check(take(fd) == 7, "write 3 and 4, read: 7");
    uint32_t small;
    check(err(read(fd, &small, 4)) == -EINVAL, "a 4-byte read: EINVAL");
    check(err(write(fd, &small, 4)) == -EINVAL, "a 4-byte write: EINVAL");
    check(give(fd, UINT64_MAX) == -EINVAL, "writing 2^64-1: EINVAL");
    check(give(fd, UINT64_MAX - 1) == 8, "writing 2^64-2");
    check(give(fd, 1) == -EAGAIN, "then 1 more: EAGAIN");
    take(fd);
    uint64_t two[2] = {1, 1000};
    check(err(write(fd, two, 16)) == -EINVAL, "a 16-byte write: EINVAL");
    give(fd, 6);
    check(err(read(fd, two, 16)) == 8 && two[0] == 6, "a 16-byte read: 8");
    close(fd);

    fd = eventfd(3, EFD_SEMAPHORE | EFD_NONBLOCK);
    check(take(fd) == 1 && take(fd) == 1 && take(fd) == 1, "EFD_SEMAPHORE: 1 at a time");
    check(take(fd) == (uint64_t)-EAGAIN, "then EAGAIN");
    close(fd);

    check(err(eventfd(0, 8)) == -EINVAL, "an unknown flag: EINVAL");
    fd = eventfd(0, EFD_CLOEXEC);
    check(fcntl(fd, F_GETFD) == FD_CLOEXEC, "EFD_CLOEXEC: close-on-exec");
    check((fcntl(fd, F_GETFL) & (O_NONBLOCK | O_ACCMODE)) == O_RDWR, "blocking, open for reading and writing");
    struct stat st;
    check(fstat(fd, &st) == 0 && (st.st_mode & S_IFMT) == 0, "fstat: no file type");
    close(fd);
    fd = syscall(SYS_eventfd, 9);
    check(fd >= 0 && take(fd) == 9, "the old eventfd syscall");
    close(fd);

    fd = eventfd(0, EFD_NONBLOCK);
    int ep = epoll_create1(0);
    add(ep, fd, EPOLLIN | EPOLLOUT, 0);
    unsigned got = 0;
    check(wait1(ep, 0, &got, NULL) == 1 && got == EPOLLOUT, "in epoll, empty: EPOLLOUT");
    give(fd, 1);
    check(wait1(ep, 0, &got, NULL) == 1 && got == (EPOLLIN | EPOLLOUT), "after a write: EPOLLIN too");
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLIN, "poll: POLLIN");
    mod(ep, fd, EPOLLIN | EPOLLET, 0);
    check(wait1(ep, 0, NULL, NULL) == 1 && wait1(ep, 0, NULL, NULL) == 0, "edge-triggered: once");
    give(fd, 1);
    check(wait1(ep, 0, NULL, NULL) == 1, "another write: again");
    close(ep);
    close(fd);
}

// ---- waits that end ----

static volatile sig_atomic_t usr1;
static void on_usr1(int sig) {
    (void)sig;
    usr1 = 1;
}

// A child that sleeps `ms`, then runs `then`.
static pid_t later(long ms, void (*then)(void *), void *arg) {
    pid_t child = fork();
    if (child == 0) {
        sleep_ms(ms);
        then(arg);
        _exit(0);
    }
    return child;
}

static void write_to(void *fd) { put_byte(*(int *)fd); }
static void give_one(void *fd) { give(*(int *)fd, 1); }
static void signal_parent(void *unused) {
    (void)unused;
    kill(getppid(), SIGUSR1);
}

static int late_ep, late_fd;
static void add_late(void *unused) {
    (void)unused;
    put_byte(late_fd + 1); // the write end, opened right after
    add(late_ep, late_fd, EPOLLIN, 5);
}

static void test_block(void) {
    int ep = epoll_create1(0), p[2];
    pipe(p);
    add(ep, p[0], EPOLLIN, 0);
    long start = now_ms();
    pid_t child = later(100, write_to, &p[1]);
    int n = wait1(ep, 2000, NULL, NULL);
    long took = now_ms() - start;
    waitpid(child, NULL, 0);
    check(n == 1 && took >= 80 && took < 1500, "a wait ends when another process writes");
    close(ep);
    close(p[0]), close(p[1]);

    int fd = eventfd(0, 0);
    start = now_ms();
    child = later(100, give_one, &fd);
    uint64_t value = take(fd);
    took = now_ms() - start;
    waitpid(child, NULL, 0);
    check(value == 1 && took >= 80, "an eventfd read waits for a write");
    close(fd);

    // epoll_ctl in another process (sharing the instance) wakes the wait.
    late_ep = epoll_create1(0);
    pipe(p);
    late_fd = p[0];
    if (p[1] == p[0] + 1) {
        child = later(100, add_late, NULL);
        uint64_t data = 0;
        n = wait1(late_ep, 2000, NULL, &data);
        waitpid(child, NULL, 0);
        check(n == 1 && data == 5, "a wait ends when another process adds something ready");
    }
    close(late_ep);
    close(p[0]), close(p[1]);

    // More than a handful watched.
    ep = epoll_create1(0);
    int many[12][2];
    for (int i = 0; i < 12; i++) {
        pipe(many[i]);
        add(ep, many[i][0], EPOLLIN, i);
    }
    child = later(100, write_to, &many[11][1]);
    uint64_t data = 0;
    n = wait1(ep, 2000, NULL, &data);
    waitpid(child, NULL, 0);
    check(n == 1 && data == 11, "twelve pipes watched: the last one's write ends the wait");
    for (int i = 0; i < 12; i++) close(many[i][0]), close(many[i][1]);

    // Signals: EINTR even under SA_RESTART.
    struct sigaction sa = {0};
    sa.sa_handler = on_usr1;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    usr1 = 0;
    child = later(100, signal_parent, NULL);
    n = wait1(ep, 2000, NULL, NULL);
    waitpid(child, NULL, 0);
    check(n == -EINTR && usr1, "a signal: EINTR, even with SA_RESTART");

    // epoll_pwait with the signal blocked: no EINTR; the handler runs after.
    sigset_t block;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    usr1 = 0;
    child = later(50, signal_parent, NULL);
    struct epoll_event event;
    n = epoll_pwait(ep, &event, 1, 300, &block);
    waitpid(child, NULL, 0);
    check(n == 0 && usr1, "epoll_pwait with it blocked: times out, then the handler runs");
    check(err(syscall(SYS_epoll_pwait, ep, &event, 1, 0, &block, 4)) == -EINVAL, "epoll_pwait with sigsetsize 4: EINVAL");

    struct timespec timeout = {0, 50000000};
    start = now_ms();
    n = syscall(SYS_epoll_pwait2, ep, &event, 1, &timeout, NULL, 8);
    took = now_ms() - start;
    check(n == 0 && took >= 40, "epoll_pwait2 with 50 ms: 0 after 50 ms");
    close(ep);
}

// ---- the terminal ----

static void test_tty(void) {
    if (!isatty(0)) {
        printf("epolltest: (no terminal: tty part skipped)\n");
        return;
    }
    tcflush(0, TCIFLUSH);
    int level = epoll_create1(0), edge = epoll_create1(0);
    check(add(level, 0, EPOLLIN, 0) == 0 && add(edge, 0, EPOLLIN | EPOLLET, 0) == 0, "the terminal can be watched");
    check(wait1(level, 0, NULL, NULL) == 0, "nothing typed: nothing");
    check(wait1(edge, 0, NULL, NULL) == 0, "nor edge-triggered");
    fprintf(stderr, "epolltest: type now: a line, then Enter\n");
    unsigned got = 0;
    int n = wait1(level, 20000, &got, NULL);
    check(n == 1 && got == EPOLLIN, "a line typed: EPOLLIN");
    int ready = 0;
    ioctl(0, FIONREAD, &ready);
    check(ready > 0, "with bytes to read");
    check(wait1(level, 0, NULL, NULL) == 1, "level-triggered: again");
    check(wait1(edge, 0, NULL, NULL) == 1 && wait1(edge, 0, NULL, NULL) == 0, "edge-triggered: once");
    char line[256];
    long len = read(0, line, sizeof line);
    check(len > 0 && line[len - 1] == '\n', "read the line");
    check(wait1(level, 0, NULL, NULL) == 0, "read: nothing left");
    close(level);
    close(edge);
}

int main(int argc, char **argv) {
    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {
        {"create", test_create}, {"ctl", test_ctl},   {"wait", test_wait},       {"edge", test_edge},
        {"close", test_close},   {"nest", test_nest}, {"eventfd", test_eventfd}, {"block", test_block},
        {"tty", test_tty},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2 && parts[i].run != test_tty;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    if (failures) {
        printf("epolltest: %d FAILED\n", failures);
        return 1;
    }
    printf("epolltest: OK\n");
    return 0;
}
