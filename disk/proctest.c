// proctest: the process and thread fixes from the first audit
// (processes_audit_1.md). execve from a thread that isn't the leader
// takes the leader's tid and forgets clear_child_tid, two threads calling
// execve at once leave exactly one winner, setpgid's and setsid's
// checks, futex's argument checks, bitsets and wakes that race a signal,
// orphans getting a new parent, clone's flags, exit signal and wait4's
// __WCLONE, and kill finding a zombie; and vfork, whose child shares its
// parent's memory while the parent waits (https.md); and /proc/self/exe. Prints one line per check and
// "proctest: OK" if every one passed; `proctest NAME` runs one part.
//
// Run it by its full path (/proctest): it re-executes itself.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <spawn.h>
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

#ifndef __WCLONE
#define __WCLONE 0x80000000
#endif
#ifndef __WALL
#define __WALL 0x40000000
#endif
// linux/futex.h's, which musl's headers don't have.
#define FUTEX_WAIT 0
#define FUTEX_WAKE 1
#define FUTEX_CMP_REQUEUE 4
#define FUTEX_WAIT_BITSET 9
#define FUTEX_WAKE_BITSET 10
#define FUTEX_CLOCK_REALTIME 256
#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

static int failures;
static const char *self;

static void check(int ok, const char *what) {
    printf("proctest: %-56s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static long raw(long n, long a, long b, long c, long d, long e, long f) {
    return syscall(n, a, b, c, d, e, f);
}

// The syscall's own result, with errno folded in as -errno.
static long sys(long n, long a, long b, long c, long d, long e, long f) {
    long r = raw(n, a, b, c, d, e, f);
    return r == -1 ? -errno : r;
}

static void sleep_ms(int ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
}

// Wait for `pid` and give its wait status, or -1.
static int reap(pid_t pid, int options) {
    int status;
    pid_t got;
    do got = waitpid(pid, &status, options); while (got < 0 && errno == EINTR);
    return got == pid ? status : -1;
}

// ---- execve from a thread that isn't the leader ----

#define STALE_ADDRESS 0x500000000UL

// disk/bare.c, next to this program: it has no C library, so nothing in
// it resets clear_child_tid before it looks.
static char bare_path[512];

static void *exec_from_thread(void *arg) {
    (void)arg;
    // The word to clear when this thread exits: execve must forget it.
    syscall(SYS_set_tid_address, STALE_ADDRESS);
    char leader[32];
    snprintf(leader, sizeof leader, "%d", getpid());
    char *args[] = {bare_path, leader, NULL};
    execv(bare_path, args);
    _exit(99);
}

static void exec_part(void) {
    strncpy(bare_path, self, sizeof bare_path - 8);
    char *slash = strrchr(bare_path, '/');
    strcpy(slash ? slash + 1 : bare_path, "bare");
    pid_t child = fork();
    if (child == 0) {
        pthread_t t;
        pthread_create(&t, NULL, exec_from_thread, NULL);
        for (;;) pause();  // ended by the thread's execve
    }
    int status = reap(child, 0);
    int bits = WIFEXITED(status) ? WEXITSTATUS(status) : 0x80;
    check(bits < 16 && !(bits & 8), "execve from a second thread runs the new program");
    check(bits < 8 && !(bits & 1), "...with the same pid");
    check(bits < 8 && !(bits & 2), "...and the exec'ing thread's tid is now the pid");
    check(bits < 8 && !(bits & 4), "...and clear_child_tid doesn't survive execve");
}

// ---- two threads calling execve at once ----

static volatile int race_ready;
static void *race_exec(void *arg) {
    (void)arg;
    __atomic_add_fetch(&race_ready, 1, __ATOMIC_SEQ_CST);
    while (race_ready < 2) {}
    char *args[] = {(char *)self, "--exit", "7", NULL};
    execv(self, args);
    _exit(98);
}

static void execrace_part(void) {
    int won = 0;
    for (int round = 0; round < 5; round++) {
        pid_t child = fork();
        if (child == 0) {
            race_ready = 0;
            pthread_t a, b;
            pthread_create(&a, NULL, race_exec, NULL);
            pthread_create(&b, NULL, race_exec, NULL);
            for (;;) pause();
        }
        int status = reap(child, 0);
        won += WIFEXITED(status) && WEXITSTATUS(status) == 7;
    }
    check(won == 5, "two threads call execve at once: one program runs");
}

// ---- setpgid ----

static volatile long idle_tid;
static void *idle_thread(void *arg) {
    (void)arg;
    idle_tid = syscall(SYS_gettid);
    for (;;) pause();
    return NULL;
}

// A child that waits for a byte on `fd` and then exits; before waiting it
// runs `setup` (if any) and writes a byte back on `ready`.
static pid_t waiting_child(int fd, int ready, void (*setup)(void)) {
    pid_t pid = fork();
    if (pid == 0) {
        if (setup) setup();
        char c = 1;
        write(ready, &c, 1);
        read(fd, &c, 1);
        _exit(0);
    }
    return pid;
}

static void do_setsid(void) { setsid(); }

static void setpgid_part(void) {
    int go[2], ready[2];
    pipe(go);
    pipe(ready);
    char c;

    check(sys(SYS_setpgid, 0, -1, 0, 0, 0, 0) == -EINVAL, "a negative pgid is EINVAL");

    // A group that doesn't exist: a child's pid after it's gone.
    pid_t gone = fork();
    if (gone == 0) _exit(0);
    reap(gone, 0);
    check(sys(SYS_setpgid, 0, gone, 0, 0, 0, 0) == -EPERM, "a group that doesn't exist is EPERM");

    check(sys(SYS_setpgid, getppid(), 0, 0, 0, 0, 0) == -ESRCH, "a process that's not a child is ESRCH");

    // A thread that isn't its process's first: EINVAL.
    pthread_t t;
    pthread_create(&t, NULL, idle_thread, NULL);
    while (!idle_tid) sleep_ms(1);
    check(sys(SYS_setpgid, idle_tid, 0, 0, 0, 0, 0) == -EINVAL, "another thread's tid is EINVAL");
    pthread_cancel(t);
    pthread_join(t, NULL);

    // A child that hasn't exec'd: it can be moved into its own group and
    // back into ours.
    pid_t child = waiting_child(go[0], ready[1], NULL);
    read(ready[0], &c, 1);
    check(sys(SYS_setpgid, child, child, 0, 0, 0, 0) == 0, "a child into a group of its own");
    check(getpgid(child) == child, "...and getpgid shows it");
    check(sys(SYS_setpgid, child, getpgrp(), 0, 0, 0, 0) == 0, "...and back into ours");
    write(go[1], &c, 1);
    reap(child, 0);

    // A child that has exec'd: EACCES.
    child = fork();
    if (child == 0) {
        close(ready[0]);
        char fd[16];
        snprintf(fd, sizeof fd, "%d", ready[1]);
        char *args[] = {(char *)self, "--signal-ready", fd, NULL};
        execv(self, args);
        _exit(98);
    }
    read(ready[0], &c, 1);
    check(sys(SYS_setpgid, child, child, 0, 0, 0, 0) == -EACCES, "a child that has exec'd is EACCES");
    kill(child, SIGKILL);
    reap(child, 0);

    // A child in another session (its own): EPERM.
    child = waiting_child(go[0], ready[1], do_setsid);
    read(ready[0], &c, 1);
    check(sys(SYS_setpgid, child, child, 0, 0, 0, 0) == -EPERM, "a child in another session is EPERM");
    write(go[1], &c, 1);
    reap(child, 0);

    // A session leader can't change its group.
    child = fork();
    if (child == 0) {
        setsid();
        _exit(sys(SYS_setpgid, 0, 0, 0, 0, 0, 0) == -EPERM ? 0 : 1);
    }
    int status = reap(child, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "a session leader is EPERM");
}

// ---- setsid ----

static void setsid_part(void) {
    pid_t child = fork();
    if (child == 0) {
        setpgid(0, 0);  // a group leader
        _exit(sys(SYS_setsid, 0, 0, 0, 0, 0, 0) == -EPERM ? 0 : 1);
    }
    int status = reap(child, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "a group leader can't start a session");

    child = fork();
    if (child == 0) {
        int bad = 0;
        if (getpgrp() == getpid()) bad |= 1;  // not a leader yet
        if (sys(SYS_setsid, 0, 0, 0, 0, 0, 0) != getpid()) bad |= 2;
        if (getsid(0) != getpid() || getpgrp() != getpid()) bad |= 4;
        if (sys(SYS_setsid, 0, 0, 0, 0, 0, 0) != -EPERM) bad |= 8;
        _exit(bad);
    }
    status = reap(child, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "setsid works once, then EPERM for the leader");
}

// ---- futex ----

static long futex(volatile int *word, int op, int val, long timeout, volatile int *word2, int val3) {
    return sys(SYS_futex, (long)word, op, val, timeout, (long)word2, val3);
}

static volatile int word, woke[2];
struct bitwait { int bits, index; };
static void *bitset_waiter(void *arg) {
    struct bitwait *w = arg;
    futex(&word, FUTEX_WAIT_BITSET, 0, 0, NULL, w->bits);
    woke[w->index] = 1;
    return NULL;
}

static volatile int signalled;
static volatile long signalled_wait;
static void on_usr1(int sig) { (void)sig; signalled++; }
static void *signalled_waiter(void *arg) {
    (void)arg;
    signalled_wait = futex(&word, FUTEX_WAIT, 0, 0, NULL, 0);
    // Still here for the signal, which on more than one CPU can come
    // after the wait has returned.
    for (int i = 0; i < 100 && !signalled; i++) sleep_ms(5);
    return NULL;
}

static void futex_part(void) {
    int w = 0;
    check(futex(&w, FUTEX_WAKE | FUTEX_CLOCK_REALTIME, 1, 0, NULL, 0) == -ENOSYS, "FUTEX_CLOCK_REALTIME on FUTEX_WAKE is ENOSYS");
    check(futex(&w, FUTEX_WAIT | FUTEX_CLOCK_REALTIME, 1, 0, NULL, 0) == -ENOSYS, "...and on FUTEX_WAIT");
    // The word doesn't hold the value given, so a kernel that skips the
    // check returns EAGAIN rather than sleeping.
    check(futex(&w, FUTEX_WAIT_BITSET, 1, 0, NULL, 0) == -EINVAL, "FUTEX_WAIT_BITSET with no bits is EINVAL");
    check(futex(&w, FUTEX_WAKE_BITSET, 1, 0, NULL, 0) == -EINVAL, "FUTEX_WAKE_BITSET with no bits is EINVAL");
    int other = 0;
    check(futex(&w, FUTEX_CMP_REQUEUE, -1, 1, &other, 0) == -EINVAL, "a negative wake count to requeue is EINVAL");
    check(futex(&w, FUTEX_CMP_REQUEUE, 1, -1, &other, 0) == -EINVAL, "a negative requeue count is EINVAL");

    // Two waiters on one word, with different bits: a wake for one bit
    // reaches the waiter with it, even if the other was first.
    word = 0;
    pthread_t a, b;
    struct bitwait wa = {1, 0}, wb = {2, 1};
    pthread_create(&a, NULL, bitset_waiter, &wa);
    sleep_ms(50);
    pthread_create(&b, NULL, bitset_waiter, &wb);
    sleep_ms(50);
    long n = futex(&word, FUTEX_WAKE_BITSET, 1, 0, NULL, 2);
    sleep_ms(50);
    check(n == 1 && woke[1] && !woke[0], "FUTEX_WAKE_BITSET wakes the waiter with those bits");
    n = futex(&word, FUTEX_WAKE, 10, 0, NULL, 0);
    pthread_join(a, NULL);
    pthread_join(b, NULL);
    check(n == 1 && woke[0], "FUTEX_WAKE reaches any bits");

    // Woken, and sent a signal before it runs again: the wake counts.
    signal(SIGUSR1, on_usr1);
    word = 0;
    signalled_wait = 1;
    pthread_t c;
    pthread_create(&c, NULL, signalled_waiter, NULL);
    sleep_ms(50);
    // The wake first, the signal second, with no chance for the waiter to
    // run in between on one CPU.
    n = futex(&word, FUTEX_WAKE, 1, 0, NULL, 0);
    pthread_kill(c, SIGUSR1);
    pthread_join(c, NULL);
    check(n == 1 && signalled_wait == 0 && signalled == 1, "a wake followed by a signal returns 0, then the handler runs");
    signal(SIGUSR1, SIG_DFL);
}

// ---- orphans ----

static void orphan_part(void) {
    int fds[2];
    pipe(fds);
    pid_t child = fork();
    if (child == 0) {
        pid_t parent = getpid();
        if (fork() == 0) {
            for (int i = 0; i < 100 && getppid() == parent; i++) sleep_ms(10);
            pid_t now = getppid();
            write(fds[1], &now, sizeof now);
            _exit(0);
        }
        _exit(0);
    }
    reap(child, 0);
    pid_t adopted = 0;
    read(fds[0], &adopted, sizeof adopted);
    check(adopted != 0 && adopted != child, "an orphan gets a new parent (init or a subreaper)");
}

// ---- clone ----

static volatile int exit_signals, exit_signal_pid;
static void on_exit_signal(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    exit_signals++;
    exit_signal_pid = si->si_pid;
}

static volatile int stackless_ran;

// A clone that should fail: if it makes a child anyway, the child goes.
static long bad_clone(long flags) {
    long r = sys(SYS_clone, flags, 0, 0, 0, 0, 0);
    if (r == 0) syscall(SYS_exit, 0);  // just this thread, if it is one
    if (r > 0) waitpid(r, NULL, __WALL);
    return r;
}

static void clone_part(void) {
    const long VM = CLONE_VM, SIGHAND = CLONE_SIGHAND, THREAD = CLONE_THREAD;
    check(bad_clone(SIGHAND | SIGCHLD) == -EINVAL, "CLONE_SIGHAND without CLONE_VM is EINVAL");
    check(bad_clone(THREAD | VM) == -EINVAL, "CLONE_THREAD without CLONE_SIGHAND is EINVAL");
    check(bad_clone(65) == -EINVAL, "an exit signal past 64 is EINVAL");

    // CLONE_PARENT_SETTID and CLONE_CHILD_SETTID without CLONE_VM.
    int ptid = 0, ctid = 0;
    long pid = sys(SYS_clone, CLONE_PARENT_SETTID | CLONE_CHILD_SETTID | SIGCHLD, 0, (long)&ptid, (long)&ctid, 0, 0);
    if (pid == 0) _exit(ctid == getpid() ? 0 : 1);
    int status = reap(pid, 0);
    check(pid > 0 && ptid == pid, "CLONE_PARENT_SETTID writes the child's pid in the parent");
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "CLONE_CHILD_SETTID writes it in the child");
    check(ctid == 0, "...in the child's memory only");

    // An exit signal other than SIGCHLD: sent, and wait needs __WCLONE.
    struct sigaction sa = {0};
    sa.sa_sigaction = on_exit_signal;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &sa, NULL);
    pid = sys(SYS_clone, SIGUSR1, 0, 0, 0, 0, 0);
    if (pid == 0) _exit(3);
    sleep_ms(100);
    check(exit_signals == 1 && exit_signal_pid == pid, "the exit signal clone was given is sent");
    check(waitpid(-1, &status, WNOHANG) == -1 && errno == ECHILD, "wait without __WCLONE doesn't see it");
    status = reap(pid, __WCLONE);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 3, "wait with __WCLONE does");
    signal(SIGUSR1, SIG_DFL);

    // Exit signal 0: no signal, and __WALL finds it.
    exit_signals = 0;
    sigaction(SIGCHLD, &sa, NULL);
    pid = sys(SYS_clone, 0, 0, 0, 0, 0, 0);
    if (pid == 0) _exit(4);
    sleep_ms(100);
    status = reap(pid, __WALL);
    check(exit_signals == 0 && WIFEXITED(status) && WEXITSTATUS(status) == 4, "exit signal 0: none sent, and __WALL waits for it");
    signal(SIGCHLD, SIG_DFL);

    check(sys(SYS_wait4, -1, 0, 0x10, 0, 0, 0) == -EINVAL, "wait4 with an unknown option is EINVAL");

    // CLONE_THREAD with no new stack: allowed. The thread only stores a
    // flag and exits, touching no stack.
    long r;
    __asm__ volatile(
        "syscall\n"
        "test %%rax, %%rax\n"
        "jnz 1f\n"
        "movl $1, %[ran]\n"
        "movl $60, %%eax\n"
        "xorl %%edi, %%edi\n"
        "syscall\n"
        "1:\n"
        : "=a"(r), [ran] "=m"(stackless_ran)
        : "a"((long)SYS_clone), "D"(VM | SIGHAND | THREAD | CLONE_FS | CLONE_FILES), "S"(0L), "d"(0L)
        : "rcx", "r8", "r9", "r10", "r11", "memory");
    for (int i = 0; i < 50 && !stackless_ran; i++) sleep_ms(10);
    check(r > 0 && stackless_ran, "CLONE_THREAD with stack 0 runs on the caller's stack");

    // CLONE_PARENT: the child is our parent's.
    int fds[2];
    pipe(fds);
    pid = sys(SYS_clone, CLONE_PARENT | SIGCHLD, 0, 0, 0, 0, 0);
    if (pid == 0) {
        pid_t ppid = getppid();
        write(fds[1], &ppid, sizeof ppid);
        _exit(0);
    }
    pid_t theirs = 0;
    read(fds[0], &theirs, sizeof theirs);
    check(pid > 0 && theirs == getppid(), "CLONE_PARENT gives the child our parent");
    check(waitpid(pid, &status, WNOHANG) == -1 && errno == ECHILD, "...so it isn't ours to wait for");
}

