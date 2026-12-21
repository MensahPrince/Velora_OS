// fdtest: the descriptor table and its limit (RLIMIT_NOFILE), and CPU
// affinity, checked against what Linux does: getrlimit/setrlimit/prlimit's
// rules, EMFILE at the soft limit for everything that makes a descriptor,
// dup2/dup3/F_DUPFD past it, poll's nfds limit, a thousand descriptors at
// once, the table shared by threads and copied by fork and kept by
// execve, and sched_getaffinity/sched_setaffinity. Prints one line per
// check and "fdtest: OK" if every one passed; `fdtest NAME` runs one part
// (limits, emfile, many, share, affinity). Expects to start with Linux's
// default limit, 1024 soft and 4096 hard (on a Linux machine whose limits
// were raised, run it under `prlimit --nofile=1024:4096`). Run it by its
// full path (/fdtest), which the execve check runs again.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;
static const char *self;

static void check(int ok, const char *what) {
    printf("fdtest: %-62s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// The result of a call that should fail: -errno, or what it returned.
static long err(long result) { return result < 0 ? -errno : result; }

// The limit as the raw syscalls see it, past the C library.
static long get_limit(int resource, struct rlimit *out) { return err(syscall(SYS_prlimit64, 0, resource, NULL, out)); }

static long set_limit(int resource, unsigned long soft, unsigned long hard) {
    struct rlimit limit = {soft, hard};
    return err(syscall(SYS_setrlimit, resource, &limit));
}

static unsigned long soft_limit(void) {
    struct rlimit limit;
    get_limit(RLIMIT_NOFILE, &limit);
    return limit.rlim_cur;
}

// Close every descriptor from `from` up (below 1024).
static void close_from(int from) {
    for (int fd = from; fd < 1024; fd++) close(fd);
}

// Run `fn` in a child and give back its exit status (0 for success).
static int in_child(int (*fn)(void)) {
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) _exit(fn());
    int status;
    waitpid(pid, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 100 + WTERMSIG(status);
}

static int lowered(void) {
    if (set_limit(RLIMIT_NOFILE, 50, 60) != 0) return 1;
    if (set_limit(RLIMIT_NOFILE, 70, 60) != -EINVAL) return 2;
    if (set_limit(RLIMIT_NOFILE, 60, 60) != 0) return 3;
    if (dup2(0, 59) != 59) return 4;
    if (err(dup2(0, 60)) != -EBADF) return 5;
    return 0;
}

static int inherited(void) { return soft_limit() == 200 ? 0 : 1; }

static int child(void) {
    if (write(1000, "c", 1) != 1) return 1;
    if (fcntl(900, F_GETFD) != 0) return 2;
    return 0;
}


static void test_limits(void) {
    struct rlimit limit;
    check(get_limit(RLIMIT_NOFILE, &limit) == 0 && limit.rlim_cur == 1024 && limit.rlim_max == 4096,
          "RLIMIT_NOFILE starts at 1024, hard 4096");
    check(err(syscall(SYS_getrlimit, RLIMIT_NOFILE, &limit)) == 0 && limit.rlim_cur == 1024,
          "getrlimit gives the same");
    check(sysconf(_SC_OPEN_MAX) == 1024, "sysconf(_SC_OPEN_MAX) is the soft limit");
    check(get_limit(16, &limit) == -EINVAL, "prlimit of resource 16: EINVAL");
    check(err(syscall(SYS_getrlimit, 16, &limit)) == -EINVAL, "getrlimit of resource 16: EINVAL");
    check(set_limit(16, 1, 1) == -EINVAL, "setrlimit of resource 16: EINVAL");
    check(set_limit(RLIMIT_NOFILE, 2000, 1000) == -EINVAL, "soft above hard: EINVAL");
    check(set_limit(RLIMIT_NOFILE, 1024, 1048577) == -EPERM, "hard past nr_open: EPERM");
    check(err(syscall(SYS_getrlimit, RLIMIT_NOFILE, (void *)8)) == -EFAULT, "getrlimit to a bad pointer: EFAULT");
    check(err(syscall(SYS_setrlimit, RLIMIT_NOFILE, (void *)8)) == -EFAULT, "setrlimit from a bad pointer: EFAULT");
    check(soft_limit() == 1024, "failed calls changed nothing");

    check(set_limit(RLIMIT_NOFILE, 100, 4096) == 0 && soft_limit() == 100, "soft limit lowered to 100");
    check(sysconf(_SC_OPEN_MAX) == 100, "sysconf follows it");
    struct rlimit old = {0, 0}, new = {200, 4096};
    check(err(syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &new, &old)) == 0 && old.rlim_cur == 100 && soft_limit() == 200,
          "prlimit sets one and gives back the old");
    check(err(syscall(SYS_prlimit64, getpid(), RLIMIT_NOFILE, NULL, &old)) == 0 && old.rlim_cur == 200,
          "prlimit by its own pid");
    check(err(syscall(SYS_prlimit64, 999999, RLIMIT_NOFILE, NULL, &old)) == -ESRCH, "prlimit of no such pid: ESRCH");

    // Lowering the hard limit can't be undone without privilege, so it's
    // done in a child (`lowered`).
    check(in_child(lowered) == 0, "a child lowers its hard limit, and is held to it");
    check(soft_limit() == 200, "the parent's limit is its own");

    // The limit is inherited, and kept across execve.
    check(in_child(inherited) == 0, "fork keeps the limit");
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        execl(self, self, "exec-limit", (char *)NULL);
        _exit(99);
    }
    int status;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "execve keeps the limit");
    set_limit(RLIMIT_NOFILE, 1024, 4096);
}

