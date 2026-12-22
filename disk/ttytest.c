// ttytest: the terminal and pipe fixes from the first audit
// (terminal_audit_1.md). Pipes hold 64 KiB and keep writes of up to
// PIPE_BUF bytes whole; poll reports what Linux's does for pipes whose
// other end has gone, and takes long lists; FIONBIO, FIONREAD, FIOCLEX
// and F_GETPIPE_SZ work on any descriptor they apply to; dup3 refuses
// unknown flags; tcsetpgrp checks the group; and a raw terminal read
// waits VTIME. Prints one line per check and "ttytest: OK" if every one
// passed; `ttytest NAME` runs one part (pipe, writev, poll, ioctl, dup3, tty).
//
// The tty part needs the terminal as standard input, in the foreground;
// it's skipped otherwise.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#ifndef F_GETPIPE_SZ
#define F_GETPIPE_SZ 1032
#endif

static int failures;

static void check(int ok, const char *what) {
    printf("ttytest: %-58s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void sleep_ms(int ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
}

// An alarm that interrupts a call stuck waiting (on a kernel that gets it
// wrong) rather than restarting it: a child sends SIGALRM after `ms`.
// (Not alarm(2), which Velora doesn't have yet.)
static void on_alarm(int sig) { (void)sig; }
static pid_t alarm_child;

static void arm_alarm(int ms) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm; // no SA_RESTART
    sigaction(SIGALRM, &sa, NULL);
    pid_t parent = getpid();
    alarm_child = fork();
    if (alarm_child == 0) {
        sleep_ms(ms);
        kill(parent, SIGALRM);
        _exit(0);
    }
}

// Leaves errno as the interrupted call set it.
static void disarm_alarm(void) {
    int saved = errno;
    kill(alarm_child, SIGKILL);
    waitpid(alarm_child, NULL, 0);
    errno = saved;
}

// ---- pipes: size and PIPE_BUF ----

#define RECORD 1000
#define RECORDS 300

// Writes RECORDS records of RECORD bytes, each `tag` repeated, newline last.
static void write_records(int fd, char tag) {
    char record[RECORD];
    memset(record, tag, RECORD - 1);
    record[RECORD - 1] = '\n';
    for (int i = 0; i < RECORDS; i++) {
        if (write(fd, record, RECORD) != RECORD) _exit(1);
    }
    _exit(0);
}

static void test_pipe(void) {
    int p[2];
    pipe(p);
    check(fcntl(p[0], F_GETPIPE_SZ) == 65536, "F_GETPIPE_SZ is 64 KiB");
    check(fcntl(p[1], F_GETPIPE_SZ) == 65536, "F_GETPIPE_SZ on the write end too");
    int dir = open("/", O_RDONLY);
    errno = 0;
    check(fcntl(dir, F_GETPIPE_SZ) == -1 && errno == EBADF, "F_GETPIPE_SZ on a directory: EBADF");
    close(dir);

    // A non-blocking write fills 64 KiB, no more.
    static char big[100000];
    memset(big, 'x', sizeof big);
    fcntl(p[1], F_SETFL, O_NONBLOCK);
    long n = write(p[1], big, sizeof big);
    check(n == 65536, "a 100000-byte write puts 65536 in an empty pipe");
    errno = 0;
    check(write(p[1], "y", 1) == -1 && errno == EAGAIN, "then a full pipe is EAGAIN");

    // Room for 100: a 200-byte write is EAGAIN, not 100 of it.
    char drain[4096];
    for (long left = 100; left > 0;) left -= read(p[0], drain, left);
    errno = 0;
    n = write(p[1], big, 200);
    check(n == -1 && errno == EAGAIN, "200 bytes with room for 100: EAGAIN, nothing written");
    // Blocking, it waits for room for all 200 (until the alarm), rather
    // than writing 100 and then waiting.
    fcntl(p[1], F_SETFL, 0);
    arm_alarm(1000);
    errno = 0;
    n = write(p[1], big, 200);
    disarm_alarm();
    int left = -1;
    ioctl(p[0], FIONREAD, &left);
    int saved_errno = errno;
    check(n == -1 && saved_errno == EINTR && left == 65536 - 100, "blocking, 200 bytes with room for 100: waits, writes none");
    if (n != -1 || saved_errno != EINTR) printf("ttytest:   (write gave %ld, errno %d, %d left)\n", n, saved_errno, left);
    close(p[0]);
    close(p[1]);

    // Writing 8 KiB into a pipe nobody's reading yet doesn't wait.
    pipe(p);
    arm_alarm(1500);
    n = write(p[1], big, 8192);
    disarm_alarm();
    check(n == 8192, "8 KiB into an unread pipe without waiting");
    close(p[0]);
    close(p[1]);

    // Two writers, records of up to PIPE_BUF bytes: none split.
    pipe(p);
    pid_t a = fork();
    if (a == 0) write_records(p[1], 'A');
    pid_t b = fork();
    if (b == 0) write_records(p[1], 'B');
    close(p[1]);
    sleep_ms(200); // let them fill it, so their writes have to wait
    static char all[2 * RECORDS * RECORD + 1];
    long got = 0;
    for (;;) {
        long r = read(p[0], all + got, sizeof all - 1 - got);
        if (r <= 0) break;
        got += r;
        if (got % 7 == 0) sleep_ms(1);
    }
    close(p[0]);
    int status_a, status_b;
    waitpid(a, &status_a, 0);
    waitpid(b, &status_b, 0);
    int whole = got == 2 * RECORDS * RECORD;
    for (long i = 0; whole && i < got; i += RECORD) {
        char tag = all[i];
        for (long j = 0; j < RECORD - 1; j++) {
            if (all[i + j] != tag) {
                whole = 0;
                break;
            }
        }
        if (all[i + RECORD - 1] != '\n') whole = 0;
    }
    check(whole && status_a == 0 && status_b == 0, "two writers' 1000-byte records arrive whole");
}

