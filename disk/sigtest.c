// sigtest: signal handlers in programs that never make a syscall. Every
// loop here would spin forever if a handler only ran at the next syscall,
// so each gives up after a bound and the check fails instead. Prints one
// line per check and "sigtest: OK" if every one passed.
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("sigtest: %-50s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static volatile int hits;
static volatile int order[4];
static volatile int order_len;

volatile int remaining; // what `registers_survive` waits on

static void on_usr1(int sig) {
    (void)sig;
    hits++;
    remaining--;
}

// Sends `count` SIGUSR1s to `target`, a couple of milliseconds apart, from
// a child process, so they land wherever the target happens to be.
static pid_t send_later(pid_t target, int count) {
    pid_t pid = fork();
    if (pid == 0) {
        usleep(30000);
        for (int i = 0; i < count; i++) {
            kill(target, SIGUSR1);
            usleep(3000);
        }
        _exit(0);
    }
    return pid;
}

// Spin, with known values in every general-purpose register (RCX and R11
// included, which `sysret` can't restore) and in XMM8, until `remaining`
// reaches zero, then check none of them changed. Returns 1 if they all
// held, 0 if one changed or the loop gave up. The loop makes no syscalls,
// so every signal arrives at a timer interrupt. Written out in assembly:
// no compiler would keep its hands off every register.
int registers_survive(void);
__asm__(
    ".text\n"
    ".globl registers_survive\n"
    "registers_survive:\n"
    "  push %rbx\n push %rbp\n push %r12\n push %r13\n push %r14\n push %r15\n"
    "  movabs $0x0b0b0b0b0b0b0b0b, %rbx\n"
    "  movabs $0x0c0c0c0c0c0c0c0c, %rcx\n"
    "  movabs $0x0d0d0d0d0d0d0d0d, %rdx\n"
    "  movabs $0x5151515151515151, %rsi\n"
    "  movabs $0x0d1d1d1d1d1d1d1d, %rdi\n"
    "  movabs $0x0e0e0e0e0e0e0e0e, %rbp\n"
    "  movabs $0x0808080808080808, %r8\n"
    "  movabs $0x0909090909090909, %r9\n"
    "  movabs $0x1010101010101010, %r10\n"
    "  movabs $0x1111111111111111, %r11\n"
    "  movabs $0x1212121212121212, %r12\n"
    "  movabs $0x1313131313131313, %r13\n"
    "  movabs $0x1414141414141414, %r14\n"
    "  movabs $0x1515151515151515, %r15\n"
    "  movq %r15, %xmm8\n"
    "  movabs $4000000000, %rax\n"
    "1: cmpl $0, remaining(%rip)\n"
    "  jle 2f\n"
    "  dec %rax\n"
    "  jnz 1b\n"
    "  jmp 9f\n" // gave up
    "2: movabs $0x0b0b0b0b0b0b0b0b, %rax\n cmp %rax, %rbx\n jne 9f\n"
    "  movabs $0x0c0c0c0c0c0c0c0c, %rax\n cmp %rax, %rcx\n jne 9f\n"
    "  movabs $0x0d0d0d0d0d0d0d0d, %rax\n cmp %rax, %rdx\n jne 9f\n"
    "  movabs $0x5151515151515151, %rax\n cmp %rax, %rsi\n jne 9f\n"
    "  movabs $0x0d1d1d1d1d1d1d1d, %rax\n cmp %rax, %rdi\n jne 9f\n"
    "  movabs $0x0e0e0e0e0e0e0e0e, %rax\n cmp %rax, %rbp\n jne 9f\n"
    "  movabs $0x0808080808080808, %rax\n cmp %rax, %r8\n jne 9f\n"
    "  movabs $0x0909090909090909, %rax\n cmp %rax, %r9\n jne 9f\n"
    "  movabs $0x1010101010101010, %rax\n cmp %rax, %r10\n jne 9f\n"
    "  movabs $0x1111111111111111, %rax\n cmp %rax, %r11\n jne 9f\n"
    "  movabs $0x1212121212121212, %rax\n cmp %rax, %r12\n jne 9f\n"
    "  movabs $0x1313131313131313, %rax\n cmp %rax, %r13\n jne 9f\n"
    "  movabs $0x1414141414141414, %rax\n cmp %rax, %r14\n jne 9f\n"
    "  movabs $0x1515151515151515, %rax\n cmp %rax, %r15\n jne 9f\n"
    "  movq %xmm8, %rax\n cmp %rax, %r15\n jne 9f\n"
    "  mov $1, %eax\n jmp 8f\n"
    "9: xor %eax, %eax\n"
    "8: pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rbp\n pop %rbx\n"
    "  ret\n");

static void on_sender_done(int sig) {
    (void)sig;
    remaining = 0; // no more will come
}

static void on_usr2_in_order(int sig) {
    (void)sig;
    order[order_len++] = 2;
}
static void on_usr1_in_order(int sig) {
    (void)sig;
    order[order_len++] = 1;
    raise(SIGUSR2); // blocked by sa_mask: waits for this handler to return
    order[order_len++] = 3;
}

static volatile int thread_hits;
static void on_usr2_thread(int sig) {
    (void)sig;
    thread_hits++;
}
static volatile int spinner_ready;
static void *spinner(void *arg) {
    (void)arg;
    spinner_ready = 1;
    for (long i = 0; i < 4000000000L && !thread_hits; i++) {}
    return 0;
}

int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, 0);

    // A handler runs in a loop that never makes a syscall.
    pid_t sender = send_later(getpid(), 1);
    for (long i = 0; i < 4000000000L && hits == 0; i++) {}
    waitpid(sender, 0, 0);
    check(hits == 1, "handler runs in a loop with no syscalls");

    // Fifty handlers, landing anywhere, leave every register as it was.
    hits = 0;
    remaining = 50;
    signal(SIGCHLD, on_sender_done);
    sender = send_later(getpid(), 50);
    int intact = registers_survive();
    signal(SIGCHLD, SIG_DFL);
    waitpid(sender, 0, 0);
    // (Two signals sent before it ran again are one, as on Linux: on a busy
    // machine there are fewer.)
    if (hits != 50) printf("sigtest: %d of the 50 signals came\n", hits);
    check(intact && hits >= 25 && hits <= 50, "50 handlers leave all registers and XMM8 intact");

    // A signal the handler's mask holds back arrives as soon as it returns.
    sa.sa_handler = on_usr2_in_order;
    sigaction(SIGUSR2, &sa, 0);
    sa.sa_handler = on_usr1_in_order;
    sigemptyset(&sa.sa_mask);
    sigaddset(&sa.sa_mask, SIGUSR2);
    sigaction(SIGUSR1, &sa, 0);
    sender = send_later(getpid(), 1);
    for (long i = 0; i < 4000000000L && order_len < 3; i++) {}
    waitpid(sender, 0, 0);
    check(order_len == 3 && order[0] == 1 && order[1] == 3 && order[2] == 2, "masked signal delivered on sigreturn");

    // pthread_kill reaches a thread that's busy in a loop.
    sa.sa_handler = on_usr2_thread;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR2, &sa, 0);
    pthread_t t;
    pthread_create(&t, 0, spinner, 0);
    while (!spinner_ready) usleep(1000);
    usleep(20000);
    pthread_kill(t, SIGUSR2);
    pthread_join(t, 0);
    check(thread_hits == 1, "pthread_kill reaches a spinning thread");

    // The default action still ends a spinning process.
    pid_t victim = fork();
    if (victim == 0) {
        for (;;) {}
    }
    usleep(30000);
    kill(victim, SIGINT);
    int status = 0;
    waitpid(victim, &status, 0);
    check(WIFSIGNALED(status) && WTERMSIG(status) == SIGINT, "SIGINT still ends a spinning process");

    printf("sigtest: %s\n", failures ? "FAILED" : "OK");
    return failures != 0;
}
