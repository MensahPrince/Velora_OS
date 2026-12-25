// timertest: timers that are descriptors (timerfd), checked against what
// Linux does: making them, setting and asking them, reading how often they
// were due, repeating ones, absolute times, waiting for them with read, poll,
// select and epoll (level- and edge-triggered, one inside another), many at
// once, setting one while another thread or process waits for it, and signals.
// Prints one line per check and "timertest: OK" if every one passed;
// `timertest NAME` runs one part (make, set, read, wait, share).
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("timertest: %-60s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static long err(long result) { return result < 0 ? -errno : result; }

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000};
    while (nanosleep(&t, &t) < 0) {}
}

static struct itimerspec spec(long value_ms, long interval_ms) {
    struct itimerspec s = {{interval_ms / 1000, interval_ms % 1000 * 1000000}, {value_ms / 1000, value_ms % 1000 * 1000000}};
    return s;
}

static int set(int fd, long value_ms, long interval_ms) {
    struct itimerspec s = spec(value_ms, interval_ms);
    return timerfd_settime(fd, 0, &s, NULL);
}

static int new_timer(int flags) { return timerfd_create(CLOCK_MONOTONIC, flags); }

// How often it was due, or -errno.
static long times(int fd) {
    uint64_t count = 0;
    long n = read(fd, &count, sizeof count);
    return n == 8 ? (long)count : n < 0 ? -errno : -1000;
}

static int ready(int fd, int ms) {
    struct pollfd p = {fd, POLLIN | POLLOUT, 0};
    return poll(&p, 1, ms) == 1 ? p.revents : 0;
}

// Took about so long: never less, and not much more (the PC may be busy).
static int about(long start, long ms) {
    long took = now_ms() - start;
    if (took < ms - 1 || took > ms + 400) printf("timertest: took %ld ms, not %ld\n", took, ms);
    return took >= ms - 1 && took <= ms + 400;
}

static void test_make(void) {
    int clocks[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME};
    int good = 1;
    for (int i = 0; i < 3; i++) {
        int fd = timerfd_create(clocks[i], 0);
        good &= fd >= 0;
        close(fd);
    }
    check(good, "wall clock, since start, and since boot");
    check(err(timerfd_create(CLOCK_PROCESS_CPUTIME_ID, 0)) == -EINVAL, "the processor's time: EINVAL");
    check(err(timerfd_create(CLOCK_MONOTONIC_COARSE, 0)) == -EINVAL, "a coarse clock: EINVAL");
    check(err(timerfd_create(77, 0)) == -EINVAL, "no such clock: EINVAL");
    check(err(timerfd_create(CLOCK_MONOTONIC, 1)) == -EINVAL, "an unknown flag: EINVAL");
    int fd = new_timer(TFD_CLOEXEC | TFD_NONBLOCK);
    check(fcntl(fd, F_GETFD) == FD_CLOEXEC, "TFD_CLOEXEC");
    check((fcntl(fd, F_GETFL) & (O_NONBLOCK | O_ACCMODE)) == (O_NONBLOCK | O_RDWR), "TFD_NONBLOCK, and open for both");
    check(times(fd) == -EAGAIN, "not set: nothing to read");
    check(ready(fd, 0) == 0, "nor ready");
    char name[64], path[64];
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    long n = readlink(path, name, sizeof name - 1);
    name[n < 0 ? 0 : n] = 0;
    check(strcmp(name, "anon_inode:[timerfd]") == 0, "its name in /proc");
    check(err(write(fd, "12345678", 8)) == -EINVAL, "can't be written: EINVAL");
    char small[7];
    check(err(read(fd, small, 7)) == -EINVAL, "fewer than 8 bytes: EINVAL");
    close(fd);
}