// ---- poll ----

static short poll_one(int fd, short events) {
    struct pollfd pfd = {fd, events, 0};
    int n = poll(&pfd, 1, 0);
    return n < 0 ? -1 : pfd.revents;
}

// writev to something that fills up partway.
static void test_writev(void) {
    static char big[200000];
    int ends[2];
    pipe(ends);
    fcntl(ends[1], F_SETFL, O_NONBLOCK);
    struct iovec two[2] = {{big, 10000}, {big, 100000}};
    ssize_t first = writev(ends[1], two, 2);
    // Linux fills it to the last byte; Velora may leave less than 4096.
    check(first > 65536 - 4096 && first <= 65536, "writev that fills a pipe says how much went in");
    check(writev(ends[1], two, 2) == -1 && errno == EAGAIN, "...and EAGAIN when nothing did");
    read(ends[0], big, 4096);
    // Room for 4096 now: a small one goes whole or not at all.
    two[0].iov_len = 3000, two[1].iov_len = 1000;
    check(writev(ends[1], two, 2) == 4000, "a small writev goes in whole");
    check(writev(ends[1], two, 2) == -1 && errno == EAGAIN, "...or not at all");
    int waiting = 0;
    ioctl(ends[0], FIONREAD, &waiting);
    check(waiting == first - 4096 + 4000, "...leaving nothing behind");
    close(ends[0]);
    signal(SIGPIPE, SIG_IGN);
    check(writev(ends[1], two, 2) == -1 && errno == EPIPE, "writev to a pipe nobody reads: EPIPE");
    signal(SIGPIPE, SIG_DFL);
    close(ends[1]);

    int master = posix_openpt(O_RDWR | O_NOCTTY);
    grantpt(master), unlockpt(master);
    int slave = open(ptsname(master), O_RDWR | O_NOCTTY | O_NONBLOCK);
    two[0].iov_len = 10, two[1].iov_len = 100000;
    first = writev(slave, two, 2);
    check(first > 10 && first < 100010, "writev that fills a terminal says how much went in");
    int calls = 1;
    while (calls < 1000 && writev(slave, two, 2) > 0) calls++;
    check(calls < 1000, "...and comes to an end");
    close(slave), close(master);

    check(writev(1, (struct iovec *)8, 1) == -1 && errno == EFAULT, "writev with a bad list: EFAULT");
    check(writev(99, two, 2) == -1 && errno == EBADF, "writev to nothing: EBADF");
}

