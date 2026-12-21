// signaltest: the signal fixes from the first audit (crashes_audit_1.md).
// Handlers read and change the interrupted context through ucontext_t,
// CPU faults reach handlers with the right signal and
// siginfo, SA_RESTART restarts read and wait, children of a parent that
// ignores SIGCHLD are reaped at once, a handler starts with a clean FPU,
// sigaltstack works (a stack overflow is caught on it), siginfo names the
// sender, the argument checks, and stopping and continuing: a process that
// stops itself, with nothing else to wake it, runs on after SIGCONT. Prints one line per check and
// "signaltest: OK" if every one passed; `signaltest NAME` runs one part.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("signaltest: %-52s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static void on(int sig, void (*action)(int, siginfo_t *, void *), int flags) {
    struct sigaction sa = {0};
    sa.sa_sigaction = action;
    sa.sa_flags = SA_SIGINFO | flags;
    sigaction(sig, &sa, NULL);
}

static void deflt(int sig) { signal(sig, SIG_DFL); }

// ---- ucontext: the interrupted registers and mask, read and changed ----

extern char fault_insn[], fault_after[], ill_insn[], ill_after[], div_insn[], div_after[];

__attribute__((noinline)) static void touch_16(void) {
    __asm__ volatile("movq $16, %%rax\n"
                     ".globl fault_insn\nfault_insn: movl $1, (%%rax)\n"
                     ".globl fault_after\nfault_after:\n" ::: "rax", "memory");
}

__attribute__((noinline)) static void run_ud2(void) {
    __asm__ volatile(".globl ill_insn\nill_insn: ud2\n.globl ill_after\nill_after:\n");
}

__attribute__((noinline)) static void divide_by_zero(void) {
    __asm__ volatile("xorl %%edx, %%edx\nxorl %%ecx, %%ecx\nmovl $1, %%eax\n"
                     ".globl div_insn\ndiv_insn: divl %%ecx\n.globl div_after\ndiv_after:\n" ::: "eax", "ecx", "edx");
}

static volatile int got_sig, got_code;
static volatile uintptr_t got_addr, got_rip;

// Records what arrived and moves RIP to `resume` (from the fault site).
static char *resume;
static void fault_handler(int sig, siginfo_t *si, void *ucv) {
    ucontext_t *uc = ucv;
    got_sig = sig;
    got_code = si->si_code;
    got_addr = (uintptr_t)si->si_addr;
    got_rip = uc->uc_mcontext.gregs[REG_RIP];
    uc->uc_mcontext.gregs[REG_RIP] = (greg_t)resume;
}

static void mask_handler(int sig, siginfo_t *si, void *ucv) {
    (void)sig; (void)si;
    sigaddset(&((ucontext_t *)ucv)->uc_sigmask, SIGUSR2);  // blocked once it returns
}

static void ucontext_part(void) {
    on(SIGSEGV, fault_handler, 0);
    resume = fault_after;
    got_sig = 0;
    touch_16();
    check(got_sig == SIGSEGV && got_rip == (uintptr_t)fault_insn, "SIGSEGV handler sees the faulting RIP in gregs");
    check(got_addr == 16 && got_code == SEGV_MAPERR, "si_addr is the address, SEGV_MAPERR");
    check(1, "and setting gregs[REG_RIP] resumes past the fault");
    deflt(SIGSEGV);

    on(SIGUSR1, mask_handler, 0);
    sigset_t none, now;
    sigemptyset(&none);
    sigprocmask(SIG_SETMASK, &none, NULL);
    raise(SIGUSR1);
    sigprocmask(SIG_SETMASK, NULL, &now);
    check(sigismember(&now, SIGUSR2), "a handler's change to uc_sigmask takes effect");
    sigprocmask(SIG_SETMASK, &none, NULL);
    deflt(SIGUSR1);
}

// ---- CPU faults: the right signal, to a handler or as the cause of death ----

static int death_of(void (*body)(void)) {
    pid_t pid = fork();
    if (pid == 0) {
        body();
        _exit(0);
    }
    int status;
    waitpid(pid, &status, 0);
    return WIFSIGNALED(status) ? WTERMSIG(status) : -1;
}