static void test_set(void) {
    int fd = new_timer(TFD_NONBLOCK);
    struct itimerspec s = spec(5000, 700), old, got;
    memset(&old, 9, sizeof old);
    check(timerfd_settime(fd, 0, &s, &old) == 0, "set it");
    check(!old.it_value.tv_sec && !old.it_value.tv_nsec && !old.it_interval.tv_sec && !old.it_interval.tv_nsec, "it wasn't before");
    check(timerfd_gettime(fd, &got) == 0 && got.it_value.tv_sec == 4 && got.it_value.tv_nsec > 0 && got.it_interval.tv_nsec == 700000000, "how long is left");
    s = spec(0, 300);
    check(timerfd_settime(fd, 0, &s, &old) == 0 && old.it_value.tv_sec == 4 && old.it_interval.tv_nsec == 700000000, "0 ends it, and gives what was left");
    check(timerfd_gettime(fd, &got) == 0 && !got.it_value.tv_sec && !got.it_value.tv_nsec && got.it_interval.tv_nsec == 300000000, "ended: 0 left, with its interval");
    check(ready(fd, 0) == 0, "and never ready");

    s = spec(10, 0);
    s.it_value.tv_nsec = 1000000000;
    check(err(timerfd_settime(fd, 0, &s, NULL)) == -EINVAL, "a whole second of nanoseconds: EINVAL");
    s.it_value.tv_nsec = -1;
    check(err(timerfd_settime(fd, 0, &s, NULL)) == -EINVAL, "less than none: EINVAL");
    s = spec(10, 0);
    s.it_interval.tv_sec = -1;
    check(err(timerfd_settime(fd, 0, &s, NULL)) == -EINVAL, "an interval below 0: EINVAL");
    s = spec(10, 0);
    check(err(timerfd_settime(fd, 4, &s, NULL)) == -EINVAL, "an unknown flag: EINVAL");
    check(err(timerfd_settime(fd, 0, (void *)8, NULL)) == -EFAULT, "a bad address: EFAULT");
    check(err(timerfd_settime(fd, 0, &s, (void *)8)) == -EFAULT, "a bad one for the old: EFAULT");
    check(ready(fd, 1000) == POLLIN, "but it's set by then");
    check(err(timerfd_gettime(fd, (void *)8)) == -EFAULT, "asking, a bad address: EFAULT");
    check(err(timerfd_settime(999, 0, &s, NULL)) == -EBADF, "not open: EBADF");
    check(err(timerfd_gettime(999, &got)) == -EBADF, "asking what isn't open: EBADF");
    int pipes[2];
    pipe(pipes);
    check(err(timerfd_settime(pipes[0], 0, &s, NULL)) == -EINVAL, "a pipe: EINVAL");
    check(err(timerfd_gettime(pipes[0], &got)) == -EINVAL, "asking a pipe: EINVAL");
    close(pipes[0]);
    close(pipes[1]);

    s = spec(0, 0);
    s.it_value.tv_sec = INT64_MAX;
    s.it_interval.tv_sec = INT64_MAX;
    check(timerfd_settime(fd, 0, &s, NULL) == 0 && ready(fd, 20) == 0, "in 292 billion years: not yet");
    check(timerfd_settime(fd, TFD_TIMER_ABSTIME, &s, NULL) == 0 && ready(fd, 20) == 0, "nor at that time");
    close(fd);
}

