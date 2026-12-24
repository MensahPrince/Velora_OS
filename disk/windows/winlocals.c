// ============================================================
// winlocals.c
// Checks thread-local variables, and the Tls and Fls functions. It asks
// nothing that's only true on Velora.
//
//   winlocals.exe        the checks
//   winlocals.exe end    say what's called as the program ends, in order
// ============================================================

#include "check.h"
#include "locals.h"

#define NONE 0xFFFFFFFFu

typedef void(WINAPI *FLS_FUNCTION)(void *value);

__declspec(dllimport) NORETURN void WINAPI ExitProcess(DWORD code);
__declspec(dllimport) WCHAR *WINAPI GetCommandLineW(void);
__declspec(dllimport) DWORD WINAPI TlsAlloc(void);
__declspec(dllimport) BOOL WINAPI TlsFree(DWORD index);
__declspec(dllimport) void *WINAPI TlsGetValue(DWORD index);
__declspec(dllimport) BOOL WINAPI TlsSetValue(DWORD index, void *value);
__declspec(dllimport) DWORD WINAPI FlsAlloc(FLS_FUNCTION function);
__declspec(dllimport) BOOL WINAPI FlsFree(DWORD index);
__declspec(dllimport) void *WINAPI FlsGetValue(DWORD index);
__declspec(dllimport) BOOL WINAPI FlsSetValue(DWORD index, void *value);

__declspec(dllimport) DWORD local_number(void);
__declspec(dllimport) int local_add(int more);
__declspec(dllimport) int local_address(void);
__declspec(dllimport) int local_order(void);
__declspec(dllimport) int local_came(void);
__declspec(dllimport) int local_went(void);
__declspec(dllimport) HANDLE WINAPI CreateThread(void *security, ULONG64 stack, DWORD(WINAPI *function)(void *), void *argument, DWORD flags, DWORD *id);
__declspec(dllimport) DWORD WINAPI WaitForSingleObject(HANDLE object, DWORD milliseconds);
__declspec(dllimport) BOOL WINAPI GetExitCodeThread(HANDLE thread, DWORD *code);

static int plain = 5;
static _Thread_local int number = 1234;
static _Thread_local int zero;
static _Thread_local int *address = &plain;
static _Thread_local char text[] = "in the file";
static _Thread_local _Alignas(64) int aligned = 64;

static int called, called_right;
static BOOL ending;

void WINAPI callback(BYTE *base, DWORD reason, void *reserved) {
    if (reason == 1) {
        called++;
        // Its variables are there, and the DLLs have started.
        called_right = base == peb()->ImageBaseAddress && !reserved && number++ == 1234 && local_order() == 1234;
    } else if (reason == 0 && ending) {
        print("end: the program's callback\n");
    }
}

static BYTE **blocks(void) {
    BYTE **found;
    __asm__("movq %%gs:0x58, %0" : "=r"(found));
    return found;
}

static void variables(void) {
    check("the program's callback ran once, after the DLLs", called == 1 && called_right);
    check("a variable from the file", number == 1235);
    check("one that starts as zero", zero == 0);
    check("one that's an address", address == &plain && *address == 5);
    check("text", text[0] == 'i' && text[10] == 'e' && !text[11]);
    check("one at a multiple of 64", aligned == 64 && (ULONG64)&aligned % 64 == 0);
    check("the program is number 0", _tls_index == 0);
    BYTE *block = blocks()[_tls_index];
    DWORD size = (BYTE *)_tls_used.end - (BYTE *)_tls_used.start;
    check("they're where the thread's block says", (BYTE *)&number > block && (BYTE *)&number < block + size);
    check("and not in the file's own", (BYTE *)&number < &((BYTE *)_tls_used.start)[0] || (BYTE *)&number >= (BYTE *)_tls_used.end);
    BOOL all = TRUE;
    for (DWORD i = 0; i < ZEROS; i++) {
        all &= block[size + i] == 0;
        block[size + i] = 1;
    }
    check("the zeros that aren't in the file", all);
    check("the DLL has a number of its own", local_number() != _tls_index && local_number() < 100);
    check("its callback ran, and then its start", local_order() == 1234);
    check("its variables are its own", local_add(2) == 43 && local_add(1) == 44 && number == 1235);
    check("its address was corrected", local_address() == 555);
}