// ---- kill and zombies ----

// A process that has exited but hasn't been waited for still has its pid
// and its group: kill finds them (and does nothing).
static void zombie_part(void) {
    pid_t child = fork();
    if (child == 0) {
        setpgid(0, 0);
        _exit(3);
    }
    setpgid(child, child); // in case the parent runs first
    sleep_ms(200);         // it has exited by now: a zombie
    errno = 0;
    check(kill(child, 0) == 0, "kill(zombie, 0) finds it");
    check(kill(child, SIGTERM) == 0, "kill(zombie, SIGTERM) succeeds");
    check(kill(-child, SIGTERM) == 0, "kill(-its group, SIGTERM) succeeds");
    int status = reap(child, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 3, "and it still exits with its own status");
    errno = 0;
    check(kill(child, 0) == -1 && errno == ESRCH, "once waited for: ESRCH");
    errno = 0;
    check(kill(-child, 0) == -1 && errno == ESRCH, "and its group: ESRCH");
}

// ---- vfork ----

extern char **environ;
static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}
static volatile int shared, rang, rang_during, child_done;
static volatile char *volatile given;
static void on_alarm(int sig) {
    (void)sig;
    rang = 1;
    rang_during = !child_done;
}
static int sharing_child(void *arg) {
    (void)arg;
    sleep_ms(50);
    shared = 77;
    return 5;
}
static void *spin_thread(void *stop) {
    long n = 0;
    while (!*(volatile int *)stop) n++;
    return (void *)n;
}

