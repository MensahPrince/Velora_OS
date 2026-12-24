// ============================================================
// winthread.c
// Threads: starting and ending them, what they wait for, locks, what each has
// for itself, and the C library with several at once. Built with MinGW. It asks
// nothing that's only true on Velora.
//
//   winthread.exe            checks everything
//   winthread.exe end HOW    ends in one of several ways, with others running
//   winthread.exe speed      how long handing over takes
// ============================================================

#define __USE_MINGW_ANSI_STDIO 0
#define _WIN32_WINNT 0x0A00
#include <errno.h>
#include <process.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>

#define THREADS 8

static volatile LONG failed, passed;

static void check_at(int line, const char *what, int right) {
    DWORD error = GetLastError();
    if (right) {
        InterlockedIncrement(&passed);
    } else {
        InterlockedIncrement(&failed);
        printf("FAIL  line %d: %s (last error %lu)\n", line, what, error);
    }
}
#define check(what, right) check_at(__LINE__, what, right)
/// It fails, and says why.
#define FAILS(call, error) check(#call, (SetLastError(0), !(call)) && GetLastError() == (error))

static HANDLE begin(LPTHREAD_START_ROUTINE function, void *argument) {
    HANDLE thread = CreateThread(NULL, 0, function, argument, 0, NULL);
    check("a thread started", thread != NULL);
    return thread;
}

/// How it ended, once it has.
static DWORD join(HANDLE thread) {
    DWORD code = 0xBAD;
    check("a thread ended", WaitForSingleObject(thread, 20000) == WAIT_OBJECT_0);
    GetExitCodeThread(thread, &code);
    CloseHandle(thread);
    return code;
}

/// Run it in `count` threads at once, each with its number.
static void together(LPTHREAD_START_ROUTINE function, int count) {
    HANDLE threads[64];
    for (int i = 0; i < count; i++) {
        threads[i] = begin(function, (void *)(INT_PTR)i);
    }
    for (int i = 0; i < count; i++) {
        join(threads[i]);
    }
}

// ------------------------------------------------------------
// Threads themselves
// ------------------------------------------------------------

static DWORD WINAPI give(void *argument) { return (DWORD)(INT_PTR)argument; }
static DWORD WINAPI leave(void *argument) {
    ExitThread((DWORD)(INT_PTR)argument);
}
static DWORD WINAPI wait_for_it(void *event) { return WaitForSingleObject(event, 20000); }
static DWORD WINAPI who(void *id) {
    *(DWORD *)id = GetCurrentThreadId();
    return GetThreadId(GetCurrentThread()) == GetCurrentThreadId();
}
static volatile LONG counted;
static DWORD WINAPI count_on(void *argument) {
    while (!argument) {
        InterlockedIncrement(&counted);
        SwitchToThread();
    }
    return 0;
}
static DWORD WINAPI deep(void *argument) {
    // Touches 12 MiB, a page at a time from the top.
    volatile char *here = __builtin_alloca(12 << 20);
    for (int at = (12 << 20) - 1; at >= 0; at -= 4096) {
        here[at] = 1;
    }
    return here[4095] + (DWORD)(INT_PTR)argument;
}
static DWORD WINAPI aligned(void *argument) {
    (void)argument;
    __attribute__((aligned(16))) volatile char here[16];
    return ((ULONG_PTR)here & 15) == 0 && ((ULONG_PTR)__builtin_frame_address(0) & 7) == 0;
}