static void test_emfile(void) {
    set_limit(RLIMIT_NOFILE, 64, 4096);
    int highest = -1, count = 0;
    for (;;) {
        int fd = dup(0);
        if (fd < 0) break;
        highest = fd;
        count++;
    }
    check(highest == 63, "dup fills the table up to the soft limit");
    check(err(dup(0)) == -EMFILE, "dup past it: EMFILE");
    check(err(open("/", O_RDONLY)) == -EMFILE, "open: EMFILE");
    int pipes[2];
    check(err(pipe(pipes)) == -EMFILE, "pipe: EMFILE");
    check(err(socket(AF_UNIX, SOCK_STREAM, 0)) == -EMFILE, "socket: EMFILE");
    check(err(socketpair(AF_UNIX, SOCK_STREAM, 0, pipes)) == -EMFILE, "socketpair: EMFILE");
    check(err(epoll_create1(0)) == -EMFILE, "epoll_create1: EMFILE");
    check(err(eventfd(0, 0)) == -EMFILE, "eventfd: EMFILE");
    check(err(fcntl(0, F_DUPFD, 10)) == -EMFILE, "F_DUPFD with every slot taken: EMFILE");

    close(40);
    check(dup(0) == 40, "a closed slot is reused");
    close(40);
    close(41);
    check(pipe(pipes) == 0 && pipes[0] == 40 && pipes[1] == 41, "pipe takes the two lowest");
    check(err(dup2(0, 64)) == -EBADF, "dup2 to the limit: EBADF");
    check(err(dup3(0, 64, 0)) == -EBADF, "dup3 to the limit: EBADF");
    check(err(dup2(0, 63)) == 63, "dup2 to just below it");
    check(err(fcntl(0, F_DUPFD, 64)) == -EINVAL, "F_DUPFD from the limit: EINVAL");
    check(err(fcntl(0, F_DUPFD_CLOEXEC, 1000)) == -EINVAL, "F_DUPFD_CLOEXEC past it: EINVAL");
    check(err(fcntl(0, F_DUPFD, -1)) == -EINVAL, "F_DUPFD from -1: EINVAL");

    // Lowering the limit below what's open leaves those open.
    check(set_limit(RLIMIT_NOFILE, 10, 4096) == 0, "soft limit lowered below what's open");
    check(write(63, "", 0) == 0 && fcntl(63, F_GETFD) == 0, "descriptors past it stay open");
    check(err(dup2(0, 63)) == -EBADF, "but dup2 can't reach them");
    close(5);
    check(dup(0) == 5, "a slot below it is still handed out");
    check(close(63) == 0, "and those past it close");

    // poll takes at most the soft limit's worth of entries.
    struct pollfd fds[11];
    for (int i = 0; i < 11; i++) fds[i] = (struct pollfd){.fd = -1};
    check(err(poll(fds, 10, 0)) == 0, "poll of 10 entries with the limit at 10");
    check(err(poll(fds, 11, 0)) == -EINVAL, "poll of 11: EINVAL");
    close_from(3);
    set_limit(RLIMIT_NOFILE, 1024, 4096);
}