static void vfork_part(void) {
    shared = 0;
    pid_t pid = vfork();
    if (pid == 0) {
        sleep_ms(60);
        shared = getpid();
        _exit(9);
    }
    check(pid > 0 && shared == pid, "vfork: the child's write is seen, and waited for");
    int status = reap(pid, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 9, "...and its exit status is there");

    // Until execve, not until the program ends.
    long start = now_ms();
    char *later[] = {(char *)self, "--sleep", "800", NULL};
    pid = vfork();
    if (pid == 0) {
        execv(self, later);
        _exit(1);
    }
    long took = now_ms() - start;
    check(pid > 0 && took < 600 && waitpid(pid, &status, WNOHANG) == 0, "it returns once the child has called execve");
    status = reap(pid, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 6, "...and the program runs on");

    // How BusyBox and others learn that there's no such program.
    volatile int failed = 0;
    pid = vfork();
    if (pid == 0) {
        execl("/no/such/program", "x", NULL);
        failed = errno;
        _exit(127);
    }
    reap(pid, 0);
    check(failed == ENOENT, "an execve that failed: the parent sees the child's note");

    // Descriptors, directory and handlers are the child's own.
    int fds[2];
    pipe(fds);
    signal(SIGUSR2, SIG_IGN);
    pid = vfork();
    if (pid == 0) {
        close(fds[0]);
        chdir("/");
        signal(SIGUSR2, SIG_DFL);
        _exit(0);
    }
    reap(pid, 0);
    char c = 'x';
    check(write(fds[1], &c, 1) == 1 && read(fds[0], &c, 1) == 1 && signal(SIGUSR2, SIG_DFL) == SIG_IGN, "its descriptors and handlers are its own");
    close(fds[0]);
    close(fds[1]);

    // Memory it maps, and what it adds to the heap, are the parent's too.
    given = NULL;
    void *before = sbrk(0);
    pid = vfork();
    if (pid == 0) {
        char *p = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        p[5000] = 42;
        given = p;
        syscall(SYS_brk, (char *)before + 8192);
        ((char *)before)[8000] = 24;
        _exit(0);
    }
    reap(pid, 0);
    check(given && given[5000] == 42, "memory the child mapped stays");
    check((void *)syscall(SYS_brk, 0) == (char *)before + 8192 && ((char *)before)[8000] == 24, "...and what it added to the heap");
    char *more = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(more != MAP_FAILED && more != given && given[5000] == 42 && more[5000] == 0, "...which a new mapping doesn't land on");
    syscall(SYS_brk, before);
    munmap((void *)given, 8192);
    munmap(more, 8192);

    // A signal for the parent waits until the child is done.
    signal(SIGALRM, on_alarm);
    rang = rang_during = child_done = 0;
    alarm(1);
    pid = vfork();
    if (pid == 0) {
        sleep_ms(1300);
        child_done = 1;
        _exit(0);
    }
    check(rang && !rang_during, "a signal's handler runs after the child is done");
    reap(pid, 0);
    signal(SIGALRM, SIG_DFL);

    // The child killed instead.
    pid = vfork();
    if (pid == 0) {
        kill(getpid(), SIGKILL);
        _exit(0);
    }
    status = reap(pid, 0);
    check(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL, "a child that's killed lets the parent go on");

    // The parent killed: the child, in what was its memory, goes on.
    pipe(fds);
    pid = fork();
    if (pid == 0) {
        pid_t parent = getpid();
        if (vfork() == 0) {
            kill(parent, SIGKILL);
            sleep_ms(100);
            shared = 5;
            write(fds[1], "k", 1);
            _exit(0);
        }
        _exit(1);
    }
    status = reap(pid, 0);
    c = 0;
    read(fds[0], &c, 1);
    check(WIFSIGNALED(status) && c == 'k', "a parent that's killed: the child goes on");
    close(fds[0]);
    close(fds[1]);

    // clone with CLONE_VM alone: shared, and no waiting.
    static char stack[16384] __attribute__((aligned(16)));
    shared = 0;
    start = now_ms();
    pid = clone(sharing_child, stack + sizeof stack, CLONE_VM | SIGCHLD, NULL);
    int at_once = shared;
    status = reap(pid, 0);
    check(at_once == 0 && shared == 77 && WIFEXITED(status) && WEXITSTATUS(status) == 5, "clone with CLONE_VM: memory shared, no waiting");

    // Another thread of the parent's isn't held up.
    volatile int stop = 0;
    pthread_t t;
    void *turns = NULL;
    pthread_create(&t, NULL, spin_thread, (void *)&stop);
    pid = vfork();
    if (pid == 0) {
        sleep_ms(100);
        execv(self, later);
        _exit(1);
    }
    kill(pid, SIGKILL);
    reap(pid, 0);
    stop = 1;
    pthread_join(t, &turns);
    check((long)turns > 1000, "the parent's other threads run on");

    // posix_spawn is built on it.
    char *args[] = {(char *)self, "--exit", "12", NULL};
    int made = posix_spawn(&pid, self, NULL, NULL, args, environ);
    status = made == 0 ? reap(pid, 0) : -1;
    check(made == 0 && WIFEXITED(status) && WEXITSTATUS(status) == 12, "posix_spawn");
    check(posix_spawn(&pid, "/no/such/program", NULL, NULL, args, environ) == ENOENT, "...of what isn't there: ENOENT");

    int ok = 1;
    for (int i = 0; i < 200; i++) {
        volatile int note = 0;
        pid = vfork();
        if (pid == 0) {
            if (i % 4 == 0) execv(self, args);
            note = i + 1;
            _exit(3);
        }
        status = reap(pid, 0);
        ok &= i % 4 == 0 ? WEXITSTATUS(status) == 12 : note == i + 1 && WEXITSTATUS(status) == 3;
    }
    check(ok, "200 of them");
}

