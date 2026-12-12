// threadtest: checks POSIX threads (clone with CLONE_THREAD, futex,
// set_tid_address, tgkill, exit vs exit_group). Prints one line per
// check and "threadtest: OK" if every one passed.
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("threadtest: %-46s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static long gettid_(void) { return syscall(SYS_gettid); }

// --- a mutex under contention
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static long counter;
static __thread int mine; // each thread's own

static void *count_up(void *arg) {
    mine = (int)(long)arg;
    for (int i = 0; i < 20000; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    return (void *)(long)(mine * 10); // each saw only its own `mine`
}

// --- identity
static pid_t seen_pid;
static long seen_tid;
static void *who(void *arg) {
    (void)arg;
    seen_pid = getpid();
    seen_tid = gettid_();
    return 0;
}

// --- a condition variable handshake
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static int stage;
static void *ping(void *arg) {
    (void)arg;
    for (int round = 0; round < 100; round++) {
        pthread_mutex_lock(&lock);
        while (stage % 2 == 0) pthread_cond_wait(&cond, &lock);
        stage++;
        pthread_cond_broadcast(&cond);
        pthread_mutex_unlock(&lock);
    }
    return 0;
}

static void *nothing(void *arg) { return arg; }

// --- detached
static volatile int detached_ran;
static void *detached(void *arg) {
    (void)arg;
    detached_ran = 1;
    return 0;
}

// --- memory from several threads at once
static void *allocate(void *arg) {
    long id = (long)arg;
    for (int round = 0; round < 20; round++) {
        size_t size = 200000 + id * 1000; // past musl's mmap threshold
        unsigned char *p = malloc(size);
        if (!p) return (void *)1;
        memset(p, (int)id, size);
        for (size_t i = 0; i < size; i += 4096)
            if (p[i] != (unsigned char)id) return (void *)1;
        free(p);
    }
    return 0;
}

// --- blocking in a syscall
static int pipe_fds[2];
static void *reader(void *arg) {
    (void)arg;
    char c = 0;
    read(pipe_fds[0], &c, 1);
    return (void *)(long)c;
}

// --- a signal for one thread
static volatile long handled_by;
static void on_usr1(int sig) {
    (void)sig;
    handled_by = gettid_();
}
static volatile int target_ready;
static volatile long target_tid;
static void *target(void *arg) {
    (void)arg;
    target_tid = gettid_();
    target_ready = 1;
    while (!handled_by) usleep(1000);
    return 0;
}

// --- for the child processes below
static void *exit_three(void *arg) {
    (void)arg;
    usleep(20000);
    exit(3); // ends the whole process, main thread included
}
static void *exit_five_later(void *arg) {
    (void)arg;
    usleep(20000);
    exit(5); // the main thread has already gone
}
static void *sleeper(void *arg) {
    (void)arg;
    for (;;) sleep(1);
}

static int child_status(pid_t pid) {
    int status = -1;
    waitpid(pid, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1000 + status;
}

// `threadtest spin`: three threads busy-looping with no syscalls, and the
// main thread printing a count once a second, for trying job control
// (Ctrl+Z, fg, Ctrl+C) and ps on a process with threads by hand.
static volatile unsigned long spins[3];
static void *spin(void *arg) {
    volatile unsigned long *mine_ = &spins[(long)arg];
    for (;;) (*mine_)++;
}

int main(int argc, char **argv) {
    pthread_t t[8];
    if (argc > 1 && strcmp(argv[1], "spin") == 0) {
        for (long i = 0; i < 3; i++) pthread_create(&t[i], 0, spin, (void *)i);
        for (int second = 1;; second++) {
            sleep(1);
            printf("threadtest: %d s, spinning %s\n", second, spins[0] && spins[1] && spins[2] ? "in all 3 threads" : "?");
            fflush(stdout);
        }
    }

    // Contention: four threads, one mutex.
    for (long i = 0; i < 4; i++) pthread_create(&t[i], 0, count_up, (void *)(i + 1));
    int tls_ok = 1;
    for (long i = 0; i < 4; i++) {
        void *result;
        pthread_join(t[i], &result);
        if ((long)result != (i + 1) * 10) tls_ok = 0;
    }
    check(counter == 80000, "mutex keeps 4 threads' counts exact");
    check(tls_ok && mine == 0, "thread-local variables are per thread");

    pthread_create(&t[0], 0, who, 0);
    pthread_join(t[0], 0);
    check(seen_pid == getpid() && seen_tid != gettid_() && seen_tid > 0, "same getpid, different gettid");

    pthread_create(&t[0], 0, ping, 0);
    for (int round = 0; round < 100; round++) {
        pthread_mutex_lock(&lock);
        stage++;
        pthread_cond_broadcast(&cond);
        while (stage % 2 == 1) pthread_cond_wait(&cond, &lock);
        pthread_mutex_unlock(&lock);
    }
    pthread_join(t[0], 0);
    check(stage == 200, "condition variable ping-pong");

    int cycles_ok = 1;
    for (long i = 0; i < 60; i++) {
        void *result = 0;
        if (pthread_create(&t[0], 0, nothing, (void *)i) != 0 || pthread_join(t[0], &result) != 0 || (long)result != i)
            cycles_ok = 0;
    }
    check(cycles_ok, "60 threads created and joined in turn");

    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    pthread_create(&t[0], &attr, detached, 0);
    for (int i = 0; i < 100 && !detached_ran; i++) usleep(1000);
    check(detached_ran, "detached thread runs");

    int memory_ok = 1;
    for (long i = 0; i < 4; i++) pthread_create(&t[i], 0, allocate, (void *)(i + 1));
    for (int i = 0; i < 4; i++) {
        void *result;
        pthread_join(t[i], &result);
        if (result) memory_ok = 0;
    }
    check(memory_ok, "malloc/mmap from 4 threads at once");

    pipe(pipe_fds);
    pthread_create(&t[0], 0, reader, 0);
    usleep(20000);
    write(pipe_fds[1], "z", 1);
    void *got;
    pthread_join(t[0], &got);
    check((long)got == 'z', "thread blocked in read() wakes on data");

    signal(SIGUSR1, on_usr1);
    pthread_create(&t[0], 0, target, 0);
    while (!target_ready) usleep(1000);
    pthread_kill(t[0], SIGUSR1);
    pthread_join(t[0], 0);
    check(handled_by == target_tid, "pthread_kill runs the handler in that thread");

    // fork from a process with threads: the child has one thread.
    pthread_create(&t[0], 0, sleeper, 0);
    pid_t pid = fork();
    if (pid == 0) _exit(getpid() != 0 ? 7 : 0);
    check(child_status(pid) == 7, "fork from a threaded process");

    // exit() from a thread ends the process.
    pid = fork();
    if (pid == 0) {
        pthread_create(&t[0], 0, exit_three, 0);
        for (;;) pause();
    }
    check(child_status(pid) == 3, "exit() in a thread ends the whole process");

    // The main thread leaving (pthread_exit) doesn't end the process.
    pid = fork();
    if (pid == 0) {
        pthread_create(&t[0], 0, exit_five_later, 0);
        pthread_exit(0);
    }
    check(child_status(pid) == 5, "process outlives its main thread");

    // execve with other threads running: they're ended first.
    pid = fork();
    if (pid == 0) {
        pthread_create(&t[0], 0, sleeper, 0);
        pthread_create(&t[1], 0, sleeper, 0);
        usleep(10000);
        char *argv[] = {"busybox", "true", 0};
        execv("/busybox", argv);
        _exit(9);
    }
    check(child_status(pid) == 0, "execve ends the other threads");

    printf("threadtest: %s\n", failures ? "FAILED" : "OK");
    return failures != 0;
}
