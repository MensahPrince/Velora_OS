// bare: a program with no C library, for proctest's `exec` part. A C
// library calls set_tid_address as it starts, which would hide what
// execve left in clear_child_tid; this calls nothing it isn't asked to.
//
// `bare LEADER`, run by execve from a thread that isn't its process's
// first: checks the pid is still LEADER and the tid now equals it, then
// puts a word where the old thread's clear_child_tid pointed (proctest's
// STALE_ADDRESS), starts a thread and ends the first one with exit(), so
// whatever clear_child_tid the first thread kept would be cleared then.
// The second thread looks at the word and ends the process with exit
// status bits for what failed: 1 the pid changed, 2 the tid isn't the
// pid, 4 the word was cleared, 8 the word couldn't be mapped.
//
// Built with -nostdlib (build.rs's BARE_PROGRAMS).

#define STALE_ADDRESS 0x500000000L

static long sc(long n, long a, long b, long c, long d, long e) {
    long r;
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = 0;  // mmap's offset
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
    return r;
}

enum { MMAP = 9, NANOSLEEP = 35, CLONE = 56, EXIT = 60, GETPID = 39, GETTID = 186, EXIT_GROUP = 231 };

static int result;
static volatile unsigned *word;

// The second thread, on its own stack.
__attribute__((used)) static void second(void) {
    long ts[2] = {0, 200000000};  // 200 ms: the first thread has exited by then
    sc(NANOSLEEP, (long)ts, 0, 0, 0, 0);
    if (*word != 0x5555) result |= 4;
    sc(EXIT_GROUP, result, 0, 0, 0, 0);
}

__attribute__((used)) static void start(long *sp) {
    char **argv = (char **)(sp + 1);
    long leader = 0;
    for (const char *p = sp[0] > 1 ? argv[1] : ""; *p >= '0' && *p <= '9'; p++) leader = leader * 10 + (*p - '0');
    long pid = sc(GETPID, 0, 0, 0, 0, 0);
    if (pid != leader) result |= 1;
    if (sc(GETTID, 0, 0, 0, 0, 0) != pid) result |= 2;

    // PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS|MAP_FIXED_NOREPLACE
    long page = sc(MMAP, STALE_ADDRESS, 4096, 3, 0x22 | 0x100000, -1);
    if (page != STALE_ADDRESS) sc(EXIT_GROUP, result | 8, 0, 0, 0, 0);
    word = (volatile unsigned *)page;
    *word = 0x5555;

    long stack = sc(MMAP, 0, 65536, 3, 0x22, -1);
    // CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD
    long flags = 0x100 | 0x200 | 0x400 | 0x800 | 0x10000;
    long r;
    __asm__ volatile(
        "syscall\n"
        "test %%rax, %%rax\n"
        "jnz 1f\n"
        "call second\n"
        "1:\n"
        : "=a"(r)
        : "a"((long)CLONE), "D"(flags), "S"(stack + 65536 - 16), "d"(0L)
        : "rcx", "r8", "r9", "r10", "r11", "memory");
    (void)r;
    sc(EXIT, 0, 0, 0, 0, 0);  // just this thread
    for (;;) {}
}

__asm__(".globl _start\n"
        "_start:\n"
        "mov %rsp, %rdi\n"
        "and $-16, %rsp\n"
        "call start\n"
        "hlt\n");