static void threads(void) {
    check("what its function gives", join(begin(give, (void *)1234)) == 1234);
    check("ExitThread's code", join(begin(leave, (void *)77)) == 77);
    DWORD id = 0, own = 0, code = 0;
    HANDLE thread = CreateThread(NULL, 0, who, &own, 0, &id);
    check("each has a number", join(thread) == 1 && own == id && id != GetCurrentThreadId() && id);

    HANDLE event = CreateEventA(NULL, TRUE, FALSE, NULL);
    thread = begin(wait_for_it, event);
    check("259 while it runs", GetExitCodeThread(thread, &code) && code == STILL_ACTIVE);
    check("it isn't over", WaitForSingleObject(thread, 0) == WAIT_TIMEOUT);
    HANDLE other = OpenThread(THREAD_ALL_ACCESS, FALSE, GetThreadId(thread)), real = NULL;
    check("opened by its number", other && GetThreadId(other) == GetThreadId(thread));
    SetEvent(event);
    check("both handles tell of the end", WaitForSingleObject(other, 20000) == 0 && WaitForSingleObject(thread, 0) == 0);
    check("and it stays ended", WaitForSingleObject(thread, 0) == 0 && GetExitCodeThread(other, &code) && code == 0);
    CloseHandle(thread);
    CloseHandle(other);
    check("a real handle of this one", DuplicateHandle(GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &real, 0, FALSE, DUPLICATE_SAME_ACCESS) && GetThreadId(real) == GetCurrentThreadId());
    CloseHandle(real);
    FAILS(OpenThread(THREAD_ALL_ACCESS, FALSE, 0xFFFFFFF0), ERROR_INVALID_PARAMETER);
    FAILS(GetExitCodeThread(event, &code), ERROR_INVALID_HANDLE);

    // 16 MiB if that's the size, and not only what's ready at first.
    thread = CreateThread(NULL, 16 << 20, deep, (void *)4, STACK_SIZE_PARAM_IS_A_RESERVATION, NULL);
    check("a big stack", thread && join(thread) == 5);
    thread = CreateThread(NULL, 13 << 20, deep, (void *)5, 0, NULL);
    check("a big stack, all ready", thread && join(thread) == 6);
    check("the stack is at a multiple of 16", join(begin(aligned, NULL)) == 1);
    for (int i = 0; i < 300; i++) {
        join(begin(give, NULL));
    }
    together(give, 50);

    counted = 0;
    thread = CreateThread(NULL, 0, count_on, NULL, CREATE_SUSPENDED, NULL);
    Sleep(30);
    check("one that waits to be resumed", counted == 0);
    check("suspended once more", SuspendThread(thread) == 1 && ResumeThread(thread) == 2);
    Sleep(10);
    check("still suspended", counted == 0 && ResumeThread(thread) == 1);
    while (counted < 100) {
        Sleep(1);
    }
    check("it runs, and is suspended again", SuspendThread(thread) == 0);
    Sleep(5);
    LONG before = counted;
    Sleep(30);
    check("then it does nothing", counted == before && ResumeThread(thread) == 1);
    while (counted < before + 100) {
        Sleep(1);
    }
    check("resuming what runs changes nothing", ResumeThread(thread) == 0);
    check("ended from outside", TerminateThread(thread, 99) && join(thread) == 99);
    before = counted;
    Sleep(10);
    check("then it's over", counted == before);
    thread = CreateThread(NULL, 0, count_on, NULL, CREATE_SUSPENDED, NULL);
    check("ended before it ran", TerminateThread(thread, 98) && join(thread) == 98);
    thread = begin(wait_for_it, event);
    WaitForSingleObject(thread, 20000);
    FAILS(SuspendThread(thread) != (DWORD)-1, ERROR_ACCESS_DENIED);
    CloseHandle(thread);
    ResetEvent(event);
    thread = begin(wait_for_it, event);
    Sleep(5);
    check("ended while it waits", TerminateThread(thread, 97) && join(thread) == 97);

    check("priorities", GetThreadPriority(GetCurrentThread()) == 0 && SetThreadPriority(GetCurrentThread(), 2) && GetThreadPriority(GetCurrentThread()) == 2);
    SetThreadPriority(GetCurrentThread(), 0);
    FAILS(SetThreadPriority(GetCurrentThread(), 5), ERROR_INVALID_PARAMETER);
    DWORD flags = 9;
    check("handle flags", SetHandleInformation(event, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) && GetHandleInformation(event, &flags) && flags == HANDLE_FLAG_INHERIT);
    CloseHandle(event);
    FAILS(GetHandleInformation(event, &flags), ERROR_INVALID_HANDLE);
}

static ULONGLONG joined(FILETIME time) { return (ULONGLONG)time.dwHighDateTime << 32 | time.dwLowDateTime; }

static void times(void) {
    static const struct {
        ULONGLONG time;
        SYSTEMTIME date;
    } known[] = {
        {0, {1601, 1, 1, 1, 0, 0, 0, 0}},
        {116444736000000000, {1970, 1, 4, 1, 0, 0, 0, 0}},
        {125963423999990000, {2000, 2, 2, 29, 23, 59, 59, 999}},
        {125963424000000000, {2000, 3, 3, 1, 0, 0, 0, 0}},
        {125962560000000000, {2000, 2, 2, 29, 0, 0, 0, 0}},
        {126227808000000000, {2001, 1, 1, 1, 0, 0, 0, 0}},
        {126227807990000000, {2000, 12, 0, 31, 23, 59, 59, 0}},
        {157766976000000000, {2100, 12, 6, 11, 16, 0, 0, 0}},
    };
    for (size_t i = 0; i < sizeof known / sizeof *known; i++) {
        SYSTEMTIME date;
        FILETIME time = {(DWORD)known[i].time, (DWORD)(known[i].time >> 32)};
        BOOL right = FileTimeToSystemTime(&time, &date) && !memcmp(&date, &known[i].date, sizeof date);
        check("a date", right);
        if (!right) {
            printf("      number %d: %d-%d-%d (%d)\n", (int)i, date.wYear, date.wMonth, date.wDay, date.wDayOfWeek);
        }
    }
    FILETIME start, stop, kernel, user, later, now;
    for (DWORD until = GetTickCount() + 60; GetTickCount() < until;) {
    }
    GetSystemTimeAsFileTime(&now);
    check("this thread's time", GetThreadTimes(GetCurrentThread(), &start, &stop, &kernel, &user) && joined(start) < joined(now) && joined(start) > joined(now) - 600000000ull);
    ULONGLONG used = joined(kernel) + joined(user);
    check("it has worked", used > 200000 && used < joined(now) - joined(start) + 1000000);
    check("and the process's", GetProcessTimes(GetCurrentProcess(), &later, &stop, &kernel, &user) && joined(kernel) + joined(user) + 200000 >= used && joined(later) <= joined(start) + 10000);
}

