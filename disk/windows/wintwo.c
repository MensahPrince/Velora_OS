// wintwo.dll, for wintest.c: see winone.c.
#include "nt.h"

int two_started;
static int value = 222;
static int *volatile pointer = &value;

int two_value(void) { return *pointer; }
int two_by_number(void) { return 99; }

BOOL WINAPI start(BYTE *base, DWORD reason, void *reserved) {
    if (reason == 1) {
        two_started = 1;
    }
    return TRUE;
}