static void test_poll(void) {
    int p[2];
    pipe(p);
    close(p[1]);
    check(poll_one(p[0], POLLIN) == POLLHUP, "empty read end, writers gone: POLLHUP only");
    check(poll_one(p[0], 0) == POLLHUP, "POLLHUP even when not asked for");
    close(p[0]);

    pipe(p);
    write(p[1], "abc", 3);
    close(p[1]);
    check(poll_one(p[0], POLLIN) == (POLLIN | POLLHUP), "data left, writers gone: POLLIN|POLLHUP");
    close(p[0]);

    pipe(p);
    close(p[0]);
    check(poll_one(p[1], POLLOUT) == (POLLOUT | POLLERR), "write end, readers gone: POLLOUT|POLLERR");
    close(p[1]);

    pipe(p);
    write(p[1], "abc", 3);
    check(poll_one(p[0], POLLRDNORM) == POLLRDNORM, "POLLRDNORM asked for, given");
    check(poll_one(p[1], POLLWRNORM) == POLLWRNORM, "POLLWRNORM asked for, given");

    // More entries than descriptors can be open: repeats and -1s.
    enum { COUNT = 300 };
    static struct pollfd many[COUNT];
    for (int i = 0; i < COUNT; i++) {
        many[i].fd = i % 3 == 0 ? p[0] : -1;
        many[i].events = POLLIN;
        many[i].revents = 0x7777;
    }
    int n = poll(many, COUNT, 0);
    int right = 1;
    for (int i = 0; i < COUNT; i++) {
        short want = i % 3 == 0 ? POLLIN : 0;
        if (many[i].revents != want) right = 0;
    }
    check(n == COUNT / 3 && right, "poll with 300 entries");
    close(p[0]);
    close(p[1]);
}

// ---- ioctls on any descriptor ----

static void test_ioctl(void) {
    int p[2];
    pipe(p);
    int on = 1;
    check(ioctl(p[0], FIONBIO, &on) == 0, "FIONBIO on a pipe");
    check(fcntl(p[0], F_GETFL) & O_NONBLOCK, "FIONBIO sets O_NONBLOCK");
    char c;
    arm_alarm(1500);
    errno = 0;
    long r = read(p[0], &c, 1);
    disarm_alarm();
    check(r == -1 && errno == EAGAIN, "then an empty pipe's read is EAGAIN");
    int off = 0;
    ioctl(p[0], FIONBIO, &off);
    check(!(fcntl(p[0], F_GETFL) & O_NONBLOCK), "FIONBIO 0 clears it");

    write(p[1], "0123456789", 10);
    int ready = -1;
    check(ioctl(p[0], FIONREAD, &ready) == 0 && ready == 10, "FIONREAD on a pipe's read end");
    ready = -1;
    check(ioctl(p[1], FIONREAD, &ready) == 0 && ready == 10, "FIONREAD on its write end");

    int f = open("/ttytest.tmp", O_RDWR | O_CREAT | O_TRUNC, 0644);
    write(f, "hello, world", 12);
    lseek(f, 5, SEEK_SET);
    ready = -1;
    check(ioctl(f, FIONREAD, &ready) == 0 && ready == 7, "FIONREAD on a file: what's left");
    close(f);
    unlink("/ttytest.tmp");

    check(ioctl(p[0], FIOCLEX) == 0 && fcntl(p[0], F_GETFD) == FD_CLOEXEC, "FIOCLEX");
    check(ioctl(p[0], FIONCLEX) == 0 && fcntl(p[0], F_GETFD) == 0, "FIONCLEX");
    errno = 0;
    struct termios t;
    check(ioctl(p[0], TCGETS, &t) == -1 && errno == ENOTTY, "a terminal ioctl on a pipe is still ENOTTY");
    close(p[0]);
    close(p[1]);
}

// ---- dup3 ----

static void test_dup3(void) {
    int p[2];
    pipe(p);
    errno = 0;
    check(dup3(p[0], 20, O_NONBLOCK) == -1 && errno == EINVAL, "dup3 with O_NONBLOCK: EINVAL");
    errno = 0;
    check(dup3(p[0], 20, 0x40000000) == -1 && errno == EINVAL, "dup3 with an unknown flag: EINVAL");
    check(fcntl(20, F_GETFD) == -1, "and nothing was installed");
    check(dup3(p[0], 20, O_CLOEXEC) == 20 && fcntl(20, F_GETFD) == FD_CLOEXEC, "dup3 with O_CLOEXEC");
    errno = 0;
    check(dup3(20, 20, 0) == -1 && errno == EINVAL, "dup3 onto itself: EINVAL");
    close(20);
    close(p[0]);
    close(p[1]);
}

// ---- the terminal ----