static void faults_part(void) {
    on(SIGFPE, fault_handler, 0);
    resume = div_after;
    got_sig = 0;
    divide_by_zero();
    check(got_sig == SIGFPE && got_code == FPE_INTDIV && got_rip == (uintptr_t)div_insn,
          "divide by zero: SIGFPE, FPE_INTDIV, to the handler");
    deflt(SIGFPE);

    on(SIGILL, fault_handler, 0);
    resume = ill_after;
    got_sig = 0;
    run_ud2();
    check(got_sig == SIGILL && got_code == ILL_ILLOPN && got_addr == (uintptr_t)ill_insn,
          "ud2: SIGILL, ILL_ILLOPN, at the instruction");
    deflt(SIGILL);

    check(death_of(divide_by_zero) == SIGFPE, "unhandled divide by zero kills with SIGFPE");
    check(death_of(run_ud2) == SIGILL, "unhandled ud2 kills with SIGILL");
    check(death_of(touch_16) == SIGSEGV, "unhandled bad access kills with SIGSEGV");

    // A fault signal that's blocked or ignored still kills: it can't wait.
    pid_t pid = fork();
    if (pid == 0) {
        signal(SIGSEGV, SIG_IGN);
        touch_16();
        _exit(0);
    }
    int status;
    waitpid(pid, &status, 0);
    check(WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV, "an ignored SIGSEGV from a fault still kills");
}

// ---- SA_RESTART ----

static volatile int handled;
static void count_handler(int sig, siginfo_t *si, void *uc) { (void)sig; (void)si; (void)uc; handled++; }

// A child signals us after 50 ms, then (after 150 ms) writes a byte or
// exits with 5. Returns read's or waitpid's result and errno.
static void interrupted_call(int restart, int use_wait, long *result, int *error) {
    on(SIGUSR1, count_handler, restart ? SA_RESTART : 0);
    handled = 0;
    int p[2];
    pipe(p);
    pid_t parent = getpid();
    pid_t pid = fork();
    if (pid == 0) {
        usleep(50000);
        kill(parent, SIGUSR1);
        usleep(150000);
        write(p[1], "z", 1);
        _exit(5);
    }
    char c;
    int status;
    errno = 0;
    *result = use_wait ? waitpid(pid, &status, 0) : read(p[0], &c, 1);
    *error = errno;
    if (use_wait && *result == pid) *result = WEXITSTATUS(status) == 5 ? pid : -2;
    waitpid(pid, NULL, 0);
    close(p[0]);
    close(p[1]);
    deflt(SIGUSR1);
}

static void restart_part(void) {
    long r;
    int e;
    interrupted_call(1, 0, &r, &e);
    check(r == 1 && handled == 1, "SA_RESTART: read carries on after the handler");
    interrupted_call(0, 0, &r, &e);
    check(r == -1 && e == EINTR && handled == 1, "without SA_RESTART: read gives EINTR");
    interrupted_call(1, 1, &r, &e);
    check(r > 0 && handled == 1, "SA_RESTART: waitpid carries on after the handler");
    interrupted_call(0, 1, &r, &e);
    check(r == -1 && e == EINTR && handled == 1, "without SA_RESTART: waitpid gives EINTR");
}

// ---- children reaped at once when SIGCHLD is ignored ----

static void reap_part(void) {
    signal(SIGCHLD, SIG_IGN);
    for (int i = 0; i < 80; i++) {  // more than Velora's table of exit records
        pid_t pid = fork();
        if (pid == 0) _exit(0);
        usleep(2000);
    }
    usleep(100000);
    errno = 0;
    pid_t r = wait(NULL);
    check(r == -1 && errno == ECHILD, "SIGCHLD ignored: children reaped, wait gives ECHILD");
    deflt(SIGCHLD);
    pid_t pid = fork();
    if (pid == 0) _exit(3);
    int status = 0;
    check(waitpid(pid, &status, 0) == pid && WEXITSTATUS(status) == 3, "and a later child's status is kept again");

    struct sigaction sa = {0};
    sa.sa_handler = SIG_DFL;
    sa.sa_flags = SA_NOCLDWAIT;
    sigaction(SIGCHLD, &sa, NULL);
    pid = fork();
    if (pid == 0) _exit(0);
    usleep(50000);
    errno = 0;
    r = wait(NULL);
    check(r == -1 && errno == ECHILD, "SA_NOCLDWAIT: reaped too");
    deflt(SIGCHLD);
}