static void processors(void) {
    DWORD_PTR process = 0, system = 0;
    SYSTEM_INFO information;
    GetSystemInfo(&information);
    check("which processors", GetProcessAffinityMask(GetCurrentProcess(), &process, &system) && process == system && system == information.dwActiveProcessorMask);
    check("as many as there are", (DWORD)__builtin_popcountll(system) == information.dwNumberOfProcessors);
    BOOL right = TRUE;
    for (int i = 0; i < 64; i++) {
        if (system >> i & 1) {
            right &= SetThreadAffinityMask(GetCurrentThread(), (DWORD_PTR)1 << i) != 0;
            for (int j = 0; j < 20; j++) {
                right &= GetCurrentProcessorNumber() == (DWORD)i;
                Sleep(0);
            }
        }
    }
    check("running on each", right);
    check("and on all again", SetThreadAffinityMask(GetCurrentThread(), system) != 0);
    FAILS(SetThreadAffinityMask(GetCurrentThread(), 0), ERROR_INVALID_PARAMETER);
}

// ------------------------------------------------------------
// Waiting
// ------------------------------------------------------------

static int took(DWORD start, DWORD least) {
    DWORD time = GetTickCount() - start;
    return time + 2 >= least && time < least + 400;
}

static void events(void) {
    HANDLE event = CreateEventA(NULL, FALSE, FALSE, NULL);
    // Two threads wait, and it's set twice with nothing in between: both go on.
    for (int i = 0; i < 30; i++) {
        HANDLE first = begin(wait_for_it, event), second = begin(wait_for_it, event);
        Sleep(20); // for both to get there
        SetEvent(event);
        while (i % 2 == 0 && WaitForSingleObject(first, 0) && WaitForSingleObject(second, 0)) {
        }
        SetEvent(event);
        // Every other time the first is awaited in between.
        check("set twice, two go on", join(first) == 0 && join(second) == 0);
    }
    check("nobody waits, so it stays set", SetEvent(event) && SetEvent(event) && WaitForSingleObject(event, 0) == 0);
    check("but once", WaitForSingleObject(event, 0) == WAIT_TIMEOUT);
    DWORD start = GetTickCount();
    check("the time's up", WaitForSingleObject(event, 60) == WAIT_TIMEOUT && took(start, 60));
    CloseHandle(event);

    event = CreateEventA(NULL, TRUE, FALSE, NULL);
    HANDLE threads[4];
    for (int i = 0; i < 4; i++) {
        threads[i] = begin(wait_for_it, event);
    }
    Sleep(5);
    SetEvent(event);
    check("one that stays set is for everyone", WaitForMultipleObjects(4, threads, TRUE, 20000) == 0);
    check("until it's reset", WaitForSingleObject(event, 0) == 0 && ResetEvent(event) && WaitForSingleObject(event, 0) == WAIT_TIMEOUT);
    for (int i = 0; i < 4; i++) {
        CloseHandle(threads[i]);
    }
    CloseHandle(event);
    FAILS(SetEvent(event), ERROR_INVALID_HANDLE);
    FAILS(WaitForSingleObject(event, 0) != WAIT_FAILED, ERROR_INVALID_HANDLE);
}

static DWORD WINAPI take_and_end(void *mutex) { return WaitForSingleObject(mutex, 20000); }
static DWORD WINAPI not_its(void *mutex) {
    SetLastError(0);
    return !ReleaseMutex(mutex) && GetLastError() == ERROR_NOT_OWNER && WaitForSingleObject(mutex, 0) == WAIT_TIMEOUT;
}
static HANDLE shared_mutex;
static LONG guarded;
static DWORD WINAPI count_with_mutex(void *argument) {
    for (int i = 0; i < 500; i++) {
        WaitForSingleObject(shared_mutex, INFINITE);
        guarded++;
        ReleaseMutex(shared_mutex);
    }
    return argument != NULL;
}