// The status a process with several threads ends with: exit_group's,
// however its other threads were ending at the time.

static volatile int let_go;
static void *ending_thread(void *arg) {
    while (!let_go) sched_yield();
    return arg;
}

static void status_part(void) {
    check(sched_yield() == 0, "sched_yield");
    int right = 0;
    for (int i = 0; i < 300; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            pthread_t threads[6];
            // It fails if threads that ended are never cleaned up.
            for (int t = 0; t < 6; t++)
                if (pthread_create(&threads[t], NULL, ending_thread, NULL) != 0) _exit(99);
            let_go = 1;
            // Out at a different moment of their ending each time.
            for (int t = 0; t < i % 7; t++) pthread_join(threads[t], NULL);
            _exit(7);
        }
        int status = reap(pid, 0);
        right += WIFEXITED(status) && WEXITSTATUS(status) == 7;
    }
    if (right != 300) printf("proctest: %d of 300 right\n", right);
    check(right == 300, "_exit(7) while other threads end: 7, 300 times");
}

// ---- Many at once.

static void *add_one(void *counter) {
    __atomic_add_fetch((int *)counter, 1, __ATOMIC_SEQ_CST);
    usleep(300000);
    return NULL;
}

static void many_part(void) {
    // 150 processes, all there at the same time: each says so, then waits
    // for the pipe to close.
    int ready[2], go[2];
    pipe(ready), pipe(go);
    int made = 0;
    for (int i = 0; i < 150; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            close(go[1]);
            write(ready[1], "x", 1);
            char c;
            read(go[0], &c, 1);
            _exit(i % 100);
        }
        if (pid > 0) made++;
    }
    check(made == 150, "150 processes at once");
    int here = 0;
    char buf[200];
    while (here < made) here += read(ready[0], buf, sizeof buf);
    close(go[0]), close(go[1]);
    int sum = 0, ended = 0, status;
    while (wait(&status) > 0) ended++, sum += WEXITSTATUS(status);
    check(ended == 150 && sum == 4950 + 1225, "...and each one's exit status arrives");
    close(ready[0]), close(ready[1]);

    // 150 threads in one process.
    static int counter;
    static pthread_t threads[150];
    pthread_attr_t small;
    pthread_attr_init(&small);
    pthread_attr_setstacksize(&small, 32768);
    made = 0;
    for (int i = 0; i < 150; i++) made += pthread_create(&threads[i], &small, add_one, &counter) == 0;
    check(made == 150, "150 threads at once");
    for (int i = 0; i < made; i++) pthread_join(threads[i], NULL);
    check(counter == 150, "...and all of them ran");
}