// ---- a clean FPU state for the handler ----

static volatile unsigned handler_mxcsr;
static void mxcsr_handler(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)si; (void)uc;
    unsigned m;
    __asm__ volatile("stmxcsr %0" : "=m"(m));
    handler_mxcsr = m;
    m |= 0x6000;  // round toward zero, in the handler only
    __asm__ volatile("ldmxcsr %0" ::"m"(m));
}

static void fpu_part(void) {
    on(SIGUSR1, mxcsr_handler, 0);
    unsigned mine = 0x1F80 | 0x8000, after;  // flush to zero
    __asm__ volatile("ldmxcsr %0" ::"m"(mine));
    raise(SIGUSR1);
    __asm__ volatile("stmxcsr %0" : "=m"(after));
    check(handler_mxcsr == 0x1F80, "a handler starts with the default MXCSR");
    check(after == mine, "and the program's own comes back after it");
    unsigned dflt = 0x1F80;
    __asm__ volatile("ldmxcsr %0" ::"m"(dflt));
    deflt(SIGUSR1);
}

// ---- sigaltstack ----

static char alt[64 * 1024];
static volatile int on_alt, nested_flags, nested_change;
static void alt_handler(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)si; (void)uc;
    char here;
    on_alt = &here > alt && &here < alt + sizeof alt;
    stack_t now, again = {alt, 0, sizeof alt};
    sigaltstack(NULL, &now);
    nested_flags = now.ss_flags;
    nested_change = sigaltstack(&again, NULL) == -1 ? errno : 0;
}

static void overflow_handler(int sig) { (void)sig; _exit(42); }
#pragma GCC diagnostic ignored "-Winfinite-recursion"
static int depth(int n) {
    volatile char pad[512];
    pad[0] = (char)n;
    return depth(n + 1) + pad[0];
}

static void altstack_part(void) {
    stack_t old;
    check(sigaltstack(NULL, &old) == 0 && old.ss_flags == SS_DISABLE, "no alternate stack at first: SS_DISABLE");
    stack_t small = {alt, 0, 1024};
    check(sigaltstack(&small, NULL) == -1 && errno == ENOMEM, "one under MINSIGSTKSZ: ENOMEM");
    stack_t ss = {alt, 0, sizeof alt};
    check(sigaltstack(&ss, NULL) == 0, "set an alternate stack");
    on(SIGUSR2, alt_handler, SA_ONSTACK);
    raise(SIGUSR2);
    check(on_alt, "an SA_ONSTACK handler runs on it");
    check(nested_flags == SS_ONSTACK, "sigaltstack there reports SS_ONSTACK");
    check(nested_change == EPERM, "and changing it there is EPERM");
    stack_t off = {NULL, SS_DISABLE, 0};
    sigaltstack(&off, NULL);
    sigaltstack(NULL, &old);
    check(old.ss_flags == SS_DISABLE, "SS_DISABLE removes it");
    deflt(SIGUSR2);

    pid_t pid = fork();
    if (pid == 0) {
        sigaltstack(&ss, NULL);
        struct sigaction sa = {0};
        sa.sa_handler = overflow_handler;
        sa.sa_flags = SA_ONSTACK;
        sigaction(SIGSEGV, &sa, NULL);
        depth(0);
        _exit(0);
    }
    int status;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 42, "a stack overflow is caught on the alternate stack");
}

// ---- siginfo names the sender ----

static volatile int info_code, info_pid, info_status;
static void info_handler(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    info_code = si->si_code;
    info_pid = si->si_pid;
    info_status = si->si_status;
}

