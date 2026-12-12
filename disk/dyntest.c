// dyntest: checks position-independent and dynamically linked programs.
// Built three ways by build.rs: `dyntest` (dynamic, fixed address),
// `dynpie` (dynamic, position-independent) and `piestatic` (static-PIE,
// libvt linked in, no dlopen). The dynamic ones run under musl's dynamic
// linker, /lib/ld-musl-x86_64.so.1, which the kernel loads alongside
// them, and find libvt.so and libvt2.so in /lib.
#define _GNU_SOURCE
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/wait.h>
#include <unistd.h>
#ifndef STATIC
#include <dlfcn.h>
#endif

int vt_add(int a, int b);
const char *vt_name(void);
int vt_tls_inc(void);
extern int vt_ready;

static int failures;

static void check(int ok, const char *what) {
    printf("%s: %-46s %s\n", KIND, what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static void *thread_tls(void *arg) {
    (void)arg;
    // A new thread's copy of the library's TLS starts at zero.
    return (void *)(long)(vt_tls_inc() == 1 && vt_tls_inc() == 2);
}

int main(int argc, char **argv) {
    if (argc > 1) return 7; // run again by the fork-and-execve check
    unsigned long here = (unsigned long)&main;
    unsigned long base = getauxval(AT_BASE);
    printf("%s: main at %#lx, interpreter at %#lx\n", KIND, here, base);
#if defined(PIE)
    check(here >= 0x555555550000UL && here < 0x600000000000UL, "loaded at the PIE base");
#else
    check(here < 0x1000000UL, "loaded at its fixed address");
#endif
#ifdef STATIC
    check(base == 0, "no interpreter");
#else
    check(base == 0x7f4000000000UL, "interpreter loaded at its base");
#endif
    check(vt_add(2, 3) == 5, "calls into libvt");
    check(vt_ready == 1, "libvt's constructor ran");
    check(strcmp(vt_name(), "libvt") == 0, "libvt's data relocations");
    check(vt_tls_inc() == 1 && vt_tls_inc() == 2, "libvt's thread-local variable");
    pthread_t t;
    void *ok = 0;
    check(pthread_create(&t, 0, thread_tls, 0) == 0 && pthread_join(t, &ok) == 0 && ok, "...fresh in a new thread");

    char *big = malloc(1 << 20);
    check(big && (memset(big, 7, 1 << 20), big[12345] == 7), "malloc of 1 MiB");
    free(big);

#ifndef STATIC
    void *lib = dlopen("libvt2.so", RTLD_NOW);
    int (*mul)(int, int) = lib ? (int (*)(int, int))dlsym(lib, "vt2_mul") : 0;
    check(mul && mul(6, 7) == 42, "dlopen and dlsym of libvt2.so");
    if (!lib) printf("%s: dlerror: %s\n", KIND, dlerror());
#endif

    pid_t pid = fork();
    if (pid == 0) {
        execl(argv[0], argv[0], "child", (char *)0);
        _exit(9);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 7, "fork and execve of itself");

    printf("%s: %s\n", KIND, failures ? "FAILED" : "OK");
    return failures != 0;
}