static void mutexes(void) {
    HANDLE mutex = CreateMutexA(NULL, TRUE, NULL);
    check("a mutex, taken again", WaitForSingleObject(mutex, 0) == 0 && WaitForSingleObject(mutex, 0) == 0);
    check("not another's to have or give back", join(begin(not_its, mutex)) == 1);
    check("given back as often", ReleaseMutex(mutex) && ReleaseMutex(mutex) && ReleaseMutex(mutex));
    FAILS(ReleaseMutex(mutex), ERROR_NOT_OWNER);
    check("another's now", join(begin(take_and_end, mutex)) == 0);
    check("which ended with it", WaitForSingleObject(mutex, 1000) == WAIT_ABANDONED);
    check("that's told once", WaitForSingleObject(mutex, 1000) == 0);
    ReleaseMutex(mutex);
    ReleaseMutex(mutex);
    CloseHandle(mutex);
    shared_mutex = CreateMutexA(NULL, FALSE, NULL);
    guarded = 0;
    together(count_with_mutex, THREADS);
    check("one at a time", guarded == THREADS * 500);
    CloseHandle(shared_mutex);
}

static HANDLE slots;
static volatile LONG inside, most;
static DWORD WINAPI use_slot(void *argument) {
    for (int i = 0; i < 100; i++) {
        WaitForSingleObject(slots, INFINITE);
        LONG now = InterlockedIncrement(&inside), before = most;
        while (now > before) {
            before = InterlockedCompareExchange(&most, now, before);
        }
        SwitchToThread();
        InterlockedDecrement(&inside);
        ReleaseSemaphore(slots, 1, NULL);
    }
    return argument != NULL;
}

static void semaphores(void) {
    HANDLE semaphore = CreateSemaphoreA(NULL, 2, 3, NULL);
    LONG before = -1;
    check("two of three", WaitForSingleObject(semaphore, 0) == 0 && WaitForSingleObject(semaphore, 0) == 0 && WaitForSingleObject(semaphore, 0) == WAIT_TIMEOUT);
    check("three given back", ReleaseSemaphore(semaphore, 3, &before) && before == 0);
    FAILS(ReleaseSemaphore(semaphore, 1, &before), ERROR_TOO_MANY_POSTS);
    FAILS(ReleaseSemaphore(semaphore, 0, &before), ERROR_INVALID_PARAMETER);
    FAILS(CreateSemaphoreA(NULL, 4, 3, NULL), ERROR_INVALID_PARAMETER);
    CloseHandle(semaphore);
    slots = CreateSemaphoreA(NULL, 3, 3, NULL);
    together(use_slot, THREADS);
    check("never more than three", most >= 1 && most <= 3 && inside == 0);
    CloseHandle(slots);
}

static HANDLE several[3];
static DWORD WINAPI wait_for_all(void *argument) {
    (void)argument;
    return WaitForMultipleObjects(3, several, TRUE, 20000);
}

static void many(void) {
    HANDLE event = several[0] = CreateEventA(NULL, FALSE, FALSE, NULL);
    HANDLE semaphore = several[1] = CreateSemaphoreA(NULL, 1, 5, NULL);
    HANDLE mutex = several[2] = CreateMutexA(NULL, FALSE, NULL);
    check("the first that's free", WaitForMultipleObjects(3, several, FALSE, 0) == WAIT_OBJECT_0 + 1);
    check("then the next", WaitForMultipleObjects(3, several, FALSE, 0) == WAIT_OBJECT_0 + 2);
    ReleaseMutex(mutex);
    HANDLE thread = begin(wait_for_all, NULL);
    Sleep(5);
    SetEvent(event);
    Sleep(5);
    check("waiting for all takes none before", WaitForSingleObject(event, 0) == 0 && WaitForSingleObject(thread, 0) == WAIT_TIMEOUT);
    ReleaseSemaphore(semaphore, 1, NULL);
    Sleep(5);
    check("still not", WaitForSingleObject(thread, 0) == WAIT_TIMEOUT);
    SetEvent(event);
    check("all of them", join(thread) == WAIT_OBJECT_0);
    check("are taken", WaitForSingleObject(event, 0) == WAIT_TIMEOUT && WaitForSingleObject(semaphore, 0) == WAIT_TIMEOUT);
    check("an abandoned one says which", WaitForMultipleObjects(3, several, FALSE, 0) == WAIT_ABANDONED_0 + 2);
    ReleaseMutex(mutex);
    DWORD start = GetTickCount();
    check("time's up for all", WaitForMultipleObjects(2, several, TRUE, 40) == WAIT_TIMEOUT && took(start, 40));
    HANDLE twice[2] = {event, event};
    FAILS(WaitForMultipleObjects(2, twice, TRUE, 0) != WAIT_FAILED, ERROR_INVALID_PARAMETER);
    FAILS(WaitForMultipleObjects(0, twice, FALSE, 0) != WAIT_FAILED, ERROR_INVALID_PARAMETER);
    FAILS(WaitForMultipleObjects(65, twice, FALSE, 0) != WAIT_FAILED, ERROR_INVALID_PARAMETER);
    // As many as there can be, the last of which it is.
    HANDLE all[64];
    for (int i = 0; i < 64; i++) {
        all[i] = CreateEventA(NULL, FALSE, FALSE, NULL);
    }
    thread = begin(wait_for_it, all[0]);
    SetEvent(all[63]);
    check("the last of 64", WaitForMultipleObjects(64, all, FALSE, 1000) == WAIT_OBJECT_0 + 63);
    SetEvent(all[0]);
    join(thread);
    for (int i = 0; i < 64; i++) {
        CloseHandle(all[i]);
    }
    CloseHandle(event);
    CloseHandle(semaphore);
    CloseHandle(mutex);
}