static void siginfo_part(void) {
    on(SIGUSR1, info_handler, 0);
    kill(getpid(), SIGUSR1);
    check(info_code == SI_USER && info_pid == getpid(), "kill: SI_USER with the sender's pid");
    syscall(SYS_tgkill, getpid(), gettid(), SIGUSR1);
    check(info_code == SI_TKILL && info_pid == getpid(), "tgkill: SI_TKILL with the sender's pid");
    deflt(SIGUSR1);

    on(SIGCHLD, info_handler, 0);
    info_code = 0;
    pid_t pid = fork();
    if (pid == 0) _exit(7);
    waitpid(pid, NULL, 0);
    check(info_code == CLD_EXITED && info_pid == pid && info_status == 7, "SIGCHLD: CLD_EXITED, the child's pid and status");
    pid = fork();
    if (pid == 0) {
        pause();
        _exit(0);
    }
    usleep(20000);
    kill(pid, SIGTERM);
    waitpid(pid, NULL, 0);
    check(info_code == CLD_KILLED && info_pid == pid && info_status == SIGTERM, "SIGCHLD: CLD_KILLED and the signal");
    deflt(SIGCHLD);
}

// ---- argument checks and ignored signals ----

static void checks_part(void) {
    sigset_t set;
    long r = syscall(SYS_rt_sigprocmask, SIG_BLOCK, NULL, &set, 4);
    check(r == -1 && errno == EINVAL, "rt_sigprocmask with sigsetsize 4: EINVAL");
    struct { void *handler; unsigned long flags; void *restorer; unsigned long mask; } act = {0};
    r = syscall(SYS_rt_sigaction, SIGUSR1, NULL, &act, 16);
    check(r == -1 && errno == EINVAL, "rt_sigaction with sigsetsize 16: EINVAL");

    // A blocked signal waits; making it ignored throws it away.
    sigset_t usr1, pending;
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGWINCH);
    sigprocmask(SIG_BLOCK, &usr1, NULL);
    on(SIGWINCH, count_handler, 0);
    kill(getpid(), SIGWINCH);
    sigpending(&pending);
    int was = sigismember(&pending, SIGWINCH);
    deflt(SIGWINCH);  // SIGWINCH's default is to ignore it
    sigpending(&pending);
    check(was && !sigismember(&pending, SIGWINCH), "SIG_DFL for SIGWINCH drops it while blocked and pending");
    sigprocmask(SIG_UNBLOCK, &usr1, NULL);

    // kill(-1, 0): there are other processes to signal.
    check(kill(-1, 0) == 0, "kill(-1, 0) succeeds");
}

// ---- stop: stop signals and SIGCONT. A process that stops itself
//      (kill(getpid()), kill(0) on its own group, raise, SIGTSTP) is
//      seen stopped by its parent, doesn't run while stopped, and runs
//      on after SIGCONT, which wakes it even though SIGCONT is ignored by
//      default; WCONTINUED reports it; a handler for SIGCONT runs; every
//      thread of the process stops and continues ----

// waitpid that gives up after about 3 seconds: -2 if the child hadn't
// changed state by then.
static int wait_for(pid_t pid, int *status, int flags) {
    for (int i = 0; i < 300; i++) {
        int r = waitpid(pid, status, flags | WNOHANG);
        if (r != 0) return r;
        usleep(10000);
    }
    return -2;
}

static int stop_pipe[2], go_pipe[2];
static volatile sig_atomic_t cont_seen;
static void on_cont(int sig) { (void)sig; cont_seen = 1; }

static void *stop_reader(void *arg) {
    (void)arg;
    char c;
    return read(stop_pipe[0], &c, 1) == 1 && c == 'g' ? (void *)1 : NULL;
}

// The child for one way of stopping: stops itself, then once continued
// writes "r" to the pipe and exits 7 (or 8 if a check inside failed),
// once the parent says go: if it exited at once, its parent's wait could
// see the exit before the continue, which then isn't reported.
static void stop_child(int how) {
    switch (how) {
    case 0: kill(getpid(), SIGSTOP); break;
    case 1: setpgid(0, 0); kill(0, SIGSTOP); break;
    case 2: raise(SIGSTOP); break;
    case 3: kill(getpid(), SIGTSTP); break;
    case 4: {
        signal(SIGCONT, on_cont);
        kill(getpid(), SIGSTOP);
        if (!cont_seen) _exit(8);
        break;
    }
    case 5: {
        // Another thread blocked in read when the process stops: it
        // stops too, and both run on.
        pthread_t t;
        pthread_create(&t, NULL, stop_reader, NULL);
        usleep(50000);
        kill(getpid(), SIGSTOP);
        write(stop_pipe[1], "g", 1);
        void *ok;
        pthread_join(t, &ok);
        if (!ok) _exit(8);
        break;
    }
    }
    write(stop_pipe[1], "r", 1);
    char c;
    read(go_pipe[0], &c, 1);
    _exit(7);
}