// ---- More than there's room for.

// Fork up to 400 processes that wait for a pipe to close; how many there
// were, all collected again. `*error` is what stopped it, or 0.
static int fill(int *error) {
    int go[2], made = 0;
    pipe(go);
    *error = 0;
    while (made < 400) {
        pid_t pid = fork();
        if (pid == 0) {
            close(go[1]);
            char c;
            read(go[0], &c, 1);
            _exit(0);
        }
        if (pid < 0) {
            *error = errno;
            break;
        }
        made++;
    }
    close(go[0]), close(go[1]);
    int ended = 0;
    while (wait(NULL) > 0) ended++;
    return ended == made ? made : -1;
}

static void full_part(void) {
    int first_error, error, first = fill(&first_error), same = 1;
    printf("    %d processes, then %s\n", first, first_error ? strerror(first_error) : "no more wanted");
    check(first >= 100 && (first_error == 0 || first_error == EAGAIN || first_error == ENOMEM), "fork fails cleanly when there's no room, if ever");
    for (int i = 0; i < 4; i++) {
        int again = fill(&error);
        if (again < first - 2) same = 0, printf("    only %d the next time\n", again);
    }
    check(same, "...and there's as much room again afterwards");
}

// What /proc/<pid>/`name` leads to.
static int leads(int pid, const char *name, const char *want) {
    char path[64], to[4096];
    if (pid) snprintf(path, sizeof path, "/proc/%d/%s", pid, name);
    else snprintf(path, sizeof path, "/proc/self/%s", name);
    ssize_t n = readlink(path, to, sizeof to - 1);
    if (n < 0) return 0;
    to[n] = 0;
    return strcmp(to, want) == 0;
}

