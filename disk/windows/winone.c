// winone.dll, for wintest.c. It asks for the same place in memory as
// wintwo.dll, so one of them has to move.
#include "nt.h"

__declspec(dllimport) int two_value(void);
__declspec(dllimport) int two_started;

__declspec(dllexport) int one_data = 111;
// Addresses, which are wrong unless corrected when the DLL moves.
__declspec(dllexport) int *one_pointer = &one_data;
static int five(void) { return 5; }
static int (*const table[])(void) = {five, two_value};
int one_order;

__declspec(dllexport) int one_sum(void) { return table[0]() + table[1](); }
__declspec(dllexport) int one_started(void) { return one_order; }
int one_by_number(void) { return 77; }

BOOL WINAPI start(BYTE *base, DWORD reason, void *reserved) {
    if (reason == 1) {
        one_order = two_started ? 2 : 1; // 2: after the DLL it needs
    }
    return TRUE;
}
