// ============================================================
// winpthread.c
// A program with Unix's threads, as MinGW builds those for Windows: its own
// library makes them of Windows' threads, events and semaphores. Many programs
// that come from Unix are like this.
//
//   winpthread.exe          checks everything
//   winpthread.exe primes   counts primes with every processor
// ============================================================

#define __USE_MINGW_ANSI_STDIO 0
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>

#define THREADS 8

static int failed, passed;

static void check_at(int line, const char *what, int right) {
    if (right) {
        passed++;
    } else {
        failed++;
        printf("FAIL  line %d: %s\n", line, what);
    }
}
#define check(what, right) check_at(__LINE__, what, right)

static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
static pthread_rwlock_t book = PTHREAD_RWLOCK_INITIALIZER;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static pthread_barrier_t barrier;
static pthread_key_t key;
static sem_t semaphore;
static int count, turn, left, right_side, torn, times, serial;
static volatile LONG destroyed;
static __thread int own = 5;

static void run(void *(*function)(void *), int threads) {
    pthread_t all[64];
    int started = 1, right = 1;
    for (intptr_t i = 0; i < threads; i++) {
        started &= pthread_create(&all[i], NULL, function, (void *)i) == 0;
    }
    for (intptr_t i = 0; i < threads; i++) {
        void *result = NULL;
        right &= pthread_join(all[i], &result) == 0 && result == (void *)i;
    }
    check("threads started", started);
    check("and joined", right);
}

static void *add(void *argument) {
    for (int i = 0; i < 10000; i++) {
        pthread_mutex_lock(&mutex);
        count++;
        pthread_mutex_unlock(&mutex);
    }
    return argument;
}

static void *take_turns(void *argument) {
    for (int i = 0; i < 200; i++) {
        pthread_mutex_lock(&mutex);
        while (turn % THREADS != (intptr_t)argument) {
            pthread_cond_wait(&changed, &mutex);
        }
        turn++;
        pthread_cond_broadcast(&changed);
        pthread_mutex_unlock(&mutex);
    }
    return argument;
}

static void *read_and_write(void *argument) {
    for (int i = 0; i < 2000; i++) {
        if ((i + (intptr_t)argument) % 8 == 0) {
            pthread_rwlock_wrlock(&book);
            left++;
            right_side++;
        } else {
            pthread_rwlock_rdlock(&book);
            torn |= left != right_side;
        }
        pthread_rwlock_unlock(&book);
    }
    return argument;
}

static void do_once(void) { times++; }

static void *meet(void *argument) {
    pthread_once(&once, do_once);
    for (int i = 0; i < 50; i++) {
        if (pthread_barrier_wait(&barrier) == PTHREAD_BARRIER_SERIAL_THREAD) {
            serial++;
        }
    }
    sem_wait(&semaphore);
    sem_post(&semaphore);
    return argument;
}

static void destroy(void *value) { InterlockedExchangeAdd(&destroyed, (LONG)(intptr_t)value); }

static void *keep(void *argument) {
    int right = own == 5 && pthread_getspecific(key) == NULL;
    own += (int)(intptr_t)argument;
    pthread_setspecific(key, (void *)((intptr_t)argument + 1));
    Sleep(2);
    right &= own == 5 + (int)(intptr_t)argument;
    if (argument == (void *)3) {
        pthread_exit(argument);
    }
    return right ? argument : NULL;
}

static LONG next_number, found;
static void *count_primes(void *argument) {
    for (LONG n; (n = InterlockedIncrement(&next_number)) < 3000000;) {
        int prime = n > 1;
        for (LONG i = 2; prime && i * i <= n; i++) {
            prime = n % i != 0;
        }
        if (prime) {
            InterlockedIncrement(&found);
        }
    }
    return argument;
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "primes")) {
        SYSTEM_INFO information;
        GetSystemInfo(&information);
        printf("%lu processors\n", information.dwNumberOfProcessors);
        int threads[2] = {1, (int)information.dwNumberOfProcessors};
        DWORD took[2];
        for (int i = 0; i < 2; i++) {
            next_number = found = 0;
            DWORD start = GetTickCount();
            run(count_primes, threads[i]);
            took[i] = GetTickCount() - start;
            printf("%d threads: %ld primes in %lu ms\n", threads[i], found, took[i]);
        }
        printf("%lu.%02lu times as fast\n", took[0] / took[1], took[0] * 100 / took[1] % 100);
        return failed;
    }
    run(add, THREADS);
    check("a mutex", count == THREADS * 10000);
    run(take_turns, THREADS);
    check("a condition, in turns", turn == THREADS * 200);
    run(read_and_write, THREADS);
    check("a lock for readers and writers", !torn && left == right_side && left == THREADS * 250);

    pthread_barrier_init(&barrier, NULL, THREADS);
    sem_init(&semaphore, 0, 2);
    run(meet, THREADS);
    check("once", times == 1);
    check("a barrier", serial == 50);

    pthread_key_create(&key, destroy);
    run(keep, THREADS);
    check("their own variables", own == 5);
    check("destroyed as they end", destroyed == THREADS * (THREADS + 1) / 2);

    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    DWORD start = GetTickCount();
    until.tv_nsec += 50000000;
    until.tv_sec += until.tv_nsec / 1000000000;
    until.tv_nsec %= 1000000000;
    pthread_mutex_lock(&mutex);
    check("a condition's time is up", pthread_cond_timedwait(&changed, &mutex, &until) == ETIMEDOUT);
    pthread_mutex_unlock(&mutex);
    start = GetTickCount() - start;
    check("after as long", start >= 45 && start < 500);
    check("somebody has it", pthread_mutex_lock(&mutex) == 0 && pthread_mutex_trylock(&mutex) == EBUSY);
    pthread_mutex_unlock(&mutex);

    pthread_attr_t attributes;
    pthread_t thread;
    void *result;
    pthread_attr_init(&attributes);
    pthread_attr_setstacksize(&attributes, 4 << 20);
    check("a stack of its own size", !pthread_create(&thread, &attributes, keep, (void *)3) && !pthread_join(thread, &result) && result == (void *)3);
    printf("%d passed, %d failed\n", passed, failed);
    return failed != 0;
}