static void *thread_leads(void *want) { return (void *)(long)leads(0, "exe", want); }

// /proc/<pid>/exe and cwd: how a program finds out where it is.
static void exe_part(void) {
    char me[4096], was[4096], first[4] = "";
    struct stat a, b;
    check(realpath(self, me) != NULL && getcwd(was, sizeof was) != NULL, "exe: who and where this is");
    check(leads(0, "exe", me) && leads(getpid(), "exe", me), "/proc/self/exe is this program");
    check(lstat("/proc/self/exe", &a) == 0 && S_ISLNK(a.st_mode), "...a link");
    check(stat("/proc/self/exe", &a) == 0 && stat(me, &b) == 0 && a.st_ino == b.st_ino, "...that leads to the file");
    int fd = open("/proc/self/exe", O_RDONLY);
    check(read(fd, first, 4) == 4 && memcmp(first, "\177ELF", 4) == 0, "...which opens");
    close(fd);
    pthread_t thread;
    void *right = NULL;
    pthread_create(&thread, NULL, thread_leads, me);
    pthread_join(thread, &right);
    check(right != NULL, "the same in a thread");
    int status, pid = fork();
    if (pid == 0) _exit(!leads(0, "exe", me));
    check(waitpid(pid, &status, 0) == pid && status == 0, "...and a fork child");
    unlink("/tmp/exe.link");
    check(symlink(me, "/tmp/exe.link") == 0, "a link to this program");
    if ((pid = fork()) == 0) {
        execl("/tmp/exe.link", "another name", "--exe", me, NULL);
        _exit(9);
    }
    check(waitpid(pid, &status, 0) == pid && status == 0, "...runs as the file it leads to");
    unlink("/tmp/exe.link");
    check(leads(0, "cwd", was) && chdir("/tmp") == 0 && leads(0, "cwd", "/tmp") && chdir(was) == 0, "/proc/self/cwd is where it is");
}

int main(int argc, char **argv) {
    if (argc == 3 && strcmp(argv[1], "--exe") == 0) return !leads(0, "exe", argv[2]);
    if (argc == 3 && strcmp(argv[1], "--sleep") == 0) {
        sleep_ms(atoi(argv[2]));
        return 6;
    }
    self = argv[0];
    if (argc == 3 && strcmp(argv[1], "--exit") == 0) return atoi(argv[2]);
    if (argc == 3 && strcmp(argv[1], "--signal-ready") == 0) {
        char c = 1;
        write(atoi(argv[2]), &c, 1);
        for (;;) pause();
    }
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"exec", exec_part},       {"execrace", execrace_part}, {"setpgid", setpgid_part},
        {"setsid", setsid_part},   {"futex", futex_part},       {"orphan", orphan_part},
        {"clone", clone_part},     {"zombie", zombie_part},     {"vfork", vfork_part},
        {"status", status_part},     {"many", many_part},         {"full", full_part},
        {"exe", exe_part},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    if (failures == 0) printf("proctest: OK\n");
    return failures != 0;
}
