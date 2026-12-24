// winlocal.dll, for winlocals.c. It has thread-local variables of its own, and
// asks for the same place in memory as wintwo.dll, so it has to move: one of
// the variables starts as an address, which then has to be corrected.
#include "locals.h"

__declspec(dllimport) int two_value(void);
__declspec(dllimport) HANDLE WINAPI GetStdHandle(DWORD which);
__declspec(dllimport) BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD length, DWORD *written, void *overlapped);

static int target = 333;
static _Thread_local int value = 40;
static _Thread_local int *address = &target;
static int order;
// How many threads it was told of, and how many of those as they ended. The
// callback counts one for each, and the start a thousand.
static volatile int came, went;

DWORD local_number(void) { return _tls_index; }
int local_add(int more) { return value += more; }
int local_address(void) { return address == &target ? *address + two_value() : 0; }
// 1234 if all went in order: the callback, then the start, each once.
int local_order(void) { return order; }
int local_came(void) { return came; }
int local_went(void) { return went; }

static void end(const char *text, DWORD length) {
    DWORD written;
    WriteFile(GetStdHandle(-11), text, length, &written, NULL);
}

void WINAPI callback(BYTE *base, DWORD reason, void *reserved) {
    if (reason == 1) {
        order = order * 10 + (base[0] == 'M' ? 1 : 9);
        order = order * 10 + (value++ == 40 && !reserved ? 2 : 9);
    } else if (reason == 2) {
        came += value++ == 40 && !reserved ? 1 : 1000000;
    } else if (reason == 3) {
        went += value == 50 && !reserved ? 1 : 1000000;
    } else if (reason == 0 && value < 0) {
        end("end: the DLL's callback\n", 24);
    }
}

BOOL WINAPI start(BYTE *base, DWORD reason, void *reserved) {
    if (reason == 1) {
        order = order * 10 + (value == 41 ? 3 : 9);
        order = order * 10 + (reserved ? 4 : 9);
    } else if (reason == 2) {
        came += value == 41 && !reserved ? 1000 : 1000000;
    } else if (reason == 3) {
        went += value == 50 && !reserved ? 1000 : 1000000;
    } else if (reason == 0 && value < 0) {
        end("end: the DLL's own\n", 19);
    }
    return TRUE;
}