static void slots(void) {
    DWORD first = TlsAlloc(), second = TlsAlloc();
    check("Tls: two slots, neither 0", first != NONE && second != NONE && first != second && first && second);
    SetLastError(5);
    check("Tls: a new one is NULL, and that's no error", TlsGetValue(first) == NULL && GetLastError() == 0);
    check("Tls: setting them", TlsSetValue(first, &first) && TlsSetValue(second, &second));
    check("Tls: getting them", TlsGetValue(first) == &first && TlsGetValue(second) == &second);
    check("Tls: freeing one", TlsFree(first));
    SetLastError(0);
    check("Tls: not twice", !TlsFree(first) && GetLastError() == 87);
    check("Tls: the other's still there", TlsGetValue(second) == &second);
    check("Tls: the next takes its place, empty", TlsAlloc() == first && TlsGetValue(first) == NULL);
    static DWORD taken[2000];
    DWORD count = 0, highest = 0;
    BOOL right = TRUE;
    while (count < 2000 && (taken[count] = TlsAlloc()) != NONE) {
        right &= TlsSetValue(taken[count], &taken[count]);
        highest = taken[count] > highest ? taken[count] : highest;
        count++;
    }
    check("Tls: about 1,088 in all", count > 1000 && count < 1088 && highest == 1087);
    check("Tls: and then no more", GetLastError() == 259);
    for (DWORD i = 0; i < count; i++) {
        right &= TlsGetValue(taken[i]) == &taken[i];
    }
    for (DWORD i = 0; i < count; i++) {
        right &= TlsFree(taken[i]);
    }
    check("Tls: each kept its own", right && TlsGetValue(second) == &second);
    check("Tls: a slot there can't be", !TlsSetValue(1088, NULL) && GetLastError() == 87);
    SetLastError(0);
    check("Tls: nor read", !TlsGetValue(1088) && GetLastError() == 87);
    check("Tls: nor freed", !TlsFree(1088) && !TlsFree(NONE));
}

static DWORD WINAPI look(void *argument) {
    // As they are in the file, whatever the first thread has made of its own.
    BYTE *block = blocks()[_tls_index];
    DWORD size = (BYTE *)_tls_used.end - (BYTE *)_tls_used.start, right = 0;
    right |= number == 1234 && zero == 0 && address == &plain && text[10] == 'e' ? 1 : 0;
    right |= aligned == 64 && (ULONG64)&aligned % 64 == 0 ? 2 : 0;
    right |= &number != argument && (BYTE *)&number > block && (BYTE *)&number < block + size ? 4 : 0;
    right |= !block[size] && !block[size + ZEROS - 1] ? 8 : 0;
    right |= local_add(0) == 41 && local_address() == 555 ? 16 : 0;
    number = zero = 1;
    local_add(9);
    return right;
}

static void threads(void) {
    int count = 0, right = 0;
    for (int i = 0; i < 20; i++) {
        DWORD code = 0;
        HANDLE thread = CreateThread(NULL, 0, look, &number, 0, NULL);
        count += thread && WaitForSingleObject(thread, 20000) == 0 && GetExitCodeThread(thread, &code);
        right += code == 31;
    }
    check("threads started", count == 20);
    check("each with variables of its own, as in the file", right == 20 && number == 1235);
    check("the DLL was told of each: the callback, then the start", local_came() == 20020);
    check("and as they ended", local_went() == 20020);
}

static int cleared;
static void WINAPI clear(void *value) { cleared += *(int *)value; }

static void fiber_slots(void) {
    static int seven = 7;
    DWORD first = FlsAlloc(clear), second = FlsAlloc(NULL);
    check("Fls: two slots, neither 0", first != NONE && second != NONE && first != second && first && second);
    SetLastError(5);
    check("Fls: a new one is NULL, and that's no error", FlsGetValue(first) == NULL && GetLastError() == 0);
    check("Fls: setting and getting", FlsSetValue(first, &seven) && FlsSetValue(second, &second) && FlsGetValue(first) == &seven &&
                                          FlsGetValue(second) == &second);
    check("Fls: freeing one calls its function", FlsFree(first) && cleared == 7);
    check("Fls: not twice", !FlsFree(first) && GetLastError() == 87 && cleared == 7);
    check("Fls: one with no function", FlsFree(second));
    first = FlsAlloc(clear);
    check("Fls: nothing's called for a NULL", FlsFree(first) && cleared == 7);
    check("Fls: slot 0 is refused", !FlsSetValue(0, &seven) && GetLastError() == 87 && !FlsFree(0));
    check("Fls: so is one there can't be", !FlsSetValue(5000, &seven) && GetLastError() == 87);
}

static void WINAPI say(void *value) { print(value); }

void start(void) {
    WCHAR *word = GetCommandLineW();
    while (*word && *word != ' ') {
        word++;
    }
    while (*word == ' ') {
        word++;
    }
    if (*word == 'e') {
        ending = TRUE;
        local_add(-1000);
        FlsSetValue(FlsAlloc(say), "end: the first slot's function\n");
        FlsSetValue(FlsAlloc(say), "end: the second's\n");
        ExitProcess(0);
    }
    variables();
    threads();
    slots();
    fiber_slots();
    print(failed ? "winlocals: some FAILED\n" : "winlocals: all passed\n");
    ExitProcess(failed);
}
