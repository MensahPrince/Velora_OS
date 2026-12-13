// polltest: ppoll and pselect's signal mask, select, and clone with a new
// stack but no shared memory. Prints one line per check and
// "polltest: OK" if every one passed.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("polltest: %-52s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// Which signals the handler has seen, a bit each.
static volatile sig_atomic_t caught;
static void handler(int sig) { caught |= 1 << sig; }

static long ms_since(struct timespec *start) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (now.tv_sec - start->tv_sec) * 1000 + (now.tv_nsec - start->tv_nsec) / 1000000;
}

// Whether `sig` is blocked in the current mask.
static int blocked(int sig) {
    sigset_t now;
    sigprocmask(SIG_SETMASK, NULL, &now);
    return sigismember(&now, sig);
}

// A child that sends `sig` to its parent after `ms`, then exits.
static pid_t signal_later(int sig, int ms) {
    pid_t parent = getpid();
    pid_t pid = fork();
    if (pid == 0) {
        usleep(ms * 1000);
        kill(parent, sig);
        _exit(0);
    }
    return pid;
}

static void ppoll_mask(void) {
    struct sigaction sa = {0};
    sa.sa_handler = handler;
    sigaction(SIGCHLD, &sa, NULL);
    sigaction(SIGUSR1, &sa, NULL);
    sigset_t block, empty;
    sigemptyset(&block);
    sigaddset(&block, SIGCHLD);
    sigemptyset(&empty);
    sigprocmask(SIG_BLOCK, &block, NULL);

    // The classic pattern: SIGCHLD blocked, and only let through while
    // waiting. A child exiting meanwhile must end the wait.
    caught = 0;
    pid_t pid = fork();
    if (pid == 0) {
        usleep(50000);
        _exit(0);
    }
    struct timespec two = {2, 0}, start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    int r = ppoll(NULL, 0, &two, &empty);
    int e = errno;
    check(r == -1 && e == EINTR && (caught & 1 << SIGCHLD) && ms_since(&start) < 1500,
          "ppoll's mask lets a blocked SIGCHLD end the wait");
    check(blocked(SIGCHLD), "and SIGCHLD is blocked again afterwards");
    waitpid(pid, NULL, 0);

    // A signal the wait's mask blocks waits until ppoll returns, then
    // arrives under the old mask. (SIGCHLD too is blocked throughout: the
    // sending child's exit mustn't end the wait.) Raw, as musl's ppoll
    // passes the kernel a copy of the timeout, and the time left written
    // back is checked too.
    caught = 0;
    sigset_t usr1;
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    sigaddset(&usr1, SIGCHLD);
    pid = signal_later(SIGUSR1, 30);
    struct timespec short_wait = {0, 200000000};
    r = syscall(SYS_ppoll, NULL, 0, &short_wait, &usr1, 8);
    // Timed out rather than EINTR. (`caught` can't tell: the handler runs
    // as the syscall returns, before the next line.)
    check(r == 0, "a signal ppoll's mask blocks doesn't end it");
    check(caught & 1 << SIGUSR1, "and arrives once ppoll returns");
    check(short_wait.tv_sec == 0 && short_wait.tv_nsec == 0, "ppoll writes back the time left (none)");
    waitpid(pid, NULL, 0);

    // Ready at once: the old mask comes straight back.
    int p[2];
    pipe(p);
    write(p[1], "x", 1);
    struct pollfd fd = {p[0], POLLIN, 0};
    sigset_t all;
    sigfillset(&all);
    r = ppoll(&fd, 1, NULL, &all);
    check(r == 1 && fd.revents == POLLIN && !blocked(SIGUSR1), "ppoll ready at once restores the mask");
    close(p[0]);
    close(p[1]);

    long raw = syscall(SYS_ppoll, NULL, 0, &short_wait, &empty, 4);
    check(raw == -1 && errno == EINVAL, "ppoll with a 4-byte sigsetsize: EINVAL");

    // pselect has the same mask behaviour.
    caught = 0;
    pid = fork();
    if (pid == 0) {
        usleep(50000);
        _exit(0);
    }
    clock_gettime(CLOCK_MONOTONIC, &start);
    r = pselect(0, NULL, NULL, NULL, &two, &empty);
    e = errno;
    check(r == -1 && e == EINTR && (caught & 1 << SIGCHLD) && ms_since(&start) < 1500,
          "pselect's mask lets a blocked SIGCHLD end the wait");
    check(blocked(SIGCHLD), "and SIGCHLD is blocked again afterwards");
    waitpid(pid, NULL, 0);
    sigprocmask(SIG_UNBLOCK, &block, NULL);
    signal(SIGCHLD, SIG_DFL);
}

