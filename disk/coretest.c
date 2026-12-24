// coretest: checks programs running on several of the processor's cores at
// once: threads kept to a core and moved between them, memory taken away,
// protected, shared and copied while other cores use it, futexes, signals,
// exits and the clock across cores, and that it's faster. Prints one line per
// check and "coretest: OK" if every one passed. `coretest NAME` runs one part.
// It passes on Linux too. With one core, what needs two is left out.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096
#define MOST 64

static int failures, cores;
static int core_number[MOST]; // the ones there are

static void check(int ok, const char *what) {
    printf("coretest: %-58s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

static void pin(int which) {
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(core_number[which % cores], &set);
    if (sched_setaffinity(0, sizeof set, &set)) { perror("sched_setaffinity"); exit(1); }
}

static void unpin(void) {
    cpu_set_t set;
    CPU_ZERO(&set);
    for (int i = 0; i < cores; i++) CPU_SET(core_number[i], &set);
    sched_setaffinity(0, sizeof set, &set);
}

// Neither may fail quietly: what follows counts on it.
static void new_thread(pthread_t *t, void *(*run)(void *), void *arg) {
    int error = pthread_create(t, 0, run, arg);
    if (error) { printf("coretest: can't start a thread: %s\n", strerror(error)); exit(2); }
}

static pid_t new_child(void) {
    pid_t child = fork();
    if (child < 0) { printf("coretest: can't start a process: %s\n", strerror(errno)); exit(2); }
    return child;
}

static void relax(void) { __builtin_ia32_pause(); }
static void spin_for(double seconds) { for (double end = now() + seconds; now() < end;) relax(); }

static void *page_of(char fill) {
    char *p = mmap(0, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) { perror("mmap"); exit(1); }
    memset(p, fill, PAGE);
    return p;
}

// --- which core
static _Atomic int wrong_core, stop;

static void *stay(void *arg) {
    int which = (int)(long)arg;
    pin(which);
    for (int i = 0; i < 2000; i++) {
        if (sched_getcpu() != core_number[which]) wrong_core++;
        if (i % 100 == 0) sched_yield();
    }
    return 0;
}

static _Atomic int seen_on;
static void *say_where(void *arg) {
    (void)arg;
    while (!stop) { seen_on = sched_getcpu(); relax(); }
    return 0;
}

static void part_affinity(void) {
    FILE *f = fopen("/proc/cpuinfo", "r");
    char line[512];
    int listed = 0;
    while (f && fgets(line, sizeof line, f)) listed += !strncmp(line, "processor", 9);
    if (f) fclose(f);
    printf("coretest: %d cores\n", cores);
    check(listed >= cores, "/proc/cpuinfo lists them");

    pthread_t t[MOST];
    for (int i = 0; i < cores; i++) new_thread(&t[i], stay, (void *)(long)i);
    for (int i = 0; i < cores; i++) pthread_join(t[i], 0);
    check(!wrong_core, "a thread kept to a core is only ever on it");

    int bad = 0;
    for (int i = 0; i < 500; i++) {
        pin(i);
        bad += sched_getcpu() != core_number[i % cores];
    }
    check(!bad, "one that moves itself is there when the call returns");

    pin(cores - 1);
    int status = 1;
    pid_t child = new_child();
    if (!child) {
        cpu_set_t set;
        sched_getaffinity(0, sizeof set, &set);
        _exit(!(CPU_COUNT(&set) == 1 && sched_getcpu() == core_number[cores - 1]));
    }
    waitpid(child, &status, 0);
    check(status == 0, "a child may run where its parent might");
    unpin();

    cpu_set_t none;
    CPU_ZERO(&none);
    check(sched_setaffinity(0, sizeof none, &none) == -1 && errno == EINVAL, "no core at all: EINVAL");

    if (cores < 2) return;
    pthread_t one;
    stop = 0;
    new_thread(&one, say_where, 0);
    bad = 0;
    for (int i = 0; i < 40; i++) {
        cpu_set_t set;
        CPU_ZERO(&set);
        CPU_SET(core_number[i % cores], &set);
        pthread_setaffinity_np(one, sizeof set, &set);
        double end = now() + 2;
        while (seen_on != core_number[i % cores] && now() < end) relax();
        bad += seen_on != core_number[i % cores];
    }
    stop = 1;
    pthread_join(one, 0);
    check(!bad, "a busy thread moved by another goes there");
}

// --- really at once, and atomic
static _Atomic long turn, sum;
static long plain;
static _Atomic int spinlock;

static void *answer(void *arg) {
    pin(1);
    for (long i = 0; i < (long)arg; i++) {
        while (turn != 2 * i + 1) relax();
        turn = 2 * i + 2;
    }
    return 0;
}

static void *add(void *arg) {
    pin((int)(long)arg);
    for (int i = 0; i < 100000; i++) {
        sum++;
        while (atomic_exchange(&spinlock, 1)) relax();
        plain++;
        spinlock = 0;
    }
    return 0;
}

// Each says it's there and looks for the other: both can't miss it, unless a
// store waits while a later load goes ahead. Only one side sees to that, for
// both, with membarrier.
static volatile int here[2];
static int missed[2];
static _Atomic long at[2];

// Go on once both are here.
static void meet(int me, long step) {
    at[me] = step;
    while (at[!me] < step) relax();
}

static void *look(void *arg) {
    int me = (int)(long)arg;
    pin(me);
    for (int i = 1; i <= 20000; i++) {
        meet(me, 3L * i);
        here[me] = i;
        if (me) syscall(SYS_membarrier, 8, 0);
        else __asm__ volatile("" ::: "memory");
        missed[me] = here[!me] != i;
        meet(me, 3L * i + 1);
        if (!me && missed[0] && missed[1]) wrong_core++;
        meet(me, 3L * i + 2);
    }
    return 0;
}

static void part_atonce(void) {
    pthread_t t[MOST];
    if (cores >= 2) {
        long rounds = 50000;
        pin(0);
        turn = 0;
        new_thread(&t[0], answer, (void *)rounds);
        double start = now();
        for (long i = 0; i < rounds; i++) {
            while (turn != 2 * i) relax();
            turn = 2 * i + 1;
        }
        pthread_join(t[0], 0);
        // Taking turns on one core, it would be a time slice for each.
        check(now() - start < 5, "two threads answer each other without a system call");
        unpin();
        syscall(SYS_membarrier, 16, 0); // this process is going to use it
        wrong_core = 0;
        for (long i = 0; i < 2; i++) new_thread(&t[i], look, (void *)i);
        for (int i = 0; i < 2; i++) pthread_join(t[i], 0);
        check(!wrong_core, "membarrier puts another core's writes in order");
    }
    int n = cores < 8 ? cores : 8;
    for (int i = 0; i < n; i++) new_thread(&t[i], add, (void *)(long)i);
    for (int i = 0; i < n; i++) pthread_join(t[i], 0);
    check(sum == n * 100000L, "atomic adding from every core loses nothing");
    check(plain == n * 100000L, "nor adding under a spin lock");
}

// --- memory changed under another core's hands
static volatile long *_Atomic target;
static _Atomic long faults;
static _Atomic int hold;

// A write that isn't allowed (any more) waits until it is, or till the end.
static void on_fault(int signal) {
    (void)signal;
    faults++;
    hold = 1;
    while (hold && !stop) relax();
    if (stop) pthread_exit(0);
}

static void *keep_writing(void *arg) {
    pin((int)(long)arg);
    for (long i = 1; !stop; i++) *target = i;
    return 0;
}

static void part_protect(void) {
    if (cores < 2) return;
    struct sigaction action = {.sa_handler = on_fault, .sa_flags = SA_NODEFER};
    sigaction(SIGSEGV, &action, 0);
    pin(0);
    volatile long *p = page_of(0);
    target = p;
    stop = hold = 0;
    pthread_t t;
    new_thread(&t, keep_writing, (void *)1);
    int changed = 0, stuck = 0;
    for (int i = 0; i < 400; i++) {
        long before = *p;
        double end = now() + 2;
        while (*p == before && now() < end) relax();
        stuck += *p == before;
        mprotect((void *)p, PAGE, PROT_READ);
        long then = *p;
        for (int k = 0; k < 2000; k++) { relax(); changed += *p != then; }
        mprotect((void *)p, PAGE, PROT_READ | PROT_WRITE);
        hold = 0;
        // (It may fault only now, having been slow: then let it go too.)
        end = now() + 2;
        then = *p;
        while (*p == then && now() < end) { hold = 0; relax(); }
    }
    check(!changed, "after mprotect returns, no core writes there any more");
    check(!stuck && faults > 0, "and once it's writable again they go on");

    // Taken away, and its memory perhaps used for something else at once.
    changed = 0;
    for (int i = 0; i < 400; i++) {
        long before = *p;
        double end = now() + 2;
        while (*p == before && now() < end) { hold = 0; relax(); }
        munmap((void *)p, PAGE);
        volatile long *other = page_of(0);
        if (other == p) { // (the same place wouldn't tell)
            other = page_of(0);
            munmap((void *)p, PAGE);
        }
        for (int k = 0; k < 2000; k++) { relax(); changed += *other != 0; }
        void *again = mmap((void *)p, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if (again != (void *)p) { perror("mmap"); exit(1); }
        munmap((void *)other, PAGE);
        hold = 0;
        end = now() + 2;
        while (*p == 0 && now() < end) { hold = 0; relax(); }
    }
    check(!changed, "nor after munmap, to what the memory is used for next");
    stop = 1;
    pthread_join(t, 0);
    signal(SIGSEGV, SIG_DFL);
    unpin();
}

// A page exchanged for another: those who read it see the new one.
static _Atomic long asked, told;
static void *read_when_asked(void *arg) {
    pin((int)(long)arg);
    long last = 0, value = 0;
    while (!stop) {
        value += *target; // keeps it looked up
        if (asked != last) { last = asked; told = *target; asked = last = 0; }
    }
    return (void *)(value & 0);
}

static long ask(void) {
    asked = 1;
    double end = now() + 5;
    while (asked && now() < end) relax();
    return asked ? -1 : told;
}

static void part_replace(void) {
    if (cores < 2) return;
    pin(0);
    long *p = page_of(0);
    target = p;
    stop = 0; asked = 0;
    pthread_t t;
    new_thread(&t, read_when_asked, (void *)1);
    char name[] = "/tmp/coretestXXXXXX";
    int fd = mkstemp(name);
    unlink(name);
    long words[PAGE / 8];
    for (int i = 0; i < 64; i++) { for (int k = 0; k < PAGE / 8; k++) words[k] = 1000 + i; if (write(fd, words, PAGE) != PAGE) exit(1); }
    int bad = 0;
    for (int i = 0; i < 300; i++) {
        mmap(p, PAGE, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, (long)(i % 64) * PAGE);
        bad += ask() != 1000 + i % 64;
    }
    check(!bad, "a page mapped over another is seen by every core");
    mmap(p, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    bad = 0;
    for (int i = 0; i < 300; i++) {
        *p = i + 1;
        bad += ask() != i + 1;
        madvise(p, PAGE, MADV_DONTNEED);
        bad += ask() != 0;
    }
    check(!bad, "one given back with madvise is empty for all of them");
    // Shared with a child, so the first write copies it.
    bad = 0;
    for (int i = 0; i < 100; i++) {
        int go[2];
        if (pipe(go)) exit(1);
        *p = 0;
        pid_t child = new_child();
        if (!child) { char c; close(go[1]); _exit(read(go[0], &c, 1) != 0 || *p != 0); }
        close(go[0]);
        bad += ask() != 0;
        *p = 7 + i;
        bad += ask() != 7 + i;
        close(go[1]);
        int status;
        waitpid(child, &status, 0);
        bad += status != 0;
    }
    check(!bad, "after a fork, what one core writes the others see");
    stop = 1;
    pthread_join(t, 0);
    close(fd);
    unpin();
}

// --- fork while others write
#define PAGES 32
static _Atomic long *many;
static void *write_all(void *arg) {
    pin((int)(long)arg);
    while (!stop) for (int i = 0; i < PAGES; i++) many[i * PAGE / 8 + (long)arg]++;
    return 0;
}

static void part_fork(void) {
    if (cores < 2) return;
    many = mmap(0, PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    stop = 0;
    pthread_t t[MOST];
    int n = cores < 4 ? cores - 1 : 3, bad = 0;
    for (int i = 0; i < n; i++) new_thread(&t[i], write_all, (void *)(long)(i + 1));
    for (int round = 0; round < 60; round++) {
        pid_t child = new_child();
        if (!child) {
            long first[PAGES][4];
            for (int i = 0; i < PAGES; i++) for (int k = 0; k < 4; k++) first[i][k] = many[i * PAGE / 8 + k];
            spin_for(0.003);
            for (int i = 0; i < PAGES; i++) for (int k = 0; k < 4; k++) if (first[i][k] != many[i * PAGE / 8 + k]) _exit(1);
            _exit(0);
        }
        int status = 1;
        waitpid(child, &status, 0);
        bad += status != 0;
    }
    long before = many[1];
    spin_for(0.05);
    check(!bad, "a child's memory stands still while its parent writes");
    check(many[1] != before, "and the parent's threads go on");
    stop = 1;
    for (int i = 0; i < n; i++) pthread_join(t[i], 0);
    unpin();
}

// --- everyone at the same new page
static _Atomic int ready;
static int team;
static void *touch(void *arg) {
    pin((int)(long)arg);
    ready++;
    while (ready < team) relax();
    for (int i = 0; i < PAGES; i++) many[i * PAGE / 8]++;
    return 0;
}

static int touch_together(void) {
    pthread_t t[MOST];
    ready = 0;
    for (int i = 0; i < team; i++) new_thread(&t[i], touch, (void *)(long)i);
    for (int i = 0; i < team; i++) pthread_join(t[i], 0);
    int bad = 0;
    for (int i = 0; i < PAGES; i++) bad += many[i * PAGE / 8] != team;
    return bad;
}

static void part_faults(void) {
    team = cores < 8 ? cores : 8;
    int bad = 0;
    for (int round = 0; round < 60; round++) {
        many = mmap(0, PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        bad += touch_together();
        munmap(many, PAGES * PAGE);
    }
    check(!bad, "all cores touching the same new pages at once");
    bad = 0;
    for (int round = 0; round < 40; round++) {
        many = mmap(0, PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        memset((void *)many, 0, PAGES * PAGE);
        int go[2];
        if (pipe(go)) exit(1);
        pid_t child = new_child();
        if (!child) {
            char c;
            close(go[1]);
            (void)!read(go[0], &c, 1);
            for (int i = 0; i < PAGES; i++) if (many[i * PAGE / 8]) _exit(1);
            _exit(0);
        }
        close(go[0]);
        bad += touch_together();
        close(go[1]);
        int status;
        waitpid(child, &status, 0);
        bad += status != 0;
        munmap(many, PAGES * PAGE);
    }
    check(!bad, "and the same pages shared with a child");
}

// --- memory made and given back by all at once
static _Atomic int spoilt;
static void *churn(void *arg) {
    long me = (long)arg;
    pin((int)me);
    for (int i = 0; i < 300; i++) {
        int pages = 1 + (i * 7 + (int)me) % 40;
        long *p = mmap(0, pages * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) { spoilt++; continue; }
        for (int k = 0; k < pages; k++) { if (p[k * PAGE / 8]) spoilt++; p[k * PAGE / 8] = me * 1000 + k; }
        for (int k = 0; k < pages; k++) if (p[k * PAGE / 8] != me * 1000 + k) spoilt++;
        munmap(p, pages * PAGE);
    }
    return 0;
}

static void part_churn(void) {
    pthread_t t[MOST];
    int n = cores < 8 ? cores : 8;
    for (int i = 0; i < n; i++) new_thread(&t[i], churn, (void *)(long)i);
    for (int i = 0; i < n; i++) pthread_join(t[i], 0);
    check(!spoilt, "every core mapping, using and unmapping memory");
    // And in processes of their own, being started and ending.
    int bad = 0;
    for (int i = 0; i < n; i++) if (!new_child()) {
        pin(i);
        for (int k = 0; k < 25; k++) {
            pid_t child = new_child();
            if (!child) { char *p = page_of(i + 1); for (int b = 0; b < PAGE; b++) if (p[b] != i + 1) _exit(1); _exit(k); }
            int status = 0;
            if (child < 0 || waitpid(child, &status, 0) != child || WEXITSTATUS(status) != k) _exit(1);
        }
        _exit(0);
    }
    for (int i = 0; i < n; i++) { int status = 1; wait(&status); bad += status != 0; }
    check(!bad, "and starting processes and waiting for them");
}

// --- waiting and waking
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static int stage;
static long locked;
static void *pong(void *arg) {
    long me = (long)arg;
    pin((int)me);
    pthread_mutex_lock(&lock);
    for (int i = 0; i < 3000; i++) {
        while (stage % 2 != me) pthread_cond_wait(&cond, &lock);
        stage++;
        pthread_cond_signal(&cond);
    }
    pthread_mutex_unlock(&lock);
    return 0;
}
static void *lock_often(void *arg) {
    pin((int)(long)arg);
    for (int i = 0; i < 20000; i++) { pthread_mutex_lock(&lock); locked++; pthread_mutex_unlock(&lock); }
    return 0;
}

static void part_futex(void) {
    pthread_t t[MOST];
    int n = cores < 8 ? cores : 8;
    for (long i = 0; i < 2; i++) new_thread(&t[i], pong, (void *)i);
    for (int i = 0; i < 2; i++) pthread_join(t[i], 0);
    check(stage == 6000, "two threads wake each other 3000 times");
    for (int i = 0; i < n; i++) new_thread(&t[i], lock_often, (void *)(long)i);
    for (int i = 0; i < n; i++) pthread_join(t[i], 0);
    check(locked == n * 20000L, "one mutex that every core wants");
    // A number handed round a ring of processes.
    int ring[MOST][2];
    n = cores < 4 ? 4 : cores < 8 ? cores : 8;
    for (int i = 0; i < n; i++) if (pipe(ring[i])) exit(1);
    for (int i = 1; i < n; i++) if (!new_child()) {
        pin(i);
        for (int k = 0; k < 1000; k++) {
            int v;
            if (read(ring[i - 1][0], &v, 4) != 4) _exit(1);
            v++;
            if (write(ring[i][1], &v, 4) != 4) _exit(1);
        }
        _exit(0);
    }
    pin(0);
    int v = 0, bad = 0;
    for (int k = 0; k < 1000; k++) {
        if (write(ring[0][1], &v, 4) != 4 || read(ring[n - 1][0], &v, 4) != 4) bad++;
    }
    for (int i = 1; i < n; i++) { int status = 1; wait(&status); bad += status != 0; }
    check(!bad && v == 1000 * (n - 1), "a number handed round processes on every core");
    for (int i = 0; i < n; i++) { close(ring[i][0]); close(ring[i][1]); }
    unpin();
}

// --- signals, and ending what's busy elsewhere
static _Atomic int handled;
static void on_signal(int signal) { (void)signal; handled++; }
static void *busy(void *arg) {
    pin((int)(long)arg);
    ready++;
    while (!stop) relax();
    return 0;
}

static void part_signals(void) {
    if (cores < 2) return;
    pin(0);
    signal(SIGUSR1, on_signal);
    pthread_t t[MOST];
    stop = ready = 0;
    new_thread(&t[0], busy, (void *)1);
    while (!ready) relax();
    double start = now(), longest = 0;
    for (int i = 0; i < 300; i++) {
        double sent = now();
        pthread_kill(t[0], SIGUSR1);
        while (handled <= i && now() - sent < 2) relax();
        if (now() - sent > longest) longest = now() - sent;
    }
    stop = 1;
    pthread_join(t[0], 0);
    printf("coretest: a signal took %.0f us, %.0f at most\n", (now() - start) / 300 * 1e6, longest * 1e6);
    check(handled == 300, "a busy thread on another core gets its signals");

    int bad = 0;
    for (int round = 0; round < 30; round++) {
        pid_t child = new_child();
        if (!child) {
            stop = ready = 0;
            for (int i = 1; i < cores; i++) new_thread(&t[i], busy, (void *)(long)i);
            while (ready < cores - 1) sched_yield();
            if (round % 3 == 0) _exit(5);
            if (round % 3 == 1) kill(getpid(), SIGKILL);
            execl("/proc/self/exe", "coretest", "five", (char *)0);
            _exit(1);
        }
        int status = 0;
        waitpid(child, &status, 0);
        bad += round % 3 == 1 ? !(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL) : !(WIFEXITED(status) && WEXITSTATUS(status) == 5);
    }
    check(!bad, "exit, a kill and execve end threads on every core");
    unpin();
}

// --- time
static _Atomic long latest;
static _Atomic int backwards;
static long nanos(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000L + t.tv_nsec;
}
static void *watch_clock(void *arg) {
    pin((int)(long)arg);
    for (int i = 0; i < 20000; i++) {
        long before = latest, t = nanos();
        if (t < before) backwards++;
        while (before < t && !atomic_compare_exchange_weak(&latest, &before, t)) {}
    }
    return 0;
}

static void part_clock(void) {
    pthread_t t[MOST];
    int n = cores < 8 ? cores : 8;
    for (int i = 0; i < n; i++) new_thread(&t[i], watch_clock, (void *)(long)i);
    for (int i = 0; i < n; i++) pthread_join(t[i], 0);
    check(!backwards, "no core's clock is behind what another has seen");
    long last = 0;
    int bad = 0;
    for (int i = 0; i < 2000; i++) { pin(i); long t = nanos(); bad += t < last; last = t; }
    check(!bad, "nor does it go back for a thread that moves");
    unpin();
}

// --- faster
static volatile double sink;
static void *work(void *arg) {
    double x = 1;
    for (long i = 0; i < (long)arg; i++) x = x * 1.0000001 + 0.1;
    sink = x;
    return 0;
}

static void part_speed(void) {
    pthread_t t[MOST];
    double alone = 1e9, together = 1e9;
    long amount = 40000000;
    for (int round = 0; round < 3; round++) {
        double start = now();
        work((void *)amount);
        if (now() - start < alone) alone = now() - start;
        start = now();
        for (int i = 0; i < cores; i++) new_thread(&t[i], work, (void *)amount);
        for (int i = 0; i < cores; i++) pthread_join(t[i], 0);
        if (now() - start < together) together = now() - start;
    }
    double gain = alone * cores / together;
    printf("coretest: %d threads do %.2f times the work of one\n", cores, gain);
    // (Two of a processor's cores may be halves of one, and the rest busy.)
    check(gain > (cores > 1 ? 1.2 : 0.8), "more cores do more work");
}

static const struct { const char *name; void (*run)(void); } parts[] = {
    {"affinity", part_affinity}, {"atonce", part_atonce}, {"protect", part_protect}, {"replace", part_replace},
    {"fork", part_fork}, {"faults", part_faults}, {"churn", part_churn}, {"futex", part_futex},
    {"signals", part_signals}, {"clock", part_clock}, {"speed", part_speed},
};

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "five")) return 5;
    cpu_set_t set;
    CPU_ZERO(&set);
    sched_getaffinity(0, sizeof set, &set);
    for (int i = 0; i < CPU_SETSIZE && cores < MOST; i++) if (CPU_ISSET(i, &set)) core_number[cores++] = i;
    for (unsigned i = 0; i < sizeof parts / sizeof *parts; i++) {
        if (argc > 1 && strcmp(argv[1], parts[i].name)) continue;
        alarm(60);
        double start = now();
        parts[i].run();
        if (argc > 1) printf("coretest: %s took %.2f s\n", parts[i].name, now() - start);
    }
    printf("coretest: %s\n", failures ? "FAILED" : "OK");
    return failures != 0;
}
