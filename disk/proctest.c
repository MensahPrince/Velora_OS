// proctest: the process and thread fixes from the first audit
// (processes_audit_1.md). execve from a thread that isn't the leader
// takes the leader's tid and forgets clear_child_tid, two threads calling
// execve at once leave exactly one winner, setpgid's and setsid's
// checks, futex's argument checks, bitsets and wakes that race a signal,
// orphans getting a new parent, clone's flags, exit signal and wait4's
// __WCLONE, and kill finding a zombie. Prints one line per check and
// "proctest: OK" if every one passed; `proctest NAME` runs one part.
//
// Run it by its full path (/proctest): it re-executes itself.
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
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

int main(int argc, char **argv) {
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
        {"clone", clone_part},     {"zombie", zombie_part},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    if (failures == 0) printf("proctest: OK\n");
    return failures != 0;
}