static void stop_part(void) {
    static const char *ways[] = {"kill(getpid(), SIGSTOP)", "kill(0, SIGSTOP), own group", "raise(SIGSTOP)",
                                 "kill(getpid(), SIGTSTP)", "SIGSTOP, SIGCONT handled", "SIGSTOP, two threads"};
    char what[100];
    for (int how = 0; how < 6; how++) {
        pipe(stop_pipe);
        pipe(go_pipe);
        pid_t pid = fork();
        if (pid == 0) stop_child(how);
        if (how == 1) setpgid(pid, pid);
        int status = 0;
        int r = wait_for(pid, &status, WUNTRACED);
        int sig = how == 3 ? SIGTSTP : SIGSTOP;
        snprintf(what, sizeof what, "%s: parent sees it stopped", ways[how]);
        check(r == pid && WIFSTOPPED(status) && WSTOPSIG(status) == sig, what);
        // Stopped, it doesn't run: nothing comes down the pipe. (Not
        // with two threads: one of them reads that pipe, and O_NONBLOCK
        // is shared with it.)
        usleep(100000);
        if (how != 5) {
            char c = 0;
            fcntl(stop_pipe[0], F_SETFL, O_NONBLOCK);
            snprintf(what, sizeof what, "%s: doesn't run while stopped", ways[how]);
            check(read(stop_pipe[0], &c, 1) == -1, what);
            fcntl(stop_pipe[0], F_SETFL, 0);
        }
        check(kill(how == 1 ? -pid : pid, SIGCONT) == 0, "SIGCONT sent");
        r = wait_for(pid, &status, WCONTINUED);
        snprintf(what, sizeof what, "%s: WCONTINUED reports it", ways[how]);
        check(r == pid && WIFCONTINUED(status), what);
        write(go_pipe[1], "g", 1);
        r = wait_for(pid, &status, 0);
        snprintf(what, sizeof what, "%s: runs on after SIGCONT", ways[how]);
        check(r == pid && WIFEXITED(status) && WEXITSTATUS(status) == 7, what);
        if (r != pid) {
            kill(pid, SIGKILL);
            waitpid(pid, NULL, 0);
        }
        close(stop_pipe[0]);
        close(stop_pipe[1]);
        close(go_pipe[0]);
        close(go_pipe[1]);
    }
}

// ---- kill(-1): not run on a real Linux machine, where it reaches
//      every process of the user ----

static void killall_part(void) {
    int p[2];
    pipe(p);
    pid_t pid = fork();
    if (pid == 0) {
        sigset_t winch, old;
        sigemptyset(&winch);
        sigaddset(&winch, SIGWINCH);
        sigprocmask(SIG_BLOCK, &winch, &old);
        on(SIGWINCH, count_handler, 0);
        handled = 0;
        write(p[1], "r", 1);  // ready
        sigsuspend(&old);
        write(p[1], handled ? "y" : "n", 1);
        _exit(0);
    }
    char c = 0;
    read(p[0], &c, 1);
    on(SIGWINCH, count_handler, 0);
    handled = 0;
    int r = kill(-1, SIGWINCH);  // SIGWINCH: harmless to anything else
    read(p[0], &c, 1);
    waitpid(pid, NULL, 0);
    check(r == 0 && c == 'y', "kill(-1, sig) reaches another process");
    check(handled == 0, "but not the sender");
    deflt(SIGWINCH);
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"ucontext", ucontext_part}, {"faults", faults_part}, {"restart", restart_part},
        {"reap", reap_part}, {"fpu", fpu_part}, {"altstack", altstack_part},
        {"siginfo", siginfo_part}, {"checks", checks_part}, {"killall", killall_part},
        {"stop", stop_part},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    puts(failures ? "signaltest: FAILED" : "signaltest: OK");
    return failures != 0;
}