static void test_many(void) {
    int pipes[2];
    pipe(pipes);
    int highest = -1;
    for (;;) {
        int fd = dup(pipes[0]);
        if (fd < 0) break;
        highest = fd;
    }
    check(highest == 1023, "a thousand descriptors at once, up to 1023");
    check(err(dup(0)) == -EMFILE, "the 1025th: EMFILE");
    for (int fd = 100; fd < 1024; fd++) close(fd);

    check(dup2(pipes[1], 1000) == 1000, "dup2 to 1000");
    check(write(1000, "x", 1) == 1, "a write through descriptor 1000");
    char c = 0;
    check(read(pipes[0], &c, 1) == 1 && c == 'x', "arrives in the pipe");

    // select and epoll see descriptors far up the table.
    check(dup2(pipes[0], 900) == 900 && write(pipes[1], "y", 1) == 1, "the pipe's read end at 900");
    fd_set set;
    FD_ZERO(&set);
    FD_SET(900, &set);
    struct timeval zero = {0, 0};
    check(select(901, &set, NULL, NULL, &zero) == 1 && FD_ISSET(900, &set), "select sees 900 readable");
    for (int fd = 500; fd < 600; fd++) dup2(pipes[1], fd);
    fd_set writable;
    FD_ZERO(&writable);
    for (int fd = 500; fd < 600; fd++) FD_SET(fd, &writable);
    check(select(600, NULL, &writable, NULL, &zero) == 100, "select of 100 descriptors");
    int epoll = epoll_create1(0);
    struct epoll_event event = {.events = EPOLLIN, .data.u32 = 900};
    check(epoll_ctl(epoll, EPOLL_CTL_ADD, 900, &event) == 0, "epoll watches 900");
    struct epoll_event got;
    check(epoll_wait(epoll, &got, 1, 0) == 1 && got.data.u32 == 900, "and reports it");
    struct pollfd one = {.fd = 900, .events = POLLIN};
    check(poll(&one, 1, 0) == 1 && one.revents == POLLIN, "poll sees it too");
    check(read(900, &c, 1) == 1 && c == 'y', "a read through 900");

    int pair[2];
    check(dup2(0, 800) == 800 && dup2(0, 801) == 801, "descriptors 800 and 801 taken");
    for (int fd = 3; fd < 800; fd++)
        if (fd != pipes[0] && fd != pipes[1] && fd != epoll && (fd < 500 || fd >= 600)) dup2(0, fd);
    check(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0 && pair[0] >= 802, "a socketpair lands above them");
    check(write(pair[0], "z", 1) == 1 && read(pair[1], &c, 1) == 1 && c == 'z', "and works");

    // A child sees the same table, at the same numbers (`child`).
    check(in_child(child) == 0, "a fork child gets the whole table");
    check(read(pipes[0], &c, 1) == 1 && c == 'c', "its write through 1000 arrives");

    // execve keeps what isn't close-on-exec.
    dup2(pipes[1], 950);
    dup3(pipes[1], 951, O_CLOEXEC);
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        execl(self, self, "exec-fds", (char *)NULL);
        _exit(99);
    }
    int status;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "execve keeps 950 and closes 951 (O_CLOEXEC)");
    check(read(pipes[0], &c, 1) == 1 && c == 'e', "the new program wrote through 950");
    close_from(3);
}

static void *opener(void *arg) {
    int *fds = arg;
    fds[0] = dup2(1, 700);
    fds[1] = fcntl(1, F_DUPFD, 710);
    set_limit(RLIMIT_NOFILE, 900, 4096);
    return NULL;
}

static void *closer(void *arg) {
    (void)arg;
    close(700);
    return NULL;
}

static void *counter(void *arg) {
    (void)arg;
    // Dups from four threads at once all land in one table.
    for (int i = 0; i < 50; i++) dup(0);
    return NULL;
}

static void test_share(void) {
    int fds[2];
    pthread_t thread;
    pthread_create(&thread, NULL, opener, fds);
    pthread_join(thread, NULL);
    check(fds[0] == 700 && fcntl(700, F_GETFD) == 0, "a thread's dup2 to 700 is the process's");
    check(fds[1] == 710 && fcntl(710, F_GETFD) == 0, "and its F_DUPFD");
    check(soft_limit() == 900, "a thread's setrlimit is the process's");
    pthread_create(&thread, NULL, closer, NULL);
    pthread_join(thread, NULL);
    check(err(fcntl(700, F_GETFD)) == -EBADF, "a thread's close is the process's");

    close_from(3);
    pthread_t threads[4];
    for (int i = 0; i < 4; i++) pthread_create(&threads[i], NULL, counter, NULL);
    for (int i = 0; i < 4; i++) pthread_join(threads[i], NULL);
    int open_count = 0, highest = 0;
    for (int fd = 3; fd < 1024; fd++)
        if (fcntl(fd, F_GETFD) >= 0) {
            open_count++;
            highest = fd;
        }
    check(open_count == 200 && highest == 202, "200 dups from four threads, no slot taken twice");
    close_from(3);
    set_limit(RLIMIT_NOFILE, 1024, 4096);
}

// sched_getaffinity, raw: how many bytes it wrote, or -errno.
static long get_affinity(pid_t pid, unsigned len, void *mask) {
    return err(syscall(SYS_sched_getaffinity, pid, len, mask));
}

static long set_affinity(pid_t pid, unsigned len, const void *mask) {
    return err(syscall(SYS_sched_setaffinity, pid, len, mask));
}

static int bits(const unsigned char *mask, int len) {
    int count = 0;
    for (int i = 0; i < len; i++) count += __builtin_popcount(mask[i]);
    return count;
}

static pid_t thread_tid;