static void test_tty(void) {
    if (!isatty(0) || tcgetpgrp(0) != getpgrp()) {
        printf("ttytest: (not the foreground of a terminal: tty part skipped)\n");
        return;
    }
    errno = 0;
    check(tcsetpgrp(0, -1) == -1 && errno == EINVAL, "tcsetpgrp to a negative group: EINVAL");
    errno = 0;
    check(tcsetpgrp(0, 999999) == -1 && errno == ESRCH, "tcsetpgrp to a group that doesn't exist: ESRCH");
    check(tcgetpgrp(0) == getpgrp(), "and the foreground group is unchanged");
    check(tcsetpgrp(0, getpgrp()) == 0, "tcsetpgrp to its own group");

    // A child in a session of its own: the terminal isn't its (ENOTTY),
    // and its group, in another session, isn't ours to give it (EPERM).
    int ready[2], done[2];
    pipe(ready);
    pipe(done);
    pid_t child = fork();
    if (child == 0) {
        int result = 0;
        if (setsid() < 0) _exit(10);
        errno = 0;
        if (tcsetpgrp(0, getpgrp()) == -1 && errno == ENOTTY) result |= 1;
        write(ready[1], &result, sizeof result);
        char c;
        read(done[0], &c, 1);
        _exit(0);
    }
    int result = -1;
    read(ready[0], &result, sizeof result);
    check(result == 1, "tcsetpgrp from another session: ENOTTY");
    errno = 0;
    check(tcsetpgrp(0, child) == -1 && errno == EPERM, "tcsetpgrp to a group in another session: EPERM");
    write(done[1], "x", 1);
    waitpid(child, NULL, 0);

    // TIOCSCTTY by a process that isn't a session leader.
    child = fork();
    if (child == 0) {
        errno = 0;
        _exit(ioctl(0, TIOCSCTTY, 0) == -1 && errno == EPERM ? 0 : 1);
    }
    int status;
    waitpid(child, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "TIOCSCTTY from a non-leader: EPERM");

    int pending = -1;
    tcflush(0, TCIFLUSH);
    check(ioctl(0, FIONREAD, &pending) == 0 && pending == 0, "FIONREAD on the terminal: nothing typed");

    // Raw reads with VMIN and VTIME, nothing typed.
    struct termios saved, raw;
    tcgetattr(0, &saved);
    raw = saved;
    raw.c_lflag &= ~(ICANON | ECHO);
    raw.c_cc[VMIN] = 0;
    raw.c_cc[VTIME] = 3;
    tcsetattr(0, TCSANOW, &raw);
    char buf[16];
    long start = now_ms();
    long n = read(0, buf, sizeof buf);
    long took = now_ms() - start;
    int saved_errno;
    check(n == 0 && took >= 250 && took < 1500, "VMIN 0, VTIME 3: 0 after about 300 ms");
    printf("ttytest:   (took %ld ms)\n", took);

    raw.c_cc[VTIME] = 0;
    tcsetattr(0, TCSANOW, &raw);
    start = now_ms();
    n = read(0, buf, sizeof buf);
    took = now_ms() - start;
    check(n == 0 && took < 100, "VMIN 0, VTIME 0: 0 at once");

    raw.c_cc[VMIN] = 1;
    raw.c_cc[VTIME] = 2;
    tcsetattr(0, TCSANOW, &raw);
    arm_alarm(1000);
    start = now_ms();
    errno = 0;
    n = read(0, buf, sizeof buf);
    took = now_ms() - start;
    disarm_alarm();
    saved_errno = errno;
    check(n == -1 && saved_errno == EINTR && took >= 800, "VMIN 1, VTIME 2: waits for the first byte");
    if (n != -1 || saved_errno != EINTR) printf("ttytest:   (read gave %ld, errno %d, after %ld ms)\n", n, saved_errno, took);

    int flags = fcntl(0, F_GETFL);
    fcntl(0, F_SETFL, flags | O_NONBLOCK);
    errno = 0;
    n = read(0, buf, sizeof buf);
    check(n == -1 && errno == EAGAIN, "VMIN 1, O_NONBLOCK, nothing typed: EAGAIN");
    tcsetattr(0, TCSANOW, &saved);
    errno = 0;
    n = read(0, buf, sizeof buf);
    check(n == -1 && errno == EAGAIN, "canonical, O_NONBLOCK, nothing typed: EAGAIN");
    fcntl(0, F_SETFL, flags);
}

int main(int argc, char **argv) {
    const char *only = argc > 1 ? argv[1] : NULL;
    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {
        {"pipe", test_pipe}, {"writev", test_writev}, {"poll", test_poll}, {"ioctl", test_ioctl}, {"dup3", test_dup3}, {"tty", test_tty},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        if (!only || strcmp(only, parts[i].name) == 0) parts[i].run();
    }
    if (failures) {
        printf("ttytest: %d FAILED\n", failures);
        return 1;
    }
    printf("ttytest: OK\n");
    return 0;
}