static void names(void) {
    SetLastError(5);
    HANDLE event = CreateEventA(NULL, TRUE, FALSE, "winthread-event");
    check("a name", event && GetLastError() == 0);
    HANDLE same = CreateEventA(NULL, FALSE, TRUE, "Local\\winthread-event");
    check("that's there already", same && GetLastError() == ERROR_ALREADY_EXISTS && WaitForSingleObject(same, 0) == WAIT_TIMEOUT);
    HANDLE wide = OpenEventW(EVENT_ALL_ACCESS, FALSE, L"winthread-event");
    check("opened, and it's the same", wide && SetEvent(wide) && WaitForSingleObject(event, 0) == 0);
    FAILS(CreateMutexA(NULL, FALSE, "winthread-event"), ERROR_INVALID_HANDLE);
    FAILS(OpenSemaphoreA(SEMAPHORE_ALL_ACCESS, FALSE, "winthread-event"), ERROR_INVALID_HANDLE);
    FAILS(OpenEventA(EVENT_ALL_ACCESS, FALSE, "winthread-nothing"), ERROR_FILE_NOT_FOUND);
    FAILS(OpenEventA(EVENT_ALL_ACCESS, FALSE, NULL), ERROR_INVALID_PARAMETER);
    FAILS(CreateEventA(NULL, FALSE, FALSE, "with\\this"), ERROR_PATH_NOT_FOUND);
    CloseHandle(event);
    CloseHandle(same);
    CloseHandle(wide);
    FAILS(OpenEventA(EVENT_ALL_ACCESS, FALSE, "winthread-event"), ERROR_FILE_NOT_FOUND);
}

// ------------------------------------------------------------
// Locks
// ------------------------------------------------------------

static CRITICAL_SECTION section;
static SRWLOCK srw = SRWLOCK_INIT;
static LONG first_half, second_half;
static volatile LONG torn;

static DWORD WINAPI count_in_section(void *argument) {
    for (int i = 0; i < 20000; i++) {
        EnterCriticalSection(&section);
        EnterCriticalSection(&section);
        guarded++;
        LeaveCriticalSection(&section);
        LeaveCriticalSection(&section);
    }
    return argument != NULL;
}
static DWORD WINAPI try_section(void *argument) {
    (void)argument;
    return TryEnterCriticalSection(&section);
}
static DWORD WINAPI read_or_write(void *argument) {
    for (int i = 0; i < 20000; i++) {
        if ((i + (INT_PTR)argument) % 4 == 0) {
            AcquireSRWLockExclusive(&srw);
            first_half++;
            second_half++;
            ReleaseSRWLockExclusive(&srw);
        } else {
            AcquireSRWLockShared(&srw);
            if (first_half != second_half) {
                torn = 1;
            }
            ReleaseSRWLockShared(&srw);
        }
    }
    return 0;
}
static DWORD WINAPI try_srw(void *shared) {
    if (shared) {
        BOOL got = TryAcquireSRWLockShared(&srw);
        if (got) {
            ReleaseSRWLockShared(&srw);
        }
        return got;
    }
    BOOL got = TryAcquireSRWLockExclusive(&srw);
    if (got) {
        ReleaseSRWLockExclusive(&srw);
    }
    return got;
}

#define ROOM 4
static CONDITION_VARIABLE not_empty = CONDITION_VARIABLE_INIT, not_full = CONDITION_VARIABLE_INIT;
static int queue[ROOM], used, use_srw;
static volatile LONG sum;

static void enter(void) { use_srw ? AcquireSRWLockExclusive(&srw) : EnterCriticalSection(&section); }
static void get_out(void) { use_srw ? ReleaseSRWLockExclusive(&srw) : LeaveCriticalSection(&section); }
static void sleep_on(CONDITION_VARIABLE *variable) {
    if (use_srw) {
        SleepConditionVariableSRW(variable, &srw, INFINITE, 0);
    } else {
        SleepConditionVariableCS(variable, &section, INFINITE);
    }
}
static DWORD WINAPI make_or_take(void *argument) {
    for (int i = 1; i <= 2000; i++) {
        enter();
        if ((INT_PTR)argument % 2) {
            while (used == ROOM) {
                sleep_on(&not_full);
            }
            queue[used++] = i;
            get_out();
            WakeConditionVariable(&not_empty);
        } else {
            while (used == 0) {
                sleep_on(&not_empty);
            }
            InterlockedExchangeAdd(&sum, queue[--used]);
            get_out();
            WakeConditionVariable(&not_full);
        }
    }
    return 0;
}