static void *tid_of(void *arg) {
    (void)arg;
    thread_tid = gettid();
    usleep(200 * 1000);
    return NULL;
}

static int pinned(void) {
    unsigned char m[8] = {0};
    return get_affinity(0, 8, m) == 8 && m[0] == 1 && bits(m, 8) == 1 ? 0 : 1;
}

static void test_affinity(void) {
    unsigned char mask[128];
    memset(mask, 0, sizeof mask);
    long size = get_affinity(0, sizeof mask, mask);
    check(size >= 8 && size <= 128 && size % 8 == 0, "sched_getaffinity gives the mask's size in bytes");
    int cpus = bits(mask, sizeof mask);
    check(cpus >= 1 && (mask[0] & 1), "the mask has CPU 0 and at least one CPU");
    check(sysconf(_SC_NPROCESSORS_ONLN) == cpus, "sysconf(_SC_NPROCESSORS_ONLN) counts it");
    cpu_set_t set;
    check(sched_getaffinity(0, sizeof set, &set) == 0 && CPU_COUNT(&set) == cpus, "the C library's sched_getaffinity agrees");

    unsigned char small[8] = {0};
    check(get_affinity(0, 8, small) == 8 && small[0] == mask[0], "a buffer of 8 bytes");
    check(get_affinity(0, 0, small) == -EINVAL, "a buffer of 0 bytes: EINVAL");
    check(get_affinity(0, 4, small) == -EINVAL, "4 bytes, not a multiple of 8: EINVAL");
    check(get_affinity(0, 12, mask) == -EINVAL, "12 bytes: EINVAL");
    check(get_affinity(0, 8, (void *)8) == -EFAULT, "a bad pointer: EFAULT");
    check(get_affinity(999999, 8, small) == -ESRCH, "no such pid: ESRCH");
    check(get_affinity(-1, 8, small) == -ESRCH, "pid -1: ESRCH");
    check(get_affinity(getpid(), 8, small) == 8, "its own pid");
    pthread_t thread;
    pthread_create(&thread, NULL, tid_of, NULL);
    usleep(50 * 1000);
    check(get_affinity(thread_tid, 8, small) == 8 && (small[0] & 1), "a thread's id");
    pthread_join(thread, NULL);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        usleep(200 * 1000);
        _exit(0);
    }
    check(get_affinity(child, 8, small) == 8, "a child's pid");
    waitpid(child, NULL, 0);

    unsigned char original[128];
    memcpy(original, mask, sizeof original);
    unsigned char only0[128] = {1};
    check(set_affinity(0, sizeof only0, only0) == 0, "sched_setaffinity to CPU 0 alone");
    memset(small, 0xff, sizeof small);
    check(get_affinity(0, 8, small) == 8 && small[0] == 1 && bits(small, 8) == 1, "then the mask is CPU 0 alone");
    check(in_child(pinned) == 0, "a fork child is pinned too");
    unsigned char four[4] = {1};
    check(set_affinity(0, 4, four) == 0, "a 4-byte mask is fine (the rest counts as 0)");
    unsigned char none[128] = {0};
    check(set_affinity(0, sizeof none, none) == -EINVAL, "an empty mask: EINVAL");
    unsigned char far[128] = {0};
    far[125] = 0x80; // CPU 1007
    check(set_affinity(0, sizeof far, far) == -EINVAL, "a mask of only CPUs there aren't: EINVAL");
    check(set_affinity(0, 8, (void *)8) == -EFAULT, "a bad pointer: EFAULT");
    check(set_affinity(999999, 8, only0) == -ESRCH, "no such pid: ESRCH");
    unsigned char extra[128] = {0};
    extra[0] = 1;
    extra[125] = 0x80;
    check(set_affinity(0, sizeof extra, extra) == 0, "CPUs that aren't there are ignored beside one that is");
    check(set_affinity(0, sizeof original, original) == 0, "the original mask back");
    memset(mask, 0, sizeof mask);
    check(get_affinity(0, sizeof mask, mask) == size && bits(mask, sizeof mask) == cpus, "and it reads back");
}

int main(int argc, char **argv) {
    self = argv[0];
    if (argc == 2 && strcmp(argv[1], "exec-limit") == 0) return soft_limit() == 200 ? 0 : 1;
    if (argc == 2 && strcmp(argv[1], "exec-fds") == 0) {
        if (write(950, "e", 1) != 1) return 1;
        if (fcntl(951, F_GETFD) != -1 || errno != EBADF) return 2;
        return 0;
    }
    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {
        {"limits", test_limits}, {"emfile", test_emfile}, {"many", test_many},
        {"share", test_share},   {"affinity", test_affinity},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    if (failures) {
        printf("fdtest: %d FAILED\n", failures);
        return 1;
    }
    printf("fdtest: OK\n");
    return 0;
}