static void test_read(void) {
    int fd = new_timer(0), quick = new_timer(TFD_NONBLOCK);
    long start = now_ms();
    set(fd, 60, 0);
    check(times(fd) == 1 && about(start, 60), "a read waits until it's due: once");
    struct itimerspec got;
    check(timerfd_gettime(fd, &got) == 0 && !got.it_value.tv_sec && !got.it_value.tv_nsec, "then nothing is left");
    set(quick, 20, 0);
    check(times(quick) == -EAGAIN, "without waiting: EAGAIN");
    sleep_ms(60);
    check(ready(quick, 0) == POLLIN && ready(quick, 0) == POLLIN, "due: ready, and stays so");
    check(times(quick) == 1 && times(quick) == -EAGAIN, "read once, then no more");

    set(quick, 20, 20);
    sleep_ms(210);
    long n = times(quick);
    check(n >= 10 && n <= 40, "every 20 ms for 210: all of them counted");
    check(times(quick) <= 1, "and from there again");
    start = now_ms();
    set(fd, 30, 30);
    n = 0;
    for (int i = 0; i < 5; i++) n += times(fd);
    check(n >= 5 && about(start, n * 30), "five reads, 30 ms apart");
    sleep_ms(100);
    timerfd_gettime(fd, &got);
    check(!got.it_value.tv_sec && got.it_value.tv_nsec > 0 && got.it_value.tv_nsec <= 30000000, "asked when it's late: the time to the next one");
    check(times(fd) >= 3, "which forgets none");
    sleep_ms(50);
    set(fd, 5000, 0);
    check(ready(fd, 0) == 0, "set again: what was before doesn't count");

    struct timespec t;
    struct itimerspec s = {{0, 0}, {0, 0}};
    clock_gettime(CLOCK_MONOTONIC, &t);
    s.it_value = t;
    s.it_value.tv_nsec += 50000000;
    if (s.it_value.tv_nsec >= 1000000000) s.it_value.tv_nsec -= 1000000000, s.it_value.tv_sec++;
    start = now_ms();
    timerfd_settime(fd, TFD_TIMER_ABSTIME, &s, NULL);
    check(times(fd) == 1 && about(start, 49), "at a time, since start");
    int wall = timerfd_create(CLOCK_REALTIME, 0);
    clock_gettime(CLOCK_REALTIME, &s.it_value);
    s.it_value.tv_nsec += 50000000;
    if (s.it_value.tv_nsec >= 1000000000) s.it_value.tv_nsec -= 1000000000, s.it_value.tv_sec++;
    start = now_ms();
    check(timerfd_settime(wall, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &s, NULL) == 0 && times(wall) == 1 && about(start, 49), "at a time of the wall clock");
    s.it_value.tv_sec = 1;
    check(timerfd_settime(wall, TFD_TIMER_ABSTIME, &s, NULL) == 0 && times(wall) == 1, "long ago: at once");
    s.it_value = t;
    s.it_value.tv_sec -= s.it_value.tv_sec > 2 ? 2 : 0;
    s.it_interval.tv_nsec = 100000000;
    timerfd_settime(fd, TFD_TIMER_ABSTIME, &s, NULL);
    n = times(fd);
    check(t.tv_sec <= 2 || (n >= 20 && n < 60), "2 seconds ago, every 100 ms: all of those");
    close(fd);
    close(quick);
    close(wall);
}

static void on_signal(int number) { (void)number; }

static int epoll_one(int ep, int ms) {
    struct epoll_event e;
    int n = epoll_wait(ep, &e, 1, ms);
    return n == 1 ? (int)e.events : n;
}