static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
static volatile LONG done_once, saw_wrong;
static BOOL CALLBACK do_once(INIT_ONCE *which, void *argument, void **context) {
    (void)which;
    Sleep(10);
    *context = argument;
    return InterlockedIncrement(&done_once) > 0;
}
static BOOL CALLBACK do_not(INIT_ONCE *which, void *argument, void **context) {
    (void)which, (void)argument, (void)context;
    SetLastError(1234);
    return FALSE;
}
static DWORD WINAPI all_once(void *argument) {
    void *got = NULL;
    (void)argument;
    if (!InitOnceExecuteOnce(&once, do_once, (void *)&once, &got) || got != &once || done_once != 1) {
        saw_wrong = 1;
    }
    return 0;
}

static void locks(void) {
    check("a critical section", InitializeCriticalSectionAndSpinCount(&section, 400));
    guarded = 0;
    together(count_in_section, THREADS);
    check("one at a time in it", guarded == THREADS * 20000);
    EnterCriticalSection(&section);
    check("another can't have it", join(begin(try_section, NULL)) == 0);
    check("this one can, again", TryEnterCriticalSection(&section));
    LeaveCriticalSection(&section);
    LeaveCriticalSection(&section);

    together(read_or_write, THREADS);
    check("nobody reads while one writes", !torn && first_half == THREADS * 5000 && second_half == first_half);
    AcquireSRWLockShared(&srw);
    check("two can read", join(begin(try_srw, &srw)) == 1 && join(begin(try_srw, NULL)) == 0);
    ReleaseSRWLockShared(&srw);
    AcquireSRWLockExclusive(&srw);
    check("not while one writes", join(begin(try_srw, &srw)) == 0 && join(begin(try_srw, NULL)) == 0);
    ReleaseSRWLockExclusive(&srw);
    check("it's free again", join(begin(try_srw, NULL)) == 1 && srw.Ptr == NULL);

    for (use_srw = 0; use_srw < 2; use_srw++) {
        sum = used = 0;
        together(make_or_take, THREADS);
        check("nothing lost on the way", sum == THREADS / 2 * 2001000 && used == 0);
    }
    use_srw = 0;
    DWORD start = GetTickCount();
    EnterCriticalSection(&section);
    FAILS(SleepConditionVariableCS(&not_empty, &section, 50), ERROR_TIMEOUT);
    check("it slept that long, and has it again", took(start, 50) && section.RecursionCount == 1);
    LeaveCriticalSection(&section);
    DeleteCriticalSection(&section);

    together(all_once, THREADS);
    check("done once", done_once == 1 && !saw_wrong);
    INIT_ONCE fails = INIT_ONCE_STATIC_INIT;
    FAILS(InitOnceExecuteOnce(&fails, do_not, NULL, NULL), 1234);
    BOOL pending = FALSE;
    void *context = NULL;
    check("so it's still to be done", InitOnceBeginInitialize(&fails, 0, &pending, NULL) && pending);
    check("by hand", InitOnceComplete(&fails, 0, (void *)&sum) && InitOnceBeginInitialize(&fails, INIT_ONCE_CHECK_ONLY, &pending, &context) && !pending && context == (void *)&sum);
}

// ------------------------------------------------------------
// What each thread has for itself
// ------------------------------------------------------------

static DWORD tls_slot, fls_slot;
static HANDLE ready, go_on;
static volatile LONG cleared, attached, detached;

static void WINAPI clear(void *value) { InterlockedExchangeAdd(&cleared, (LONG)(INT_PTR)value); }

static DWORD WINAPI own_values(void *argument) {
    BOOL right = TlsGetValue(tls_slot) == NULL && FlsGetValue(fls_slot) == NULL && errno == 0 && GetLastError() == 0;
    TlsSetValue(tls_slot, argument);
    FlsSetValue(fls_slot, argument);
    errno = (int)(INT_PTR)argument;
    SetLastError((DWORD)(INT_PTR)argument + 1000);
    Sleep(5);
    right &= GetLastError() == (DWORD)(INT_PTR)argument + 1000 && errno == (int)(INT_PTR)argument;
    right &= TlsGetValue(tls_slot) == argument && FlsGetValue(fls_slot) == argument;
    ReleaseSemaphore(ready, 1, NULL);
    WaitForSingleObject(go_on, INFINITE);
    // The first thread has freed the slot meanwhile, and taken it again.
    return right && TlsGetValue(tls_slot) == NULL;
}

