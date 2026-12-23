// ============================================================
// check.h
// What the Windows test programs share: a line for each check.
// ============================================================

#pragma once
#include "nt.h"

__declspec(dllimport) HANDLE WINAPI GetStdHandle(DWORD which);
__declspec(dllimport) BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD length, DWORD *written, void *overlapped);
__declspec(dllimport) DWORD WINAPI GetLastError(void);
__declspec(dllimport) void WINAPI SetLastError(DWORD error);

static int failed;

static void print(const char *text) {
    DWORD length = 0, written;
    while (text[length]) {
        length++;
    }
    WriteFile(GetStdHandle(-11), text, length, &written, NULL);
}

static void check(const char *what, BOOL right) {
    print(right ? "ok    " : "FAIL  ");
    print(what);
    print("\n");
    failed += !right;
}