static void select_checks(void) {
    int p[2];
    pipe(p);
    fd_set r, w;
    struct timeval tv;

    FD_ZERO(&r);
    FD_SET(p[0], &r);
    // Raw where the timeout written back matters: musl's select passes
    // the kernel a copy.
    tv = (struct timeval){0, 100000};
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    int n = syscall(SYS_select, p[0] + 1, &r, NULL, NULL, &tv);
    long took = ms_since(&start);
    check(n == 0 && !FD_ISSET(p[0], &r) && took >= 90 && took < 1000, "select on an empty pipe times out");
    check(tv.tv_sec == 0 && tv.tv_usec == 0, "and writes back the time left (none)");

    write(p[1], "ab", 2);
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    tv = (struct timeval){5, 0};
    n = syscall(SYS_select, p[0] + 1, &r, NULL, NULL, &tv);
    check(n == 1 && FD_ISSET(p[0], &r), "select sees the pipe readable");
    check(tv.tv_sec == 4 || (tv.tv_sec == 5 && tv.tv_usec == 0), "and leaves almost all of a 5 s timeout");

    FD_ZERO(&r);
    FD_ZERO(&w);
    FD_SET(p[0], &r);
    FD_SET(p[1], &r);  // the write end is never readable
    FD_SET(p[1], &w);
    n = select(p[1] + 1, &r, &w, NULL, NULL);
    check(n == 2 && FD_ISSET(p[0], &r) && !FD_ISSET(p[1], &r) && FD_ISSET(p[1], &w),
          "readable and writable counted once per set");

    char buf[4];
    read(p[0], buf, sizeof buf);
    close(p[1]);
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    n = select(p[0] + 1, &r, NULL, NULL, NULL);
    check(n == 1 && FD_ISSET(p[0], &r), "a pipe with no writers is readable (EOF)");
    close(p[0]);

    FD_ZERO(&r);
    FD_SET(29, &r);
    tv = (struct timeval){0, 0};
    n = select(30, &r, NULL, NULL, &tv);
    check(n == -1 && errno == EBADF, "select on a closed descriptor: EBADF");
    n = syscall(SYS_select, -1, NULL, NULL, NULL, &tv);
    check(n == -1 && errno == EINVAL, "select with n < 0: EINVAL");
    tv = (struct timeval){-1, 0};
    n = select(0, NULL, NULL, NULL, &tv);
    check(n == -1 && errno == EINVAL, "select with a negative timeout: EINVAL");

    tv = (struct timeval){0, 50000};
    clock_gettime(CLOCK_MONOTONIC, &start);
    n = select(0, NULL, NULL, NULL, &tv);
    took = ms_since(&start);
    check(n == 0 && took >= 45 && took < 1000, "select with no descriptors sleeps");
}

static int child_main(void *arg) {
    int fd = *(int *)arg;
    write(fd, "clone", 5);
    return 42;
}

static void clone_stack(void) {
    int p[2];
    pipe(p);
    size_t size = 64 * 1024;
    char *stack = malloc(size);
    pid_t pid = clone(child_main, stack + size, SIGCHLD, &p[1]);
    int status = 0;
    int waited = pid > 0 && waitpid(pid, &status, 0) == pid;
    char buf[8] = {0};
    close(p[1]);
    read(p[0], buf, sizeof buf - 1);
    close(p[0]);
    free(stack);
    check(waited && WIFEXITED(status) && WEXITSTATUS(status) == 42 && strcmp(buf, "clone") == 0,
          "clone(fn, stack, SIGCHLD) runs fn on the new stack");
}

// With an argument, only that part: mask, select or clone.
int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"mask", ppoll_mask}, {"select", select_checks}, {"clone", clone_stack},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++)
        if (argc < 2 || strcmp(argv[1], parts[i].name) == 0) parts[i].run();
    puts(failures ? "polltest: FAILED" : "polltest: OK");
    return failures != 0;
}