static void NTAPI told(void *base, DWORD reason, void *reserved) {
    (void)base, (void)reserved;
    if (reason == DLL_THREAD_ATTACH) {
        InterlockedIncrement(&attached);
    } else if (reason == DLL_THREAD_DETACH) {
        InterlockedIncrement(&detached);
    }
}
__attribute__((section(".CRT$XLD"), used)) static PIMAGE_TLS_CALLBACK tell = told;

static void own(void) {
    LONG had = attached, gone = detached;
    HANDLE threads[4];
    tls_slot = TlsAlloc();
    fls_slot = FlsAlloc(clear);
    ready = CreateSemaphoreA(NULL, 0, 4, NULL);
    go_on = CreateEventA(NULL, TRUE, FALSE, NULL);
    for (INT_PTR i = 0; i < 4; i++) {
        threads[i] = begin(own_values, (void *)(i + 1));
    }
    for (int i = 0; i < 4; i++) {
        WaitForSingleObject(ready, 20000);
    }
    check("the program's told of threads", attached == had + 4 && detached == gone);
    DWORD before = tls_slot;
    check("a slot freed is empty for all", TlsFree(tls_slot) && (tls_slot = TlsAlloc()) == before);
    SetEvent(go_on);
    for (int i = 0; i < 4; i++) {
        check("each has its own", join(threads[i]) == 1);
    }
    check("and told as they end", detached == gone + 4);
    check("the slot's function was called for each", cleared == 1 + 2 + 3 + 4);

    // Freeing the slot calls it for those that are still running.
    ResetEvent(go_on);
    cleared = 0;
    for (INT_PTR i = 0; i < 4; i++) {
        threads[i] = begin(own_values, (void *)(i + 1));
    }
    for (int i = 0; i < 4; i++) {
        WaitForSingleObject(ready, 20000);
    }
    check("freed for all", FlsFree(fls_slot) && cleared == 10);
    TlsFree(tls_slot);
    tls_slot = TlsAlloc();
    SetEvent(go_on);
    for (int i = 0; i < 4; i++) {
        join(threads[i]);
    }
    check("and not again", cleared == 10);
    TlsFree(tls_slot);
    CloseHandle(ready);
    CloseHandle(go_on);
}

// ------------------------------------------------------------
// The C library
// ------------------------------------------------------------

static volatile LONG wrong;

static DWORD WINAPI use_heap(void *argument) {
    char *blocks[64] = {0};
    size_t sizes[64] = {0};
    unsigned random = (unsigned)(INT_PTR)argument * 7919 + 1;
    char mark = (char)(INT_PTR)argument + 1;
    for (int i = 0; i < 20000; i++) {
        random = random * 1103515245 + 12345;
        int which = random >> 16 & 63;
        if (blocks[which]) {
            if (blocks[which][0] != mark || blocks[which][sizes[which] - 1] != mark) {
                wrong = 1;
            }
            free(blocks[which]);
        }
        sizes[which] = 1 + (random >> 8) % 3000;
        blocks[which] = malloc(sizes[which]);
        blocks[which][0] = blocks[which][sizes[which] - 1] = mark;
    }
    for (int i = 0; i < 64; i++) {
        free(blocks[i]);
    }
    return 0;
}

static FILE *shared;
static DWORD WINAPI print_lines(void *argument) {
    for (int i = 0; i < 1000; i++) {
        fprintf(shared, "%d %d %s\n", (int)(INT_PTR)argument, i, "the rest of the line");
    }
    return 0;
}
static DWORD WINAPI own_files(void *argument) {
    char name[32], line[64];
    for (int i = 0; i < 40; i++) {
        sprintf(name, "winthread.%d", (int)(INT_PTR)argument);
        FILE *file = fopen(name, "w+");
        if (!file) {
            wrong = 2;
            return 0;
        }
        fprintf(file, "%s %d\n", name, i);
        rewind(file);
        if (!fgets(line, sizeof line, file) || atoi(strchr(line, ' ')) != i || strncmp(line, name, strlen(name))) {
            wrong = 3;
        }
        if (fclose(file)) {
            wrong = 4;
        }
    }
    return remove(name);
}

static HANDLE simple_done;
static void simple(void *argument) {
    InterlockedExchangeAdd(&sum, (LONG)(INT_PTR)argument);
    SetEvent(simple_done);
    if (argument == (void *)2) {
        _endthread();
    }
}

static DWORD WINAPI jump(void *argument) {
    jmp_buf back;
    volatile int times = 0;
    int got = setjmp(back);
    times++;
    if (times < 10) {
        longjmp(back, times);
    }
    return got * 100 + times + (DWORD)(INT_PTR)argument;
}