static void test_wait(void) {
    int fd = new_timer(TFD_NONBLOCK), never = new_timer(0);
    long start = now_ms();
    set(fd, 50, 0);
    check(ready(fd, -1) == POLLIN && about(start, 50), "poll without an end");
    times(fd);
    set(fd, 300, 0);
    start = now_ms();
    check(ready(fd, 40) == 0 && about(start, 40), "poll's own end comes first");
    start = now_ms();
    set(fd, 50, 0);
    fd_set set_of;
    FD_ZERO(&set_of);
    FD_SET(fd, &set_of);
    check(select(fd + 1, &set_of, NULL, NULL, NULL) == 1 && about(start, 50), "select");
    struct pollfd two[2] = {{never, POLLIN, 0}, {fd, POLLIN, 0}};
    times(fd);
    set(never, 5000, 0);
    start = now_ms();
    set(fd, 50, 0);
    check(poll(two, 2, 3000) == 1 && !two[0].revents && about(start, 50), "the first of two");

    int ep = epoll_create1(0), outer = epoll_create1(0);
    struct epoll_event e = {.events = EPOLLIN};
    times(fd);
    epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e);
    epoll_ctl(outer, EPOLL_CTL_ADD, ep, &e);
    start = now_ms();
    set(fd, 50, 0);
    check(epoll_one(ep, -1) == EPOLLIN && about(start, 50), "epoll");
    check(epoll_one(ep, 0) == EPOLLIN, "again, until it's read");
    times(fd);
    check(epoll_one(ep, 0) == 0, "then no more");
    start = now_ms();
    set(fd, 50, 0);
    check(epoll_one(outer, 3000) == EPOLLIN && about(start, 50), "through another epoll");
    times(fd);
    start = now_ms();
    set(fd, 50, 0);
    struct pollfd p = {outer, POLLIN, 0};
    check(poll(&p, 1, 3000) == 1 && about(start, 50), "poll on that one");

    e.events = EPOLLIN | EPOLLET;
    epoll_ctl(ep, EPOLL_CTL_MOD, fd, &e);
    set(fd, 20, 20);
    check(epoll_one(ep, 1000) == EPOLLIN, "edge-triggered");
    start = now_ms();
    check(epoll_one(ep, 100) == 0 && about(start, 100), "not again before it's read, even if it repeats");
    check(times(fd) >= 4 && epoll_one(ep, 1000) == EPOLLIN, "read: again");
    close(ep);
    close(outer);

    // More than one wait keeps an eye on.
    int many[20];
    struct pollfd all[20];
    for (int i = 0; i < 20; i++) {
        many[i] = new_timer(0);
        set(many[i], i == 13 ? 60 : 4000 + i, 0);
        all[i] = (struct pollfd){many[i], POLLIN, 0};
    }
    start = now_ms();
    check(poll(all, 20, -1) == 1 && all[13].revents == POLLIN && about(start, 58), "one of twenty");
    for (int i = 0; i < 20; i++) close(many[i]);

    struct sigaction act = {.sa_handler = on_signal};
    sigaction(SIGALRM, &act, NULL);
    set(never, 5000, 0);
    start = now_ms();
    alarm(1);
    check(times(never) == -EINTR && about(start, 1000), "a signal ends a read: EINTR");
    act.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &act, NULL);
    set(never, 1300, 0);
    start = now_ms();
    alarm(1);
    check(times(never) == 1 && about(start, 1300), "or not, with SA_RESTART");
    close(fd);
    close(never);
}

static int shared;

static void *set_later(void *ms) {
    sleep_ms(50);
    set(shared, (long)ms, 0);
    return NULL;
}

static void test_share(void) {
    pthread_t thread;
    shared = new_timer(0);
    long start = now_ms();
    pthread_create(&thread, NULL, set_later, (void *)50L);
    check(times(shared) == 1 && about(start, 100), "set by another thread while one reads");
    pthread_join(thread, NULL);
    set(shared, 5000, 0);
    start = now_ms();
    pthread_create(&thread, NULL, set_later, (void *)50L);
    check(ready(shared, 4000) == POLLIN && about(start, 100), "set to an earlier time while one polls");
    pthread_join(thread, NULL);
    times(shared);
    set(shared, 300, 0);
    start = now_ms();
    pthread_create(&thread, NULL, set_later, (void *)500L);
    check(times(shared) == 1 && about(start, 550), "or to a later one");
    pthread_join(thread, NULL);

    // Two that wait for the same: one gets it, the other the next one.
    set(shared, 40, 40);
    int pipes[2];
    pipe(pipes);
    for (int i = 0; i < 2; i++) {
        if (fork() == 0) {
            long total = 0;
            for (int k = 0; k < 10; k++) total += times(shared);
            write(pipes[1], &total, sizeof total);
            _exit(0);
        }
    }
    start = now_ms();
    long one = 0, other = 0;
    read(pipes[0], &one, sizeof one);
    read(pipes[0], &other, sizeof other);
    check(one >= 10 && other >= 10 && (one + other) * 40 <= now_ms() - start + 80, "two processes share one: each time counts once");
    while (wait(NULL) > 0) {}
    close(shared);
    for (int i = 0; i < 300; i++) {
        int fd = new_timer(0);
        set(fd, 1, 1);
        close(fd);
    }
    check(1, "300 closed while they're running");
}

int main(int argc, char **argv) {
    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {{"make", test_make}, {"set", test_set}, {"read", test_read}, {"wait", test_wait}, {"share", test_share}};
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    if (failures) {
        printf("timertest: %d FAILED\n", failures);
        return 1;
    }
    printf("timertest: OK\n");
    return 0;
}