static void library(void) {
    together(use_heap, THREADS);
    check("the heap", !wrong && HeapValidate(GetProcessHeap(), 0, NULL));
    shared = fopen("winthread.txt", "w+");
    together(print_lines, THREADS);
    rewind(shared);
    int next[THREADS] = {0}, who, number, count = 0;
    BOOL right = TRUE;
    for (char line[128]; fgets(line, sizeof line, shared); count++) {
        char *rest = strchr(line, ' ');
        who = atoi(line);
        number = rest ? atoi(rest + 1) : -1;
        rest = rest ? strchr(rest + 1, ' ') : NULL;
        right &= who >= 0 && who < THREADS && next[who]++ == number && rest && !strcmp(rest, " the rest of the line\n");
    }
    check("whole lines from every thread, in order", right && count == THREADS * 1000);
    fclose(shared);
    remove("winthread.txt");
    together(own_files, 40);
    check("files of their own", wrong == 0);

    HANDLE thread = (HANDLE)_beginthreadex(NULL, 0, (unsigned(WINAPI *)(void *))give, (void *)55, 0, NULL);
    check("_beginthreadex", thread && join(thread) == 55);
    sum = 0;
    simple_done = CreateEventA(NULL, FALSE, FALSE, NULL);
    for (INT_PTR i = 1; i <= 2; i++) {
        check("_beginthread", _beginthread(simple, 0, (void *)i) != (uintptr_t)-1 && WaitForSingleObject(simple_done, 20000) == 0);
    }
    check("and their work", sum == 3);
    CloseHandle(simple_done);
    check("jumping back", jump(NULL) == 910 && join(begin(jump, (void *)1)) == 911);
}

// ------------------------------------------------------------
// Ending, with others running
// ------------------------------------------------------------

static DWORD WINAPI busy(void *argument) {
    while (shared) {
        free(malloc(100 + (INT_PTR)argument));
        if ((INT_PTR)argument % 2) {
            putc('.', shared);
            fflush(shared);
        }
    }
    return 0;
}
static DWORD WINAPI later(void *argument) {
    Sleep(50);
    printf("the other goes on\n");
    if (argument) {
        exit(6);
    }
    return 7;
}
static void at_exit(void) { printf("atexit\n"); }

static int end(const char *how) {
    shared = fopen("NUL", "w");
    atexit(at_exit);
    printf("%s\n", how);
    if (!strcmp(how, "last")) { // the process ends with its last thread: 7
        begin(later, NULL);
        ExitThread(1);
    }
    if (!strcmp(how, "other")) { // another thread ends it: 6
        begin(later, (void *)1);
        Sleep(INFINITE);
    }
    for (INT_PTR i = 0; i < 6; i++) {
        begin(busy, (void *)i);
    }
    Sleep(10);
    if (!strcmp(how, "exit")) {
        ExitProcess(5);
    }
    if (!strcmp(how, "kill")) {
        TerminateProcess(GetCurrentProcess(), 4);
    }
    return 3;
}

static HANDLE ping, pong;
static DWORD WINAPI answer(void *argument) {
    for (INT_PTR i = 0; i < (INT_PTR)argument; i++) {
        WaitForSingleObject(ping, INFINITE);
        SetEvent(pong);
    }
    return 0;
}

static int speed(void) {
    enum { TIMES = 20000 };
    LARGE_INTEGER start, stop, frequency;
    QueryPerformanceFrequency(&frequency);
    ping = CreateEventA(NULL, FALSE, FALSE, NULL);
    pong = CreateEventA(NULL, FALSE, FALSE, NULL);
    HANDLE thread = begin(answer, (void *)TIMES);
    QueryPerformanceCounter(&start);
    for (int i = 0; i < TIMES; i++) {
        SetEvent(ping);
        WaitForSingleObject(pong, INFINITE);
    }
    QueryPerformanceCounter(&stop);
    join(thread);
    printf("there and back: %d ns\n", (int)((stop.QuadPart - start.QuadPart) * 1000000000 / frequency.QuadPart / TIMES));
    InitializeCriticalSection(&section);
    for (int threads = 1; threads <= THREADS; threads *= THREADS) {
        QueryPerformanceCounter(&start);
        together(count_in_section, threads);
        QueryPerformanceCounter(&stop);
        printf("a critical section, %d threads: %d ns\n", threads, (int)((stop.QuadPart - start.QuadPart) * 1000000000 / frequency.QuadPart / 20000 / threads));
    }
    return failed;
}

int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "end")) {
        return end(argv[2]);
    }
    if (argc > 1 && !strcmp(argv[1], "speed")) {
        return speed();
    }
    threads();
    times();
    processors();
    events();
    mutexes();
    semaphores();
    many();
    names();
    locks();
    own();
    library();
    printf("%ld passed, %ld failed\n", passed, failed);
    return failed != 0;
}
